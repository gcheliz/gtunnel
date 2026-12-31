use crate::error::{ErrorKind, GtunnelError};
use anyhow::{bail, Context, Result};
use std::time::Duration;

use super::{
    find_tunnel, prompt_zone, resolve, resolve_instance_zone, status_word, tunnel_status,
    ListLayout, ListRow, ZoneUnresolved,
};
use crate::config::Account;
use crate::daemon;
use crate::expose::routes;
use crate::failure::Failure;
use crate::gcp::{compute, GcpClient};
use crate::lifecycle::{self, Cause, State};
use crate::state::{
    allocate_port, check_local_port, local_port_is_free, validate_host, validate_instance_name,
    validate_tunnel_name, validate_zone, AccessTarget, PersistentTunnel, TunnelSpec, TunnelState,
    TunnelStatus, ACCESS_PORT_BASE, ACCESS_PORT_SPAN,
};
use crate::tunnel::diagnose_log_line;

// A tunnel with nothing to listen for, a public one, has no readiness signal
// to wait on, so it is given this long before its status is believed
const EXPOSE_SETTLE: Duration = Duration::from_secs(3);
const READY_POLL: Duration = Duration::from_millis(100);
// A service that crashed is read from the manager, which is a subprocess, so
// it is asked a few times a second and not on every poll
const STATUS_EVERY: u32 = 5;
const FOLLOW_INTERVAL: Duration = Duration::from_millis(500);

// Auto-start is off for a new tunnel: `-s` starts it now, and `A` in the TUI
// is what makes one survive a reboot
fn new_access_tunnel(
    name: &str,
    account: &str,
    target: AccessTarget,
    remote_port: u16,
    local_port: u16,
) -> PersistentTunnel {
    PersistentTunnel {
        name: name.to_string(),
        account_name: account.to_string(),
        auto_start: false,
        spec: TunnelSpec::Access {
            target,
            remote_port,
            local_port,
        },
    }
}

// `INSTANCE:PORT`, or `HOST:PORT` when a destination group is used
pub fn parse_access_target(target: &str) -> Result<(String, u16)> {
    let invalid = || {
        anyhow::Error::from(GtunnelError::usage(format!(
            "Invalid target '{target}': expected INSTANCE:PORT"
        )))
    };
    let (host, port) = target.rsplit_once(':').ok_or_else(invalid)?;
    let port: u16 = port.parse().map_err(|_| invalid())?;
    if host.is_empty() || port == 0 {
        return Err(invalid());
    }
    Ok((host.to_string(), port))
}

/// What `add` needs, named so the CLI, the MCP server and the TUI build the same
/// request instead of passing ten positional arguments in the same order.
pub struct AddRequest<'a> {
    pub name: &'a str,
    pub target: &'a str,
    pub via: Option<&'a str>,
    pub zone: Option<&'a str>,
    pub local_port: Option<u16>,
    pub dest_group: Option<&'a str>,
    pub region: Option<&'a str>,
    pub network: Option<&'a str>,
    /// A SOCKS proxy through `target`, which is then the instance alone
    pub socks: bool,
    pub start: bool,
}

impl AddRequest<'_> {
    /// The checks that need no account and no gcloud, in one place so the CLI,
    /// the TUI and the MCP server refuse the same values with the same words,
    /// and so a bad instance is refused before `verify_instance` hands it to
    /// the API. The MCP server maps this error to Invalid params.
    pub fn validate(&self) -> Result<()> {
        validate_tunnel_name(self.name)?;
        if self.socks {
            if self.via.is_some() || self.dest_group.is_some() {
                return Err(GtunnelError::usage(
                    "A SOCKS tunnel names its instance as the target, without --via or --dest-group",
                )
                .into());
            }
            if let Some(zone) = self.zone {
                validate_zone(zone)?;
            }
            return validate_instance_name(&socks_instance(self.target)?);
        }
        let (host, _) = parse_access_target(self.target)?;
        if let Some(zone) = self.zone {
            validate_zone(zone)?;
        }
        match (self.via, self.dest_group) {
            (Some(instance), _) => {
                validate_instance_name(instance)?;
                validate_host(&host)
            }
            (None, Some(_)) => validate_host(&host),
            (None, None) => validate_instance_name(&host),
        }
    }
}

/// The instance a SOCKS tunnel goes through: its name, or its name and its
/// ssh port, which is the only port such a tunnel uses.
pub fn socks_instance(target: &str) -> Result<String> {
    match target.rsplit_once(':') {
        None => Ok(target.to_string()),
        Some((instance, "22")) => Ok(instance.to_string()),
        Some(_) => Err(GtunnelError::usage(format!(
            "A SOCKS tunnel goes through the instance's ssh port: give the instance alone, not \
             '{target}'"
        ))
        .into()),
    }
}

pub struct Added {
    pub name: String,
    pub display_url: String,
    pub display_target: String,
    pub started: Option<Started>,
    /// Checks that could not run and did not stop the add. Returned rather
    /// than printed, so the TUI and the MCP server can show them their own way
    pub warnings: Vec<String>,
}

// The record and the service, without the start: the CLI prints the added line
// between the two, so a start that fails still leaves it on screen
async fn save_tunnel(account: Option<&str>, req: &AddRequest<'_>, can_ask: bool) -> Result<Added> {
    let AddRequest {
        name,
        target,
        via,
        zone,
        local_port,
        dest_group,
        region,
        network,
        socks,
        ..
    } = *req;
    req.validate()?;
    let (config, acct) = resolve(account)?;
    // A plain read to fail fast, before any gcloud call; `add` inside the
    // locked update below is the check that holds
    let early = TunnelState::load()?;
    if early.find_for_account(name, &acct.name).is_some() {
        return Err(GtunnelError::usage(format!(
            "Tunnel '{name}' already exists for account '{}'",
            acct.name
        ))
        .into());
    }
    early.check_label(&acct.name, name)?;
    crate::ephemeral::check_name_free_of_runs(&acct.name, name)?;

    let mut warnings = Vec::new();
    if socks {
        let instance = socks_instance(target)?;
        let zone = instance_zone(&acct, zone, &instance, can_ask, &mut warnings).await?;
        let access_target = AccessTarget::Socks { instance, zone };
        return save_access(
            &config,
            &acct,
            name,
            access_target,
            22,
            local_port,
            warnings,
        )
        .await;
    }
    let (host, remote_port) = parse_access_target(target)?;
    let access_target = match (dest_group, via) {
        // The instance is what gtunnel checks exists; the host behind it is
        // reachable from there or it is not, which only the tunnel can tell
        (_, Some(instance)) => {
            let zone = instance_zone(&acct, zone, instance, can_ask, &mut warnings).await?;
            AccessTarget::Jump {
                instance: instance.to_string(),
                zone,
                host,
            }
        }
        (Some(group), None) => AccessTarget::DestGroup {
            host,
            region: region
                .context("--region is required with --dest-group")?
                .to_string(),
            group: group.to_string(),
            network: network.unwrap_or("default").to_string(),
        },
        (None, None) => {
            let zone = instance_zone(&acct, zone, &host, can_ask, &mut warnings).await?;
            AccessTarget::Instance {
                instance: host,
                zone,
            }
        }
    };

    save_access(
        &config,
        &acct,
        name,
        access_target,
        remote_port,
        local_port,
        warnings,
    )
    .await
}

// The record and its service, once the target is known
async fn save_access(
    config: &crate::config::Config,
    acct: &Account,
    name: &str,
    access_target: AccessTarget,
    remote_port: u16,
    local_port: Option<u16>,
    warnings: Vec<String>,
) -> Result<Added> {
    // The port choice reads the saved ports, so it belongs under the same lock
    // as the save; the gcloud checks above are outside it
    let tunnel = TunnelState::update(|state| {
        crate::ephemeral::check_name_free_of_runs(&acct.name, name)?;
        let local_port = pick_local_port(state, name, local_port)?;

        let tunnel = new_access_tunnel(name, &acct.name, access_target, remote_port, local_port);
        state.add(tunnel.clone())?;
        Ok(tunnel)
    })?;

    let spec = daemon::service_spec(config, &tunnel)?;
    daemon::install(&spec).await?;
    Ok(Added {
        name: tunnel.name.clone(),
        display_url: tunnel.display_url(),
        display_target: tunnel.display_target(),
        started: None,
        warnings,
    })
}

// The zone of an instance an add names, checked on the way: a lookup that found
// it has verified it already, so only a zone from the flag or the default is
// asked about separately. Never prompts: this is shared with the TUI and MCP,
// whose callers answer a `ZoneUnresolved` their own way.
async fn instance_zone(
    acct: &Account,
    flag: Option<&str>,
    instance: &str,
    can_ask: bool,
    warnings: &mut Vec<String>,
) -> Result<String> {
    let client = GcpClient::for_account(acct);
    instance_zone_with(&client, acct, flag, instance, can_ask, warnings).await
}

async fn instance_zone_with(
    client: &GcpClient,
    acct: &Account,
    flag: Option<&str>,
    instance: &str,
    can_ask: bool,
    warnings: &mut Vec<String>,
) -> Result<String> {
    let found = resolve_instance_zone(client, acct, flag, instance, can_ask).await?;
    // A lookup that fell back to the default already failed against the same
    // API the existence check would ask, so checking would warn a second time
    let fell_back = found.warning.is_some();
    warnings.extend(found.warning);
    if !found.verified && !fell_back {
        warnings.extend(verify_instance_with_client(client, acct, &found.zone, instance).await?);
    }
    Ok(found.zone)
}

/// Vets an explicit port or allocates one, against everything that holds a
/// local port on this machine and is recorded: saved tunnels and the live runs
/// of every account. Called under the `tunnels.lock` the save holds, so a run
/// that claims a port is seen here and an `add` that claims one is seen by the
/// run.
fn pick_local_port(state: &TunnelState, name: &str, requested: Option<u16>) -> Result<u16> {
    let runs = crate::ephemeral::live_run_local_ports()?;
    let saved = state.used_local_ports();
    let mut used = saved.clone();
    used.extend(runs.keys().copied());
    match requested {
        Some(port) => {
            // A saved tunnel is named first when both hold the port: it is the
            // one `check_local_port` words, and the one a user can delete
            if let Some(run) = runs.get(&port).filter(|_| !saved.contains(&port)) {
                return Err(GtunnelError::usage(format!(
                    "Local port {port} is already used by the run '{run}'"
                ))
                .into());
            }
            check_local_port(port, &used, local_port_is_free)?;
            Ok(port)
        }
        None => allocate_port(
            name,
            ACCESS_PORT_BASE,
            ACCESS_PORT_SPAN,
            &used,
            local_port_is_free,
        ),
    }
}

/// The record is saved before the start is tried and stays when it fails, so a
/// failed `start: true` is an error about a tunnel that now exists, not about
/// one that was never made.
pub async fn add_tunnel(account: Option<&str>, req: AddRequest<'_>) -> Result<Added> {
    add_tunnel_with(account, req, false).await
}

/// `add_tunnel` for a caller with someone to ask (the TUI): an unsettled zone
/// comes back as a `ZoneUnresolved` it can turn into a question. The MCP server
/// stays on `add_tunnel`, which never asks.
pub async fn add_tunnel_with(
    account: Option<&str>,
    req: AddRequest<'_>,
    can_ask: bool,
) -> Result<Added> {
    let mut added = save_tunnel(account, &req, can_ask).await?;
    if req.start {
        added.started = Some(start_tunnel(account, req.name).await?);
    }
    Ok(added)
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::print_stdout, clippy::print_stderr)]
pub async fn cmd_add(
    account: Option<&str>,
    name: &str,
    target: &str,
    via: Option<&str>,
    zone: Option<&str>,
    local_port: Option<u16>,
    dest_group: Option<&str>,
    region: Option<&str>,
    network: Option<&str>,
    socks: bool,
    start: bool,
) -> Result<()> {
    let req = AddRequest {
        name,
        target,
        via,
        zone,
        local_port,
        dest_group,
        region,
        network,
        socks,
        start,
    };
    let can_ask = crate::gcp::gcloud::is_interactive();
    let added = match save_tunnel(account, &req, can_ask).await {
        // Nothing was saved before the zone was settled, so asking and trying
        // again is the same add with one more flag
        Err(e) if can_ask => match e.downcast_ref::<ZoneUnresolved>() {
            Some(why) => {
                let zone = prompt_zone(why)?;
                save_tunnel(
                    account,
                    &AddRequest {
                        zone: Some(&zone),
                        ..req
                    },
                    false,
                )
                .await?
            }
            None => return Err(e),
        },
        other => other?,
    };
    for w in &added.warnings {
        eprintln!("Warning: {w}");
    }
    println!(
        "{} {}  {} -> {}",
        TunnelStatus::Stopped.symbol(),
        added.name,
        added.display_url,
        added.display_target
    );
    if start {
        print_started(&start_tunnel(account, name).await.map_err(print_failed)?);
    }
    Ok(())
}

// A typo in an instance name otherwise surfaces as a tunnel that never starts
pub(crate) async fn verify_instance_with_client(
    client: &GcpClient,
    acct: &Account,
    zone: &str,
    instance: &str,
) -> Result<Option<String>> {
    match compute::get_instance(client, &acct.project, zone, instance).await {
        Ok(Some(_)) => Ok(None),
        Ok(None) => bail!(
            "Instance '{instance}' not found in zone '{zone}' of project '{}'. Run `gtunnel zones` to check available zones",
            acct.project
        ),
        // A lookup that cannot run is not proof the instance is missing, so
        // it is a warning for the caller to show, not a refusal
        Err(e) => Ok(Some(format!(
            "could not verify instance '{instance}': {e:#}"
        ))),
    }
}

pub struct Started {
    pub name: String,
    pub url: String,
}

/// A tunnel that did not come up. The text is what a person reads on the CLI
/// and in the TUI status line, and what an MCP client gets as the tool's error,
/// so it carries the hint and the way to the log itself.
#[derive(Debug)]
pub struct StartFailed {
    pub name: String,
    pub hint: Option<String>,
    /// `Auth` when the cause was expired or missing credentials, so the exit
    /// code says what to do next; `Internal` otherwise, as before kinds.
    pub kind: ErrorKind,
}

impl std::fmt::Display for StartFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} failed to start", self.name)?;
        if let Some(hint) = &self.hint {
            write!(f, "\n  {hint}")?;
        }
        write!(f, "\n  Logs: gtunnel logs {}", self.name)
    }
}

impl std::error::Error for StartFailed {}

/// A failed start the CLI has already put on screen. `main` exits 1 on it
/// without printing again; anything else that reaches it, such as the TUI
/// creating a public tunnel through `cmd_expose`, still reads the text.
#[derive(Debug)]
pub struct Printed(pub StartFailed);

impl std::fmt::Display for Printed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for Printed {}

// The CLI keeps the lines a failed start always printed, glyph included, on
// stdout where a script reading `gtunnel start` already looks for them; only
// the exit code changes
#[allow(clippy::print_stdout, clippy::print_stderr)]
fn print_failed(e: anyhow::Error) -> anyhow::Error {
    match e.downcast::<StartFailed>() {
        Ok(failed) => {
            println!("{} {failed}", TunnelStatus::Error.symbol());
            Printed(failed).into()
        }
        Err(other) => other,
    }
}

/// How long a start waits for readiness before it fails: `start_deadline` in
/// `config.toml`, or `GTUNNEL_START_DEADLINE`, so a test or a slow link can
/// move it. The default is in `settings`.
pub fn start_deadline() -> Duration {
    crate::settings::current().start_deadline
}

#[derive(Debug, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    // The service manager reports the job as failed
    Failed,
    TimedOut,
}

/// Waits for the tunnel to be listening, not for a fixed time to pass.
///
/// The supervisor writes `ready_file` when the tunnel's own log says it is
/// listening. `port` is the second witness and is passed only when that file
/// cannot be relied on: at log level `quiet` ssh prints no listener line, so a
/// jump tunnel never gets one. It is a bare connect and not `probe::probe_tunnel`,
/// which registers into the probe ledger and does a round trip through the far
/// end; readiness asks only whether something is listening here.
pub async fn wait_ready(
    label: &str,
    ready_file: Option<&std::path::Path>,
    port: Option<u16>,
    deadline: Duration,
) -> Readiness {
    let started = std::time::Instant::now();
    let mut polls: u32 = 0;
    loop {
        if ready_file.is_some_and(|p| p.exists()) {
            return Readiness::Ready;
        }
        if let Some(port) = port
            && listening(port).await
        {
            return Readiness::Ready;
        }
        if polls.is_multiple_of(STATUS_EVERY) && daemon::status(label).await == TunnelStatus::Error
        {
            return Readiness::Failed;
        }
        polls = polls.wrapping_add(1);
        if started.elapsed() >= deadline {
            return Readiness::TimedOut;
        }
        tokio::time::sleep(READY_POLL).await;
    }
}

async fn listening(port: u16) -> bool {
    matches!(
        tokio::time::timeout(
            Duration::from_millis(200),
            tokio::net::TcpStream::connect(("127.0.0.1", port)),
        )
        .await,
        Ok(Ok(_))
    )
}

// The ready file `service_spec` handed the supervisor, read back from the
// argv it built so the two cannot name different paths
fn ready_file_of(spec: &daemon::ServiceSpec) -> Option<std::path::PathBuf> {
    let at = spec.args.iter().position(|a| a == "--ready-file")?;
    spec.args.get(at + 1).map(std::path::PathBuf::from)
}

/// The marker a supervisor left when it stopped for expired credentials. It
/// is removed here for the same reason as the ready file: the supervisor clears
/// it too, but `list` reads it before launchd has started that supervisor.
fn clear_auth_marker(spec: &daemon::ServiceSpec) {
    let Some(at) = spec.args.iter().position(|a| a == "--auth-marker") else {
        return;
    };
    if let Some(path) = spec.args.get(at + 1) {
        let _ = std::fs::remove_file(path);
    }
}

/// The marker a supervisor left when the tunnel spent its restart budget, and
/// the count behind it. Cleared here for the same reason as the auth marker:
/// `list` reads it before the new supervisor has started, and a budget that
/// began the start already spent would stop the first failure.
fn clear_crash_marker(spec: &daemon::ServiceSpec) {
    let Some(at) = spec.args.iter().position(|a| a == "--crash-marker") else {
        return;
    };
    if let Some(path) = spec.args.get(at + 1) {
        daemon::clear_crash_state(std::path::Path::new(path));
    }
}

fn is_quiet(spec: &daemon::ServiceSpec) -> bool {
    spec.args
        .windows(2)
        .any(|w| w[0] == "--log-level" && w[1] == "quiet")
}

/// How a start that found the service already running waits: on the port
/// alone, since only that supervisor can be holding it, and not on the ready
/// file, which an earlier start may have removed. A tunnel with no fixed port
/// has nothing more to look at.
async fn wait_running(label: &str, tunnel: &PersistentTunnel, deadline: Duration) -> Readiness {
    match &tunnel.spec {
        TunnelSpec::Access { local_port, .. } if *local_port != 0 => {
            wait_ready(label, None, Some(*local_port), deadline).await
        }
        _ => Readiness::Ready,
    }
}

/// Returns once the tunnel is listening, the job has failed, or the deadline
/// passes: an `Ok` means the tunnel was ready when looked at, not that the
/// request was sent.
pub async fn start_tunnel(account: Option<&str>, name: &str) -> Result<Started> {
    let (_, acct) = resolve(account)?;
    // Recorded before anything runs, so the watchdog that looks while the job
    // is still loading finds a start in flight and not a tunnel that died
    lifecycle::record_user(&acct.name, name, State::Starting);
    match start_inner(account, name).await {
        Ok(started) => {
            lifecycle::record_user(&acct.name, name, State::Up);
            Ok(started)
        }
        Err(err) => {
            // The one edge here that is not the user's: they asked for a
            // start and it did not happen, which is worth a notification
            // when it was the TUI that asked and nobody is reading stderr
            let edge = lifecycle::transition(&acct.name, name, State::Failed, Cause::Observed);
            lifecycle::announce(edge.as_slice());
            Err(err)
        }
    }
}

async fn start_inner(account: Option<&str>, name: &str) -> Result<Started> {
    let (config, acct) = resolve(account)?;
    let state = TunnelState::load()?;
    let tunnel = find_tunnel(&state, name, &acct.name)?;

    // A public tunnel whose backend, host rule or DNS record was removed
    // outside gtunnel would otherwise come up serving a 503
    if tunnel.is_expose() {
        let client = GcpClient::for_account(&acct);
        routes::ensure_route(&client, &acct, &tunnel).await?;
    }

    let spec = daemon::service_spec(&config, &tunnel)?;
    let deadline = start_deadline();
    // A start of a tunnel that is already up has nothing to do: going on would
    // remove the ready file its supervisor wrote once and never writes again,
    // and then wait the whole deadline for it to come back
    if daemon::status(&spec.label).await == TunnelStatus::Running {
        let readiness = wait_running(&spec.label, &tunnel, deadline).await;
        return started_or_failed(&tunnel, &acct, name, readiness, deadline);
    }

    // A unit written by an older gtunnel is rewritten before it is started
    daemon::install(&spec).await?;
    // A tunnel that started is started whether or not its log took the line
    let _ = daemon::log_event(
        &spec.log_path,
        &format!("starting {name} on {}", tunnel.display_url()),
    );
    // A file left by the previous run would read as ready before this one
    // has listened. The supervisor clears it too, but not before launchd has
    // started it, and this is the one place that is certain to run first.
    let ready_file = ready_file_of(&spec);
    if let Some(path) = &ready_file {
        let _ = std::fs::remove_file(path);
    }
    clear_auth_marker(&spec);
    clear_crash_marker(&spec);
    daemon::start(&spec.label).await?;

    let readiness = match (&ready_file, &tunnel.spec) {
        (Some(path), TunnelSpec::Access { local_port, .. }) => {
            let port = (is_quiet(&spec) && *local_port != 0).then_some(*local_port);
            wait_ready(&spec.label, Some(path), port, deadline).await
        }
        _ => {
            tokio::time::sleep(EXPOSE_SETTLE).await;
            if daemon::status(&spec.label).await == TunnelStatus::Error {
                Readiness::Failed
            } else {
                Readiness::Ready
            }
        }
    };
    started_or_failed(&tunnel, &acct, name, readiness, deadline)
}

// What a start answers once it has looked: the tunnel and its URL, or the
// failure with the newest hint its log gives
fn started_or_failed(
    tunnel: &PersistentTunnel,
    acct: &Account,
    name: &str,
    readiness: Readiness,
    deadline: Duration,
) -> Result<Started> {
    if readiness != Readiness::Ready {
        let found = last_hint(tunnel, acct.credential_file.is_some())?;
        let logged = found.as_ref().and_then(|(_, failure)| *failure);
        let hint = match (found.map(|(hint, _)| hint), readiness) {
            (Some(hint), _) => Some(hint),
            (None, Readiness::TimedOut) => Some(format!(
                "not listening after {}s",
                deadline.as_secs().max(1)
            )),
            (None, _) => None,
        };
        // The marker is the supervisor's own word that it stopped for
        // credentials; the log diagnosis is the same finding read from the
        // text when no marker was written
        let kind = stopped_failure(tunnel)
            .or(logged)
            .map_or(ErrorKind::Internal, Failure::kind);
        return Err(StartFailed {
            name: name.to_string(),
            hint,
            kind,
        }
        .into());
    }
    Ok(Started {
        name: name.to_string(),
        url: tunnel.display_url(),
    })
}

#[allow(clippy::print_stdout, clippy::print_stderr)]
fn print_started(started: &Started) {
    println!(
        "{} {}  {}",
        TunnelStatus::Running.symbol(),
        started.name,
        started.url
    );
}

pub async fn cmd_start(account: Option<&str>, name: &str) -> Result<()> {
    print_started(&start_tunnel(account, name).await.map_err(print_failed)?);
    Ok(())
}

// The newest log line gtunnel recognises, turned into an explanation, with the
// stop-class failure it names when it names one. The failure is read from the
// line and not from the hint's wording, so rewording a hint cannot change the
// exit code of a failed start.
fn last_hint(
    t: &PersistentTunnel,
    credential_file: bool,
) -> Result<Option<(String, Option<Failure>)>> {
    let path = t.log_path()?;
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(None);
    };
    Ok(text
        .lines()
        .rev()
        .find_map(|line| hint_of(line, credential_file)))
}

fn hint_of(line: &str, credential_file: bool) -> Option<(String, Option<Failure>)> {
    diagnose_log_line(line, credential_file).map(|hint| {
        (
            hint,
            Failure::from_line(line).filter(|failure| failure.is_stopping()),
        )
    })
}

pub async fn stop_tunnel(account: Option<&str>, name: &str) -> Result<()> {
    let (_, acct) = resolve(account)?;
    let state = TunnelState::load()?;
    let tunnel = find_tunnel(&state, name, &acct.name)?;
    // Before the stop, not after: a pass that looks in between would see a
    // running tunnel go away that nobody had said was meant to
    lifecycle::record_user(&acct.name, name, State::Stopped);
    daemon::stop(&daemon::platform_label(&acct.name, &tunnel.name)).await?;
    if let Ok(log) = tunnel.log_path() {
        let _ = daemon::log_event(&log, "stopped by gtunnel");
    }
    Ok(())
}

/// What `stop_by_name` ended, so each caller words its own answer.
#[derive(Debug, PartialEq, Eq)]
pub enum Stopped {
    Tunnel,
    Run,
}

/// Stop what a name means: a persistent tunnel first, then a live run, in the
/// order status and logs use. One function for the CLI and the MCP tool, so
/// the order cannot drift between them; with neither, `stop_tunnel` supplies
/// the usual not-found.
pub async fn stop_by_name(account: Option<&str>, name: &str) -> Result<Stopped> {
    let (_, acct) = resolve(account)?;
    let persistent = TunnelState::load()?
        .find_for_account(name, &acct.name)
        .is_some();
    if !persistent && crate::mcp::run::stop_run(&acct.name, name).await?.is_some() {
        return Ok(Stopped::Run);
    }
    stop_tunnel(account, name).await?;
    Ok(Stopped::Tunnel)
}

#[allow(clippy::print_stdout, clippy::print_stderr)]
pub async fn cmd_stop(account: Option<&str>, name: &str) -> Result<()> {
    stop_by_name(account, name).await?;
    println!("{} {name} stopped", TunnelStatus::Stopped.symbol());
    Ok(())
}

// What `gtunnel autostart` should do: nothing when it was only asked, and
// nothing when the record already says what was asked for
fn auto_start_change(current: bool, wanted: Option<bool>) -> Option<bool> {
    wanted.filter(|w| *w != current)
}

// The record is the side the user edits, so it changes first and the service
// manager is brought to it
fn set_record_auto_start(account: &str, name: &str, on: bool) -> Result<PersistentTunnel> {
    TunnelState::update(|state| {
        let tunnel = state
            .find_for_account_mut(name, account)
            .ok_or_else(|| GtunnelError::not_found(format!("Tunnel '{name}' not found")))?;
        tunnel.auto_start = on;
        Ok(tunnel.clone())
    })
}

#[allow(clippy::print_stdout, clippy::print_stderr)]
pub async fn cmd_auto_start(account: Option<&str>, name: &str, wanted: Option<bool>) -> Result<()> {
    let (config, acct) = resolve(account)?;
    let state = TunnelState::load()?;
    let tunnel = find_tunnel(&state, name, &acct.name)?;

    let Some(on) = auto_start_change(tunnel.auto_start, wanted) else {
        println!(
            "{name} auto-start is {}",
            if tunnel.auto_start { "on" } else { "off" }
        );
        return Ok(());
    };

    let updated = set_record_auto_start(&acct.name, name, on)?;
    let spec = daemon::service_spec(&config, &updated)?;
    daemon::set_auto_start(&spec).await?;
    println!("{name} auto-start is {}", if on { "on" } else { "off" });
    Ok(())
}

pub async fn restart_tunnel(account: Option<&str>, name: &str) -> Result<Started> {
    let (_, acct) = resolve(account)?;
    let state = TunnelState::load()?;
    let tunnel = find_tunnel(&state, name, &acct.name)?;
    lifecycle::record_user(&acct.name, name, State::Stopped);
    let _ = daemon::stop(&daemon::platform_label(&acct.name, &tunnel.name)).await;
    start_tunnel(account, name).await
}

pub async fn cmd_restart(account: Option<&str>, name: &str) -> Result<()> {
    print_started(&restart_tunnel(account, name).await.map_err(print_failed)?);
    Ok(())
}

pub async fn delete_tunnel(account: Option<&str>, name: &str) -> Result<()> {
    let (_, acct) = resolve(account)?;
    let state = TunnelState::load()?;
    let tunnel = find_tunnel(&state, name, &acct.name)?;

    // The relay route goes first: a backend left behind keeps serving a 503
    if tunnel.is_expose() {
        let expose = acct
            .expose
            .clone()
            .context("This account has no relay, but the tunnel is an Expose tunnel")?;
        let client = GcpClient::for_account(&acct);
        routes::remove_route(&client, &acct, &expose, &tunnel).await?;
    }

    let label = daemon::platform_label(&acct.name, &tunnel.name);
    let log_path = tunnel.log_path()?;
    // Gone from the ledger first: the stop below is the user's, and a row left
    // behind would announce the deleted tunnel as a crash
    lifecycle::forget(&acct.name, name);
    // A stop that failed for another reason is tolerated, as before, but one that
    // timed out leaves the job possibly running: removing the record would
    // orphan it
    if let Err(e) = daemon::stop(&label).await
        && crate::proc::is_timeout(&e)
    {
        return Err(e.context(format!(
            "Could not stop {name}; it was not deleted, and its job may still be running"
        )));
    }
    daemon::uninstall(&label).await?;
    // The log goes with the tunnel: nothing is left to own it
    daemon::remove_log(&log_path)?;
    // And its marker: delete then add is how a tunnel is renamed, and the new
    // one must not start out reading `auth expired`
    if let Ok(dir) = crate::config::config_dir() {
        daemon::remove_auth_marker_in(&dir, &label);
        daemon::clear_crash_state(&daemon::crash_marker_in(&dir, &label));
        let _ = std::fs::remove_file(daemon::listened_file_in(&dir, &label));
    }
    // Only the record is removed under the lock; the daemon work is done
    TunnelState::update(|state| {
        state.remove_for_account(name, &acct.name);
        Ok(())
    })
}

#[allow(clippy::print_stdout, clippy::print_stderr)]
pub async fn cmd_delete(account: Option<&str>, name: &str) -> Result<()> {
    delete_tunnel(account, name).await?;
    println!("Deleted {name}");
    Ok(())
}

#[allow(clippy::print_stdout, clippy::print_stderr)]
pub async fn cmd_logs(account: Option<&str>, name: &str, follow: bool, lines: usize) -> Result<()> {
    let (_, acct) = resolve(account)?;
    let state = TunnelState::load()?;
    // A persistent tunnel wins, as in stop; only without one does the name
    // mean a live run, whose log is the file its launch redirected to
    let path = match state.find_for_account(name, &acct.name) {
        Some(tunnel) => tunnel.log_path()?,
        None => match crate::mcp::run::live_run_log(&acct.name, name) {
            Some(path) => path?,
            None => find_tunnel(&state, name, &acct.name)?.log_path()?,
        },
    };

    // The end of the file, not all of it: these logs are talkative and the
    // lines asked for are at the end
    let text = daemon::read_tail(&path, daemon::TAIL_WINDOW);
    let tail: Vec<&str> = text.lines().rev().take(lines).collect();
    for line in tail.into_iter().rev() {
        println!("{line}");
    }
    if !follow {
        return Ok(());
    }

    // Poll the file's length rather than holding a handle, so a daemon that
    // rewrites the log is still followed
    let mut offset = std::fs::metadata(&path).map_or(0, |m| m.len());
    loop {
        tokio::time::sleep(FOLLOW_INTERVAL).await;
        // Only what arrived since the last look, so following a large log
        // does not re-read it on every tick. The offset moves by what was
        // read, not by a length taken before the read.
        let (fresh, next) = daemon::read_follow(&path, offset);
        offset = next;
        if fresh.is_empty() {
            continue;
        }
        print!("{fresh}");
        use std::io::Write;
        std::io::stdout().flush().ok();
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ListRowJson {
    pub status: String,
    pub name: String,
    pub mode: String,
    pub url: String,
    pub target: String,
    pub account: String,
    pub auto_start: bool,
    pub unmanaged: bool,
    /// A `gtunnel run`, which ends by itself. False on a declared tunnel, so an
    /// agent reads one schema for every row; `mode` still says what it is.
    pub run: bool,
    /// Unix seconds at which the run's TTL ends it; absent without a TTL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    /// The port to connect to. Null on a public tunnel, which has none, and
    /// always present, so a reader never has to parse it out of `url`.
    pub local_port: Option<u16>,
    /// One of `health_word`'s words. Only a running row with a local port is
    /// probed; a row that is not running is `stopped`, and a running one that
    /// cannot be probed is `unknown`, which claims nothing either way.
    pub health: &'static str,
}

impl ListRowJson {
    fn declared(tunnel: &PersistentTunnel, status: TunnelStatus) -> Self {
        Self::declared_with(
            tunnel,
            status,
            (status != TunnelStatus::Running)
                .then(|| stopped_failure(tunnel))
                .flatten(),
        )
    }

    fn declared_with(
        tunnel: &PersistentTunnel,
        status: TunnelStatus,
        marked: Option<Failure>,
    ) -> Self {
        Self {
            status: status_word(status).to_string(),
            name: tunnel.name.clone(),
            mode: tunnel.display_kind().to_string(),
            url: tunnel.display_url(),
            target: tunnel.display_target(),
            account: tunnel.account_name.clone(),
            auto_start: tunnel.auto_start,
            unmanaged: false,
            run: false,
            expires_at: None,
            local_port: tunnel.spec.local_port(),
            health: if status == TunnelStatus::Running {
                // built before its probe lands, which then overwrites it
                "unknown"
            } else {
                declared_health(false, marked, None, false, std::path::Path::new(""))
            },
        }
    }

    fn from_run(run: &crate::ephemeral::EphemeralRecord) -> Self {
        // `auto_start` is the declared row's: a run's tunnel is never auto-start
        Self {
            run: true,
            expires_at: run.expires_at(),
            ..Self::declared(&run.as_tunnel(), TunnelStatus::Running)
        }
    }

    // gtunnel does not own the process, so it is not probed: a failure would
    // be a finding about somebody else's tunnel
    fn unmanaged(ext: &crate::discovery::ExternalTunnel, account: &str) -> Self {
        let row = external_row(ext);
        Self {
            status: status_word(row.status).to_string(),
            name: row.name,
            mode: row.mode.to_string(),
            url: row.url,
            target: row.target,
            account: account.to_string(),
            auto_start: false,
            unmanaged: true,
            run: false,
            expires_at: None,
            local_port: ext.local_port,
            health: "unknown",
        }
    }
}

/// Health of a declared tunnel for every reader that shares `list --json`'s
/// words. `marked` is only consulted when the tunnel is not running: a running
/// one is probed, and a start has cleared the marker anyway.
pub(crate) fn declared_health(
    running: bool,
    marked: Option<Failure>,
    probe_latency_ms: Option<u128>,
    access: bool,
    log: &std::path::Path,
) -> &'static str {
    if let (false, Some(failure)) = (running, marked) {
        return credentials_word(crate::probe::HealthStatus::of_stopped(failure));
    }
    health_word(running, probe_latency_ms, access, log)
}

/// The two words a credential failure has in `list --json`: a lapsed login the
/// user renews, and a refusal (impersonation, key, configuration) they read
/// the log to fix.
fn credentials_word(status: crate::probe::HealthStatus) -> &'static str {
    match status {
        crate::probe::HealthStatus::AuthExpired => "auth_expired",
        _ => "credentials_refused",
    }
}

/// What the tunnel's supervisor stopped it for, when it did and no start has
/// cleared the marker since.
pub(crate) fn stopped_failure(tunnel: &PersistentTunnel) -> Option<Failure> {
    let label = daemon::platform_label(&tunnel.account_name, &tunnel.name);
    daemon::auth_marker_path(&label)
        .ok()
        .and_then(|m| daemon::read_auth_marker(&m))
}

/// Why a stopped tunnel's supervisor gave up on restarting, when it did.
pub(crate) fn stopped_for_budget(tunnel: &PersistentTunnel) -> Option<String> {
    let label = daemon::platform_label(&tunnel.account_name, &tunnel.name);
    daemon::crash_reason_in(&crate::config::config_dir().ok()?, &label)
}

/// The round trip of a probe of a local tunnel port, or `None` without an
/// answer. `log` is read to tell a refusal from a silent close; no log to read
/// means a silent close is taken as an answer.
pub(crate) async fn probe_local(
    local_port: u16,
    log: &std::path::Path,
    socks: bool,
) -> Option<u128> {
    crate::probe::probe_access_port(
        socks,
        &format!("127.0.0.1:{local_port}"),
        crate::settings::current().list_probe_timeout,
        log,
    )
    .await
    .map(|d| d.as_millis())
}

/// A probe that got no answer is named by the log: expired credentials are
/// `auth_expired`, not just `unhealthy`. A crash loop needs restarts over
/// time, which one call cannot see. A stopped row is not probed, so the marker
/// is read where the row is built, not here. A row that is not running is
/// `stopped`, never `unknown`: `unknown` is for a running one that cannot be
/// probed, so a reader can tell "down" from "no answer to give".
pub(crate) fn health_word(
    running: bool,
    probe_latency_ms: Option<u128>,
    access: bool,
    log: &std::path::Path,
) -> &'static str {
    match (running, probe_latency_ms) {
        (true, Some(_)) => "healthy",
        (true, None) if access => match crate::probe::failed_health(log, None) {
            status @ (crate::probe::HealthStatus::AuthExpired
            | crate::probe::HealthStatus::CredentialsRefused) => credentials_word(status),
            _ => "unhealthy",
        },
        (false, _) => "stopped",
        (true, None) => "unknown",
    }
}

/// The rows of `list --json` and of `gtunnel_list_tunnels`, built in one place
/// because two copies of the schema drifted: a field added to one never
/// reached the other. `include_unmanaged` adds the `pid N` rows discovery
/// finds, which the CLI has always listed and MCP never has.
pub async fn list_rows_json(acct: &Account, include_unmanaged: bool) -> Result<Vec<ListRowJson>> {
    let state = TunnelState::load()?;
    let mut rows = Vec::new();
    // (row index, local port, log, SOCKS) of every running row that has a port
    let mut probes = Vec::new();
    for tunnel in state.tunnels_for_account(&acct.name) {
        let status = tunnel_status(tunnel).await;
        let row = ListRowJson::declared(tunnel, status);
        if let (TunnelStatus::Running, Some(port)) = (status, row.local_port) {
            let log = tunnel.log_path().unwrap_or_default();
            probes.push((rows.len(), port, log, tunnel.is_socks()));
        }
        rows.push(row);
    }
    for run in crate::ephemeral::live_runs(&acct.name).unwrap_or_default() {
        let row = ListRowJson::from_run(&run);
        if let Some(port) = row.local_port {
            let log = crate::mcp::run::run_log_path(&run.account_name, &run.name);
            probes.push((rows.len(), port, log.unwrap_or_default(), false));
        }
        rows.push(row);
    }
    if include_unmanaged {
        for ext in discovered(&state).await {
            rows.push(ListRowJson::unmanaged(&ext, &acct.name));
        }
    }

    let mut set = tokio::task::JoinSet::new();
    for (index, port, log, socks) in probes {
        set.spawn(async move {
            let latency = probe_local(port, &log, socks).await;
            (index, health_word(true, latency, true, &log))
        });
    }
    fill_health(&mut rows, set).await;
    Ok(rows)
}

/// Drained one task at a time, not with `join_all`, which re-raises a task's
/// panic: one probe that dies would take the whole list with it. Its row keeps
/// `unknown`, which is the truth about a probe that never reported.
async fn fill_health(
    rows: &mut [ListRowJson],
    mut set: tokio::task::JoinSet<(usize, &'static str)>,
) {
    while let Some(joined) = set.join_next().await {
        if let Ok((index, health)) = joined {
            rows[index].health = health;
        }
    }
}

#[allow(clippy::print_stdout, clippy::print_stderr)]
pub async fn cmd_list(account: Option<&str>, json: bool) -> Result<()> {
    let (_, acct) = resolve(account)?;
    // A run whose process died still has a live gcloud and a record, so it would
    // be listed as a tunnel nobody is watching. The lines go to stderr, which
    // keeps `--json` parseable
    for line in crate::ephemeral::reap_orphans(std::slice::from_ref(&acct)).await {
        eprintln!("{line}");
    }
    if json {
        let rows = list_rows_json(&acct, true).await?;
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }

    let state = TunnelState::load()?;
    let tunnels = state.tunnels_for_account(&acct.name);
    let external = external_rows().await;
    let runs = crate::ephemeral::live_runs(&acct.name).unwrap_or_default();
    // Entries of a kind a newer gtunnel wrote: named, so a missing row is never
    // a mystery, and never edited
    let unsupported = crate::state::unsupported_tunnels().unwrap_or_default();
    let mut notes = unsupported_notes(&unsupported, &acct.name);
    notes.extend(unreadable_run_notes(
        &crate::ephemeral::unreadable_records().unwrap_or_default(),
        &acct.name,
    ));

    if tunnels.is_empty() && runs.is_empty() && notes.is_empty() {
        println!("No tunnels for account '{}'", acct.name);
        return Ok(());
    }
    // Every row is collected first: the columns cannot be sized until the
    // unmanaged tunnels below have been discovered too.
    let mut rows = Vec::new();
    for tunnel in tunnels {
        let status = tunnel_status(tunnel).await;
        let marked = (status != TunnelStatus::Running)
            .then(|| stopped_failure(tunnel))
            .flatten();
        let spent = (status != TunnelStatus::Running)
            .then(|| stopped_for_budget(tunnel))
            .flatten();
        rows.push(
            ListRow::from_tunnel(status, tunnel)
                .stopped_for_credentials(marked)
                .stopped_for_budget(spent.as_deref()),
        );
    }
    rows.extend(runs.iter().map(ListRow::from_run));
    rows.extend(external);

    let layout = ListLayout::fit(&rows);
    println!("{}", layout.header());
    for row in &rows {
        println!("{}", row.render(&layout));
    }
    for note in notes {
        println!("{note}");
    }
    Ok(())
}

/// One line per run record this version cannot parse, for the account it names
/// or for every account when it names none. The run is not in the table above
/// because nothing in the file can be trusted to fill a column.
fn unreadable_run_notes(
    items: &[crate::ephemeral::UnreadableRecord],
    account: &str,
) -> Vec<String> {
    items
        .iter()
        .filter(|r| r.account.as_deref().is_none_or(|a| a == account))
        .map(|r| {
            format!(
                "  run record {} cannot be read by this version; its ports stay reserved",
                r.file
            )
        })
        .collect()
}

/// One line per saved tunnel this version cannot read. It sits under the table
/// and not in it because it has no status, port or target to put in a column.
fn unsupported_notes(items: &[crate::state::UnsupportedTunnel], account: &str) -> Vec<String> {
    items
        .iter()
        .filter(|t| t.account_name == account)
        .map(|t| format!("  {}  unsupported by this version ({})", t.name, t.kind))
        .collect()
}

// IAP tunnels started outside gtunnel hold ports and confuse `doctor`, so the
// list names them instead of pretending they are not there
async fn external_rows() -> Vec<ListRow> {
    let Ok(state) = crate::state::TunnelState::load() else {
        return Vec::new();
    };
    discovered(&state).await.iter().map(external_row).collect()
}

async fn discovered(state: &TunnelState) -> Vec<crate::discovery::ExternalTunnel> {
    crate::discovery::classify(&crate::discovery::snapshot(), state).await
}

fn external_row(external: &crate::discovery::ExternalTunnel) -> ListRow {
    ListRow {
        status: TunnelStatus::Running,
        name: format!("pid {}", external.pid),
        mode: "access",
        url: match external.local_port {
            Some(port) => format!("localhost:{port}"),
            None => "-".to_string(),
        },
        target: match &external.zone {
            Some(zone) => format!("{}:{} ({zone})", external.target, external.remote_port),
            None => format!("{}:{}", external.target, external.remote_port),
        },
        note: Some("  [not managed by gtunnel]".to_string()),
    }
}

#[allow(clippy::print_stdout, clippy::print_stderr)]
pub async fn cmd_zones(account: Option<&str>, default: Option<&str>) -> Result<()> {
    let (_, acct) = resolve(account)?;
    let client = GcpClient::for_account(&acct);
    let zones = compute::list_zones(&client, &acct.project).await?;

    let Some(zone) = default else {
        for name in zones {
            let marker = if name == acct.default_zone { "*" } else { " " };
            println!("{marker} {name}");
        }
        return Ok(());
    };

    if !zones.iter().any(|z| z == zone) {
        bail!("Zone '{zone}' does not exist in project '{}'", acct.project);
    }
    crate::config::update_config(|config| {
        config.get_account_mut(Some(&acct.name))?.default_zone = zone.to_string();
        Ok(())
    })?;
    println!("Default zone for '{}' is now {zone}", acct.name);
    Ok(())
}

#[cfg(test)]
mod new_tunnel_tests {
    use super::*;

    // `add` without `-s` printed stopped and started the tunnel anyway: the
    // record said auto_start, so install() bootstrapped a RunAtLoad plist
    #[test]
    fn a_new_access_tunnel_does_not_auto_start() {
        let t = new_access_tunnel(
            "db",
            "dev",
            AccessTarget::Instance {
                instance: "bastion".to_string(),
                zone: "europe-west1-b".to_string(),
            },
            5432,
            15432,
        );
        assert!(!t.auto_start);
        assert_eq!(t.name, "db");
        assert_eq!(t.account_name, "dev");
    }

    #[test]
    fn an_unreadable_run_record_is_named_under_the_list() {
        let record = |file: &str, account: Option<&str>| crate::ephemeral::UnreadableRecord {
            file: file.to_string(),
            reason: "unknown variant".to_string(),
            account: account.map(str::to_string),
            local_port: None,
            relay_port: None,
        };
        let notes = unreadable_run_notes(
            &[
                record("dev-mesh.json", Some("dev")),
                record("prod-x.json", Some("prod")),
                record("odd.json", None),
            ],
            "dev",
        );
        assert_eq!(notes.len(), 2);
        assert!(notes[0].contains("dev-mesh.json"));
        assert!(notes[1].contains("odd.json"));
    }

    #[test]
    fn a_tunnel_of_a_newer_kind_is_listed_as_unsupported_for_its_own_account_only() {
        let item = |name: &str, account: &str| crate::state::UnsupportedTunnel {
            name: name.to_string(),
            account_name: account.to_string(),
            kind: "mesh_relay".to_string(),
            raw: String::new(),
        };
        let notes = unsupported_notes(&[item("mesh", "dev"), item("other", "prod")], "dev");
        assert_eq!(
            notes,
            vec!["  mesh  unsupported by this version (mesh_relay)".to_string()]
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A live run: this test process is the pid, so `is_alive` holds.
    fn live_run(name: &str, account: &str, local_port: u16) -> crate::ephemeral::EphemeralRecord {
        crate::ephemeral::EphemeralRecord {
            name: name.to_string(),
            account_name: account.to_string(),
            pid: std::process::id(),
            spec: TunnelSpec::Access {
                target: AccessTarget::Instance {
                    instance: "bastion".to_string(),
                    zone: "europe-west1-b".to_string(),
                },
                remote_port: 5432,
                local_port,
            },
            started_at: 1_700_000_000,
            ttl_secs: None,
            pid_start: None,
            owner_pid: None,
            owner_start: None,
        }
    }

    fn public_tunnel() -> PersistentTunnel {
        PersistentTunnel {
            name: "app".to_string(),
            account_name: "dev".to_string(),
            auto_start: false,
            spec: TunnelSpec::Expose {
                local_target: "localhost:8080".to_string(),
                domain: "example.com".to_string(),
                hostname: "app.example.com".to_string(),
                relay_port: 9000,
                private: false,
            },
        }
    }

    const NO_LOG: &str = "/nonexistent/gtunnel-test.log";

    #[test]
    fn a_running_tunnel_that_answered_the_probe_is_healthy() {
        assert_eq!(health_word(true, Some(3), true, NO_LOG.as_ref()), "healthy");
    }

    #[test]
    fn a_running_access_tunnel_without_an_answer_is_unhealthy() {
        assert_eq!(health_word(true, None, true, NO_LOG.as_ref()), "unhealthy");
    }

    #[test]
    fn a_fresh_credential_failure_in_the_log_makes_a_silent_tunnel_auth_expired() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("db.log");
        std::fs::write(&log, "ERROR: Reauthentication required.\n").unwrap();
        assert_eq!(health_word(true, None, true, &log), "auth_expired");
    }

    #[test]
    fn a_stopped_tunnel_is_stopped_whatever_a_probe_said() {
        assert_eq!(health_word(false, None, true, NO_LOG.as_ref()), "stopped");
        assert_eq!(
            health_word(false, Some(3), true, NO_LOG.as_ref()),
            "stopped"
        );
    }

    #[test]
    fn a_running_public_tunnel_is_unknown_because_it_has_no_port_to_probe() {
        assert_eq!(health_word(true, None, false, NO_LOG.as_ref()), "unknown");
    }

    #[test]
    fn an_access_row_carries_its_local_port_and_starts_unknown() {
        let run = live_run("scratch", "dev", 15999);
        let row = ListRowJson::from_run(&run);
        assert_eq!(row.local_port, Some(15999));
        assert_eq!(row.health, "unknown");
        assert!(row.run);
    }

    #[tokio::test]
    async fn a_probe_task_that_fails_leaves_its_row_unknown_and_the_rest_filled() {
        let mut rows = vec![
            ListRowJson::from_run(&live_run("scratch", "dev", 15999)),
            ListRowJson::from_run(&live_run("broken", "dev", 16000)),
        ];
        let mut set = tokio::task::JoinSet::new();
        set.spawn(async { (0, "healthy") });
        set.spawn(async { panic!("a probe task that dies") });
        fill_health(&mut rows, set).await;
        assert_eq!(rows[0].health, "healthy");
        assert_eq!(rows[1].health, "unknown");
    }

    #[test]
    fn a_public_row_serialises_local_port_as_null() {
        let row = ListRowJson::declared(&public_tunnel(), TunnelStatus::Running);
        let json = serde_json::to_value(&row).unwrap();
        assert!(json["local_port"].is_null(), "{json}");
        assert!(json.as_object().unwrap().contains_key("local_port"));
        assert_eq!(json["health"], "unknown");
    }

    fn first_choice(name: &str) -> u16 {
        allocate_port(
            name,
            ACCESS_PORT_BASE,
            ACCESS_PORT_SPAN,
            &Default::default(),
            local_port_is_free,
        )
        .unwrap()
    }

    #[test]
    fn an_explicit_port_a_live_run_of_another_account_holds_is_refused() {
        let _temp = crate::config::testing::TempConfigDir::new();
        let port = first_choice("db");
        live_run("scratch", "prod", port).save().unwrap();
        let err = pick_local_port(&TunnelState::default(), "db", Some(port)).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("Local port {port} is already used by the run 'scratch'")
        );
    }

    #[test]
    fn the_automatic_port_skips_one_a_live_run_holds() {
        let _temp = crate::config::testing::TempConfigDir::new();
        let wanted = first_choice("db");
        live_run("scratch", "dev", wanted).save().unwrap();
        let got = pick_local_port(&TunnelState::default(), "db", None).unwrap();
        assert_ne!(got, wanted);
        assert!((ACCESS_PORT_BASE..ACCESS_PORT_BASE + ACCESS_PORT_SPAN).contains(&got));
    }

    #[test]
    fn a_dead_run_record_does_not_hold_its_port() {
        let _temp = crate::config::testing::TempConfigDir::new();
        let port = first_choice("db");
        let mut dead = live_run("gone", "dev", port);
        dead.pid = crate::proc::NO_SUCH_PID;
        dead.save().unwrap();
        assert_eq!(
            pick_local_port(&TunnelState::default(), "db", Some(port)).unwrap(),
            port
        );
    }

    // systemd leaves a job that exited 78 `failed`, which reads as Error
    #[test]
    fn a_row_that_is_down_for_expired_credentials_says_so_whatever_down_means() {
        let tunnel = PersistentTunnel {
            name: "db".to_string(),
            account_name: "dev".to_string(),
            auto_start: false,
            spec: TunnelSpec::Access {
                target: crate::state::AccessTarget::Instance {
                    instance: "bastion".to_string(),
                    zone: "europe-west1-b".to_string(),
                },
                remote_port: 5432,
                local_port: 15432,
            },
        };
        for status in [TunnelStatus::Stopped, TunnelStatus::Error] {
            let row = ListRowJson::declared_with(&tunnel, status, Some(Failure::LoginExpired));
            assert_eq!(row.health, "auth_expired", "{status:?}");
        }
        let row = ListRowJson::declared_with(&tunnel, TunnelStatus::Stopped, None);
        assert_eq!(row.health, "stopped");
    }

    #[test]
    fn a_stopped_row_reads_stopped_and_a_running_unprobed_row_does_not() {
        let tunnel = access_tunnel();
        for status in [TunnelStatus::Stopped, TunnelStatus::Error] {
            let row = ListRowJson::declared_with(&tunnel, status, None);
            assert_eq!(row.health, "stopped", "{status:?}");
        }
        // list_rows_json builds every declared row before its probe lands
        let row = ListRowJson::declared_with(&tunnel, TunnelStatus::Running, None);
        assert_eq!(row.health, "unknown");
    }

    #[test]
    fn a_running_public_row_stays_unknown_and_a_stopped_one_is_stopped() {
        let running = ListRowJson::declared_with(&public_tunnel(), TunnelStatus::Running, None);
        assert_eq!(running.health, "unknown");
        let stopped = ListRowJson::declared_with(&public_tunnel(), TunnelStatus::Stopped, None);
        assert_eq!(stopped.health, "stopped");
    }

    #[test]
    fn a_run_row_is_never_stopped() {
        let row = ListRowJson::from_run(&live_run("scratch", "dev", 15999));
        assert_eq!(row.health, "unknown");
        // A run ends with its ttl, so nothing starts it at login
        assert!(!row.auto_start);
        assert!(row.run);
    }

    #[tokio::test]
    async fn a_running_tunnel_is_ready_once_its_port_answers_without_a_ready_file() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut tunnel = access_tunnel();
        if let TunnelSpec::Access { local_port, .. } = &mut tunnel.spec {
            *local_port = listener.local_addr().unwrap().port();
        }
        let began = std::time::Instant::now();
        let got = wait_running("com.gtunnel.test.running", &tunnel, Duration::from_secs(5)).await;
        assert_eq!(got, Readiness::Ready);
        assert!(began.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn a_running_tunnel_whose_port_never_answers_times_out() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut tunnel = access_tunnel();
        if let TunnelSpec::Access { local_port, .. } = &mut tunnel.spec {
            *local_port = port;
        }
        let got = wait_running(
            "com.gtunnel.test.running",
            &tunnel,
            Duration::from_millis(400),
        )
        .await;
        assert_eq!(got, Readiness::TimedOut);
    }

    // The TUI and `cmd_expose` read a failed start through `Printed`, so it
    // says what the start said
    #[test]
    fn a_printed_failure_reads_as_the_failure_itself() {
        let failed = || StartFailed {
            name: "db".to_string(),
            hint: Some("port 15432 is in use".to_string()),
            kind: ErrorKind::Internal,
        };
        assert_eq!(Printed(failed()).to_string(), failed().to_string());
        assert!(Printed(failed()).to_string().contains("db failed to start"));
    }

    #[test]
    fn the_start_deadline_is_the_one_in_config_toml() {
        let _dir = crate::config::testing::TempConfigDir::new();
        let root = crate::config::config_dir().unwrap();
        std::fs::write(root.join("config.toml"), "start_deadline = \"45s\"\n").unwrap();
        assert_eq!(
            start_deadline(),
            crate::settings::current().start_deadline,
            "read through the settings"
        );
        assert_ne!(start_deadline(), Duration::ZERO);
    }

    // A tunnel with no fixed port has nothing to listen for, so an already
    // running one is ready at once instead of waiting out the deadline
    #[tokio::test]
    async fn a_running_tunnel_with_no_fixed_port_is_ready_at_once() {
        let mut tunnel = access_tunnel();
        if let TunnelSpec::Access { local_port, .. } = &mut tunnel.spec {
            *local_port = 0;
        }
        let began = std::time::Instant::now();
        let readiness = wait_running(
            "com.gtunnel.test.no-such-job",
            &tunnel,
            Duration::from_millis(300),
        )
        .await;
        assert_eq!(readiness, Readiness::Ready);
        assert!(
            began.elapsed() < Duration::from_millis(300),
            "{:?}",
            began.elapsed()
        );
    }

    // A stopped tunnel says why it stopped: the supervisor's marker is read
    #[test]
    fn a_stopped_row_names_the_login_its_supervisor_stopped_on() {
        let _dir = crate::config::testing::TempConfigDir::new();
        let tunnel = access_tunnel();
        let label = daemon::platform_label(&tunnel.account_name, &tunnel.name);
        let marker = daemon::auth_marker_path(&label).unwrap();
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, Failure::LoginExpired.slug()).unwrap();
        let row = ListRowJson::declared(&tunnel, TunnelStatus::Stopped);
        assert_eq!(row.health, "auth_expired");
    }

    fn access_tunnel() -> PersistentTunnel {
        PersistentTunnel {
            name: "db".to_string(),
            account_name: "dev".to_string(),
            auto_start: false,
            spec: TunnelSpec::Access {
                target: crate::state::AccessTarget::Instance {
                    instance: "bastion".to_string(),
                    zone: "europe-west1-b".to_string(),
                },
                remote_port: 5432,
                local_port: 15432,
            },
        }
    }

    #[test]
    fn get_status_health_for_a_stopped_marked_tunnel_is_auth_expired() {
        let none = NO_LOG.as_ref();
        assert_eq!(
            declared_health(false, Some(Failure::LoginExpired), None, true, none),
            "auth_expired"
        );
        assert_eq!(declared_health(false, None, None, true, none), "stopped");
        assert_eq!(
            declared_health(true, Some(Failure::LoginExpired), Some(3), true, none),
            "healthy"
        );
    }

    #[test]
    fn get_status_health_for_a_stopped_refused_tunnel_is_credentials_refused() {
        let none = NO_LOG.as_ref();
        for failure in [
            Failure::ImpersonationDenied,
            Failure::KeyInvalid,
            Failure::ConfigurationMissing,
        ] {
            assert_eq!(
                declared_health(false, Some(failure), None, true, none),
                "credentials_refused",
                "{failure:?}"
            );
        }
    }

    #[test]
    fn a_fresh_impersonation_failure_in_the_log_makes_a_silent_tunnel_credentials_refused() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("db.log");
        std::fs::write(&log, "ERROR: Failed to impersonate [sa@example.invalid].\n").unwrap();
        assert_eq!(health_word(true, None, true, &log), "credentials_refused");
    }

    #[test]
    fn starting_a_tunnel_clears_the_marker_its_last_run_left() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("t.auth");
        std::fs::write(&marker, "1\n").unwrap();
        let spec = daemon::ServiceSpec {
            label: "com.gtunnel.dev.db".to_string(),
            program: "gtunnel".into(),
            args: vec![
                "__supervise".to_string(),
                "--auth-marker".to_string(),
                marker.to_string_lossy().to_string(),
                "--".to_string(),
            ],
            log_path: dir.path().join("t.log"),
            env: vec![],
            auto_start: false,
            description: String::new(),
        };
        clear_auth_marker(&spec);
        assert!(!marker.exists());
    }

    #[test]
    fn start_clears_the_crash_marker() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("com.gtunnel.dev.db.crash");
        let history = dir.path().join("com.gtunnel.dev.db.restarts");
        let other = dir.path().join("com.gtunnel.dev.cache.crash");
        for f in [&marker, &history, &other] {
            std::fs::write(f, "exit status: 1\n").unwrap();
        }
        let spec = daemon::ServiceSpec {
            label: "com.gtunnel.dev.db".to_string(),
            program: "gtunnel".into(),
            args: vec![
                "__supervise".to_string(),
                "--crash-marker".to_string(),
                marker.to_string_lossy().to_string(),
                "--".to_string(),
            ],
            log_path: dir.path().join("t.log"),
            env: vec![],
            auto_start: false,
            description: String::new(),
        };
        clear_crash_marker(&spec);
        assert!(!marker.exists());
        assert!(!history.exists(), "the count goes with the marker");
        assert!(other.exists(), "another tunnel's marker is not touched");
    }

    #[tokio::test]
    async fn wait_ready_returns_as_soon_as_the_ready_file_appears() {
        let dir = std::env::temp_dir().join(format!("gtunnel-ready-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("t.ready");
        let _ = std::fs::remove_file(&file);
        let writer = file.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            std::fs::write(writer, "").unwrap();
        });
        let began = std::time::Instant::now();
        let got = wait_ready(
            "com.gtunnel.test.ready-file",
            Some(&file),
            None,
            Duration::from_secs(10),
        )
        .await;
        let took = began.elapsed();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(got, Readiness::Ready);
        assert!(took >= Duration::from_millis(300), "{took:?}");
        assert!(took < Duration::from_secs(1), "{took:?}");
    }

    #[tokio::test]
    async fn wait_ready_accepts_a_listening_port_when_no_file_will_come() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let got = wait_ready(
            "com.gtunnel.test.port",
            None,
            Some(port),
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(got, Readiness::Ready);
    }

    #[tokio::test]
    async fn wait_ready_fails_at_the_deadline_with_the_hint() {
        // The deadline an operator would set, read the way `start` reads it
        let deadline = Duration::from_millis(200);
        let dir = std::env::temp_dir().join(format!("gtunnel-never-{}", std::process::id()));
        let began = std::time::Instant::now();
        let got = wait_ready(
            "com.gtunnel.test.never",
            Some(&dir.join("never.ready")),
            None,
            deadline,
        )
        .await;
        assert_eq!(got, Readiness::TimedOut);
        assert!(began.elapsed() < Duration::from_secs(2));
        // `start_tunnel` turns that into the hint the log gives, or this one
        let hint = format!("not listening after {}s", deadline.as_secs().max(1));
        let failed = StartFailed {
            name: "db".into(),
            hint: Some(hint),
            kind: ErrorKind::Internal,
        };
        assert!(failed.to_string().contains("not listening after 1s"));
        assert!(failed.to_string().contains("Logs: gtunnel logs db"));
    }

    #[test]
    fn a_failed_start_renders_the_hint_and_the_logs_line() {
        let e = StartFailed {
            name: "db".into(),
            hint: Some("IAP refused the connection".into()),
            kind: ErrorKind::Internal,
        };
        assert_eq!(
            e.to_string(),
            "db failed to start\n  IAP refused the connection\n  Logs: gtunnel logs db"
        );
    }

    #[test]
    fn both_expired_credentials_log_lines_read_as_a_login_failure() {
        for line in [
            "Reauthentication required, please rerun gcloud auth login",
            "ERROR: please run gcloud auth login",
        ] {
            let (_, failure) = hint_of(line, false).expect("a hint");
            assert_eq!(failure, Some(Failure::LoginExpired), "{line}");
        }
        let (_, other) = hint_of("bind: Address already in use", false).expect("a hint");
        assert_eq!(other, None);
    }

    // The kind of a failed start follows the failure the log names: a missing
    // configuration is a usage error, a denied impersonation an auth one
    #[test]
    fn a_log_line_names_the_kind_a_failed_start_exits_with() {
        let kind = |line| {
            let (_, failure) = hint_of(line, false).expect("a hint");
            failure.map_or(ErrorKind::Internal, Failure::kind)
        };
        assert_eq!(kind("ERROR: Failed to impersonate [x]."), ErrorKind::Auth);
        assert_eq!(
            kind("ERROR: The configuration [work] does not exist."),
            ErrorKind::Usage
        );
        assert_eq!(kind("bind: Address already in use"), ErrorKind::Internal);
    }

    #[test]
    fn a_failed_start_without_a_hint_has_two_lines() {
        let e = StartFailed {
            name: "db".into(),
            hint: None,
            kind: ErrorKind::Internal,
        };
        assert_eq!(e.to_string(), "db failed to start\n  Logs: gtunnel logs db");
    }

    #[test]
    fn access_target_splits_host_and_port() {
        assert_eq!(
            parse_access_target("bastion:5432").expect("parse"),
            ("bastion".to_string(), 5432)
        );
    }

    #[test]
    fn access_target_needs_a_port() {
        let err = parse_access_target("bastion").expect_err("should fail");
        assert!(err.to_string().contains("expected INSTANCE:PORT"), "{err}");
    }

    #[test]
    fn access_target_rejects_a_port_that_is_not_a_number() {
        let err = parse_access_target("bastion:http").expect_err("should fail");
        assert!(err.to_string().contains("expected INSTANCE:PORT"), "{err}");
    }

    #[test]
    fn access_target_accepts_an_ip_host() {
        assert_eq!(
            parse_access_target("10.0.0.5:5432").expect("parse"),
            ("10.0.0.5".to_string(), 5432)
        );
    }

    // `gtunnel autostart db` with no flag asks a question. It must not answer it
    // by changing anything, least of all by loading a job into launchd.
    #[test]
    fn asking_without_a_flag_changes_nothing() {
        assert_eq!(auto_start_change(true, None), None);
        assert_eq!(auto_start_change(false, None), None);
        assert_eq!(auto_start_change(false, Some(false)), None);
        assert_eq!(auto_start_change(true, Some(true)), None);
        assert_eq!(auto_start_change(false, Some(true)), Some(true));
        assert_eq!(auto_start_change(true, Some(false)), Some(false));
    }

    #[test]
    fn turning_auto_start_off_clears_the_record() {
        let _temp = crate::config::testing::TempConfigDir::new();
        let mut state = TunnelState::default();
        state.tunnels.push(PersistentTunnel {
            name: "db".to_string(),
            account_name: "dev".to_string(),
            auto_start: true,
            spec: TunnelSpec::Access {
                target: crate::state::AccessTarget::Instance {
                    instance: "postgres-1".to_string(),
                    zone: "europe-west1-b".to_string(),
                },
                remote_port: 5432,
                local_port: 15432,
            },
        });
        state.save().expect("save");

        let updated = set_record_auto_start("dev", "db", false).expect("update");
        assert!(!updated.auto_start);
        let reloaded = TunnelState::load().expect("load");
        assert!(
            !reloaded
                .find_for_account("db", "dev")
                .expect("tunnel")
                .auto_start,
            "the record on disk is what the next doctor run reads"
        );
    }
    #[tokio::test]
    async fn verify_instance_missing_suggests_zones() {
        use crate::gcp::{Endpoints, GcpClient, TokenSource};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(
                "/compute/v1/projects/proj-1/zones/europe-west1-b/instances/missing-instance",
            ))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let client = GcpClient::new(
            TokenSource::Static("tok".to_string()),
            Endpoints::single(&server.uri()),
        );
        let acct = Account {
            name: "dev".to_string(),
            gcloud_configuration: "dev".to_string(),
            project: "proj-1".to_string(),
            default_zone: "europe-west1-b".to_string(),
            impersonate_service_account: None,
            credential_file: None,
            expose: None,
        };
        let err = verify_instance_with_client(&client, &acct, "europe-west1-b", "missing-instance")
            .await
            .expect_err("should bail");
        let msg = format!("{err:#}");
        assert!(msg.contains(
            "Instance 'missing-instance' not found in zone 'europe-west1-b' of project 'proj-1'"
        ));
        assert!(msg.contains("Run `gtunnel zones` to check available zones"));
    }

    #[tokio::test]
    async fn a_lookup_that_fell_back_to_the_default_warns_once() {
        // The existence check asks the same API the failed lookup did, so it
        // would only repeat the same refusal as a second warning
        use crate::gcp::{Endpoints, GcpClient, TokenSource};
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let client = GcpClient::new(
            TokenSource::Static("tok".to_string()),
            Endpoints::single(&server.uri()),
        );
        let acct = Account {
            name: "dev".to_string(),
            gcloud_configuration: "dev".to_string(),
            project: "proj-1".to_string(),
            default_zone: "europe-west1-b".to_string(),
            impersonate_service_account: None,
            credential_file: None,
            expose: None,
        };
        let mut warnings = Vec::new();
        let zone = instance_zone_with(&client, &acct, None, "bastion", false, &mut warnings)
            .await
            .expect("falls back to the default zone");
        assert_eq!(zone, "europe-west1-b");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("using the account's default zone"));
        let asked = server.received_requests().await.unwrap_or_default();
        assert_eq!(asked.len(), 1, "only the lookup asks the API");
    }

    #[test]
    fn dest_group_add_needs_no_zone() {
        // A destination group is addressed by region, so an account saved
        // without a zone must not be refused for lacking one
        let req = AddRequest {
            name: "db",
            target: "10.0.0.10:5432",
            via: None,
            zone: None,
            local_port: None,
            dest_group: Some("group"),
            region: Some("europe-west1"),
            network: None,
            socks: false,
            start: false,
        };
        req.validate().expect("no zone is asked for");
    }

    // A SOCKS tunnel's target is the instance, bare or with its ssh port; a
    // host behind it, `--via` or a destination group is a different tunnel
    #[test]
    fn a_socks_add_names_only_its_instance() {
        let req = |target, via, dest_group| AddRequest {
            name: "db",
            target,
            via,
            zone: None,
            local_port: None,
            dest_group,
            region: None,
            network: None,
            socks: true,
            start: false,
        };
        req("bastion", None, None)
            .validate()
            .expect("a bare instance");
        req("bastion:22", None, None)
            .validate()
            .expect("the instance and its ssh port");
        assert!(
            req("bastion:5432", None, None).validate().is_err(),
            "a port other than ssh's"
        );
        assert!(req("-oProxyCommand=id", None, None).validate().is_err());
        assert!(req("bastion", Some("x"), None).validate().is_err());
        assert!(req("bastion", None, Some("g")).validate().is_err());
        assert_eq!(socks_instance("bastion").expect("bare"), "bastion");
        assert_eq!(socks_instance("bastion:22").expect("ssh port"), "bastion");
    }
}
