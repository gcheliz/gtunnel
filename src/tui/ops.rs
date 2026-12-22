use anyhow::{bail, Context, Result};
use std::collections::HashSet;

use super::app::{
    AccountEdit, EditTunnel, MoveTunnel, NewAccount, NewTunnel, Op, OpResult, RenameTunnel,
    TunnelEntry, TunnelKind, TunnelMode,
};
use crate::commands::access::{
    delete_tunnel, restart_tunnel, start_tunnel, stop_by_name, stop_tunnel, Started,
};
use crate::commands::{account, relocate};
use crate::commands::{find_tunnel, resolve};
use crate::config::load_config;
use crate::daemon;
use crate::discovery::ExternalTunnel;
use crate::ephemeral::list_ephemeral;
use crate::error::GtunnelError;
use crate::expose::routes;
use crate::gcp::GcpClient;
use crate::probe::{
    classify_probe, collect_metrics, collect_unmanaged, http_probe, probe_access_port,
    HealthStatus, Trail,
};
use crate::state::{
    check_local_port, local_port_is_free, AccessTarget, PersistentTunnel, TunnelSpec, TunnelState,
    TunnelStatus,
};
use std::time::Duration;

// How long an imported run is given to let go of its ports and its route
const IMPORT_HANDOVER: Duration = Duration::from_secs(10);

/// What a record that names no owner gets after gcloud exits: the run that wrote
/// it cannot be waited on, and its teardown takes a few API calls.
const IMPORT_SETTLE: Duration = Duration::from_secs(5);

// Everything the list shows for one account, read fresh
pub async fn load_entries(account: &str) -> Result<(Vec<TunnelEntry>, HashSet<u16>)> {
    let state = TunnelState::load()?;
    let mut entries = Vec::new();
    for tunnel in state.tunnels_for_account(account) {
        let label = daemon::platform_label(account, &tunnel.name);
        let status = daemon::status(&label).await;
        let mut entry = TunnelEntry::new(tunnel.clone(), status, TunnelKind::Managed);
        // Only a running tunnel is probed, and this one stopped itself so
        // the log would go quiet: without this the reason reads as `stopped`
        let stopped_for = (status != TunnelStatus::Running)
            .then(|| crate::commands::access::stopped_failure(tunnel))
            .flatten();
        if let Some(failure) = stopped_for {
            entry.health = HealthStatus::of_stopped(failure);
        } else if status != TunnelStatus::Running
            && crate::commands::access::stopped_for_budget(tunnel).is_some()
        {
            // The loop is the finding, and the supervisor ended it: the
            // existing crash-loop word and its "check the log" action say so
            entry.health = HealthStatus::CrashLooping;
        }
        entries.push(entry);
    }

    // An error, not an empty list: a run directory that cannot be read would
    // otherwise make every live run vanish from the screen with no word said.
    // The refresh fails into the status line and the rows already shown stay.
    for (record, alive) in list_ephemeral()? {
        if record.account_name != account {
            continue;
        }
        let mut entry = TunnelEntry::new(
            record.as_tunnel(),
            if alive {
                TunnelStatus::Running
            } else {
                TunnelStatus::Error
            },
            TunnelKind::Ephemeral,
        );
        entry.expires_at = record.expires_at();
        entries.push(entry);
    }

    let mut taken: HashSet<String> = entries.iter().map(|e| e.tunnel.name.clone()).collect();
    // Every account's tunnels and every run record, so another account's
    // tunnel is not listed a second time as a stranger
    let strangers = crate::discovery::classify(&crate::discovery::snapshot(), &state).await;
    for external in strangers {
        let name = external_name(&external, &taken);
        taken.insert(name.clone());
        let mut entry = TunnelEntry::new(
            external_as_tunnel(account, &external, name),
            TunnelStatus::Running,
            TunnelKind::External,
        );
        entry.external = Some(external);
        entries.push(entry);
    }

    Ok((entries, used_ports(&state)))
}

/// The ports the add dialog must not suggest: saved tunnels and the live runs
/// of every account, the two things `gtunnel add` refuses a port for.
// A run record that cannot be read is treated as no runs: the list is drawn
// on every refresh and must not fail over a hint, and `add` checks again
fn used_ports(state: &TunnelState) -> HashSet<u16> {
    let mut used = state.used_local_ports();
    used.extend(
        crate::ephemeral::live_run_local_ports()
            .unwrap_or_default()
            .into_keys(),
    );
    used
}

/// What to call a `gcloud` process gtunnel did not start.
///
/// The pid is unique and the target is not, which is why the name used to be
/// `pid-NNNNN` — but the pid is also the one fact the reader cannot act on,
/// because every action on the row is refused. What the row is for is saying
/// which service already holds a port, so the target says it, and the pid
/// comes back only where it has to: two strangers on the same target and port,
/// or a target a name in this account already spells.
fn external_name(external: &ExternalTunnel, taken: &HashSet<String>) -> String {
    let base = format!("{}:{}", external.target, external.remote_port);
    match taken.contains(&base) {
        true => format!("{base}@{}", external.pid),
        false => base,
    }
}

// An unmanaged gcloud process has no record, so the list builds one to show it
fn external_as_tunnel(account: &str, external: &ExternalTunnel, name: String) -> PersistentTunnel {
    PersistentTunnel {
        name,
        account_name: account.to_string(),
        auto_start: false,
        spec: TunnelSpec::Access {
            target: AccessTarget::Instance {
                instance: external.target.clone(),
                zone: external.zone.clone().unwrap_or_default(),
            },
            remote_port: external.remote_port,
            local_port: external.local_port.unwrap_or(0),
        },
    }
}

// Every instance the account can reach, for the picker
pub async fn load_instances(account: &str) -> Result<Vec<super::app::InstanceChoice>> {
    let (_, acct) = resolve(Some(account))?;
    let client = GcpClient::for_account(&acct);
    let instances = crate::gcp::compute::list_instances(&client, &acct.project).await?;
    // A denied firewall list costs the ranking, not the picker
    let firewalls = crate::gcp::compute::list_firewalls(&client, &acct.project)
        .await
        .ok();
    Ok(rank_choices(instances, firewalls.as_deref()))
}

// What the picker shows of each instance: whether it starts hidden, and
// whether a project firewall rule lets IAP reach it. Instances IAP reaches
// come first, so the likely target is not buried among cluster nodes; the
// rest keep name order. `None` is a firewall list that could not be read:
// nothing is marked and nothing is reordered.
fn rank_choices(
    instances: Vec<crate::gcp::compute::Instance>,
    firewalls: Option<&[crate::gcp::compute::Firewall]>,
) -> Vec<super::app::InstanceChoice> {
    let mut out: Vec<super::app::InstanceChoice> = instances
        .into_iter()
        .map(|i| {
            let iap = match (firewalls, i.network.as_deref()) {
                (Some(rules), Some(network)) => {
                    crate::gcp::compute::firewall_admits_iap(rules, network, &i.tags)
                }
                _ => false,
            };
            super::app::InstanceChoice {
                hidden: i.status != "RUNNING" || i.labels.contains_key("goog-gke-node"),
                iap,
                name: i.name,
                zone: i.zone,
            }
        })
        .collect();
    out.sort_by(|a, b| b.iap.cmp(&a.iap).then_with(|| a.name.cmp(&b.name)));
    out
}

// Every project the account can see, for the edit dialog's picker. The account
// is the one being edited, which need not be the one on screen.
pub async fn load_projects(account: &str) -> Result<Vec<super::app::ProjectChoice>> {
    let (_, acct) = resolve(Some(account))?;
    let client = GcpClient::for_account(&acct);
    Ok(crate::gcp::projects::list_projects(&client)
        .await?
        .into_iter()
        .map(|p| super::app::ProjectChoice {
            project_id: p.project_id,
            name: p.name,
        })
        .collect())
}

// The zones of the project the edit dialog chose, for its zone picker, sorted
// so a region's zones sit together
pub async fn load_zones(account: &str, project: &str) -> Result<Vec<String>> {
    let (_, acct) = resolve(Some(account))?;
    let client = GcpClient::for_account(&acct);
    let mut zones = crate::gcp::compute::list_zones(&client, project).await?;
    zones.sort();
    Ok(zones)
}

// Every gcloud configuration on this machine, for the add dialog's picker
pub async fn load_configurations() -> Result<Vec<super::app::ConfigurationChoice>> {
    Ok(crate::gcp::gcloud::list_configurations()
        .await?
        .into_iter()
        .map(|c| super::app::ConfigurationChoice {
            name: c.name,
            project: c.project,
            is_active: c.is_active,
        })
        .collect())
}

pub fn read_logs(tunnel: &PersistentTunnel, lines: usize) -> Vec<String> {
    let Ok(path) = tunnel.log_path() else {
        return Vec::new();
    };
    let text = daemon::read_tail(&path, daemon::TAIL_WINDOW);
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..]
        .iter()
        .map(|l| l.to_string())
        .collect()
}

// Empties one tunnel's log without touching the service behind it: the process
// keeps its handle on the file, so the next line it writes lands in the file the
// panel is reading.
fn clear_log(account: &str, name: &str) -> Result<String> {
    let (_, acct) = resolve(Some(account))?;
    let state = TunnelState::load()?;
    let tunnel = find_tunnel(&state, name, &acct.name)?;
    let path = tunnel.log_path()?;
    daemon::reset_log(&path)?;
    // Otherwise the pane the user just cleared reads like a tunnel with nothing
    // to say, which is the state this whole pass exists to tell apart
    let _ = daemon::log_event(&path, "log cleared");
    Ok(format!("{name} log cleared"))
}

pub async fn probe_health(tunnel: &PersistentTunnel) -> HealthStatus {
    probe_health_at(tunnel, &Trail::of(tunnel)).await
}

async fn probe_health_at(tunnel: &PersistentTunnel, trail: &Trail) -> HealthStatus {
    match &tunnel.spec {
        TunnelSpec::Access { local_port, .. } => {
            // A tunnel started with --listen-on-stdin reveals no local port, so
            // there is nothing to dial: the port is unknown, not shut
            if *local_port == 0 {
                return HealthStatus::Unknown;
            }
            let addr = format!("127.0.0.1:{local_port}");
            let answer =
                probe_access_port(tunnel.is_socks(), &addr, trail.timeout, &trail.log).await;
            classify_probe(answer, &trail.log, trail.marker.as_deref())
        }
        TunnelSpec::Expose { hostname, .. } => http_probe(&format!("https://{hostname}")).await,
    }
}

// One row to measure this round. An unmanaged tunnel has no service to ask, so
// it brings the pid `ps` gave it; a managed one is read from its service.
#[derive(Debug, Clone)]
pub struct MetricTarget {
    pub tunnel: PersistentTunnel,
    pub pid: Option<u32>,
    /// Whether this round probes the port, or only reads what is free to read
    pub probe: bool,
}

/// How often an idle direct tunnel that is not the selected row is probed:
/// the watchdog's interval, so the TUI adds no more than it does.
pub const IDLE_PROBE_EVERY: Duration = Duration::from_secs(30);

/// Whether a running tunnel's probe is worth what it costs this round.
///
/// A direct tunnel's probe is a new IAP connection to the instance, and a
/// session its target sees: at every round that is about 720 an hour per
/// tunnel, and on a bastion's port 22 a pre-auth sshd line each. So a direct
/// tunnel with clients connected is not probed, its clients are proving it;
/// and one that is idle is probed every round only while it is the selected
/// row, and otherwise once per [`IDLE_PROBE_EVERY`]. The first verdict is
/// always owed. A SOCKS tunnel's probe opens no IAP connection but is a session
/// on the instance's sshd, so it is probed every round as the selected row and
/// once per idle interval otherwise, connected clients or not; a jump tunnel's
/// opens neither, so it keeps every round.
pub fn probe_due(entry: &TunnelEntry, selected: bool, now: std::time::Instant) -> bool {
    let target = match &entry.tunnel.spec {
        TunnelSpec::Access { target, .. } => target,
        TunnelSpec::Expose { .. } => return true,
    };
    let Some(checked) = entry.health_at else {
        return true;
    };
    use crate::state::AccessTarget;
    let due_idle = selected || now.saturating_duration_since(checked) >= IDLE_PROBE_EVERY;
    match target {
        // Each probe is a new IAP connection: none while clients are proving it
        AccessTarget::Instance { .. } | AccessTarget::DestGroup { .. } => {
            let busy = entry
                .metrics
                .as_ref()
                .is_some_and(|m| m.active_connections > 0);
            !busy && due_idle
        }
        // A CONNECT over the tunnel's own session, no IAP connection, but a
        // pre-auth line on the instance's sshd. Busy does not stop it: a client
        // like Compass stays connected for hours, and its chart froze (#482)
        AccessTarget::Socks { .. } => due_idle,
        AccessTarget::Jump { .. } => true,
    }
}

// Latency, peak and the chart belong to the port, not to whoever opened it: a
// running tunnel is measured whether or not gtunnel manages it, and a row whose
// port is unknown has nothing to measure.
pub fn metric_targets(
    entries: &[TunnelEntry],
    selected: Option<&str>,
    now: std::time::Instant,
) -> Vec<MetricTarget> {
    entries
        .iter()
        .filter(|e| e.status == TunnelStatus::Running)
        .filter(|e| !matches!(e.tunnel.spec, TunnelSpec::Access { local_port: 0, .. }))
        .map(|e| MetricTarget {
            tunnel: e.tunnel.clone(),
            pid: e.external.as_ref().map(|x| x.pid),
            probe: probe_due(e, selected == Some(e.name()), now),
        })
        .collect()
}

// `peaks` is what the sampler saw on each local port since the last round, so
// a round that happens to fall between two short requests still reports them
pub async fn collect(
    target: &MetricTarget,
    include_lb: bool,
    peaks: Option<&std::collections::HashMap<u16, u64>>,
) -> Option<crate::probe::TunnelMetrics> {
    let config = load_config().ok()?;
    Some(match target.pid {
        Some(pid) => collect_unmanaged(&config, &target.tunnel, pid, peaks, target.probe).await,
        None => collect_metrics(&config, &target.tunnel, include_lb, peaks, target.probe).await,
    })
}

// An op that writes config.toml, so the accounts the TUI holds are stale
// whether it succeeded or not: a half-made account is still an account
fn touches_accounts(op: &Op) -> bool {
    matches!(
        op,
        Op::AccountAdd(_) | Op::AccountEdit(_) | Op::AccountRemove(_) | Op::AccountSelect(_)
    )
}

// Runs on a tokio task; the UI thread never waits on gcloud or the API
pub async fn execute(account: &str, op: Op) -> OpResult {
    match run(account, &op).await {
        Ok(message) => OpResult {
            message,
            ok: true,
            zone_needed: None,
            reload: true,
            from_create: matches!(op, Op::Create(_)),
            from_account: touches_accounts(&op),
            name: pending_row(&op),
            account: account.to_string(),
        },
        Err(e) => OpResult {
            message: format!("{e:#}"),
            ok: false,
            // An answer the dialog can ask for, so it reopens at a zone step
            zone_needed: e
                .downcast_ref::<crate::commands::ZoneUnresolved>()
                .map(|z| z.prefill.clone()),
            // A failed create may already have saved its record: `add` saves
            // before it installs and starts, so the list must be re-read or
            // the name check cannot see the half-made tunnel. A move that
            // fails after the uninstall is the same, and it left the old row
            // reading Running.
            reload: rewrites_records(&op),
            from_create: matches!(op, Op::Create(_)),
            from_account: touches_accounts(&op),
            name: pending_row(&op),
            account: account.to_string(),
        },
    }
}

// The ops that write tunnels.toml, so that a failure may have left the record
// changed and the list has to be read again
pub(super) fn rewrites_records(op: &Op) -> bool {
    matches!(
        op,
        Op::Delete(_)
            | Op::Import(_)
            | Op::Create(_)
            | Op::ToggleAutoStart(_)
            | Op::Edit(_)
            | Op::Rename(_)
            | Op::Move(_)
    )
}

// The ops the key handler marks pending: the row they acted on has to leave
// that state when the op returns, whether it worked or not
pub(super) fn pending_row(op: &Op) -> Option<String> {
    match op {
        Op::Start(n)
        | Op::Stop(n)
        | Op::StopRun(n)
        | Op::Restart(n)
        | Op::Delete(n)
        | Op::ToggleAutoStart(n) => Some(n.clone()),
        // Rename, move and edit mark the row they leave or change, which is
        // the old name: the new one is not on screen until the reload
        Op::Edit(e) => Some(e.name.clone()),
        Op::Rename(r) => Some(r.name.clone()),
        Op::Move(m) => Some(m.name.clone()),
        _ => None,
    }
}

async fn run(account: &str, op: &Op) -> Result<String> {
    match op {
        Op::Start(name) => start_tunnel(Some(account), name)
            .await
            .map(|s| running_line(&s)),
        Op::Stop(name) => {
            stop_tunnel(Some(account), name).await?;
            Ok(format!("{name} stopped"))
        }
        Op::StopRun(name) => {
            stop_by_name(Some(account), name).await?;
            Ok(format!("{name} stopped"))
        }
        Op::Restart(name) => restart_tunnel(Some(account), name)
            .await
            .map(|s| running_line(&s)),
        Op::Delete(name) => {
            delete_tunnel(Some(account), name).await?;
            Ok(format!("deleted {name}"))
        }
        Op::ToggleAutoStart(name) => toggle_auto_start(account, name).await,
        Op::Import(name) => import(account, name).await,
        Op::ClearLog(name) => clear_log(account, name),
        Op::Create(new) => create(new).await,
        Op::Edit(edit) => edit_tunnel(edit).await,
        Op::Rename(rename) => rename_tunnel(rename).await,
        Op::Move(moving) => move_tunnel(moving).await,
        Op::AccountAdd(new) => add_account(new).await,
        Op::AccountEdit(edit) => edit_account(edit),
        Op::AccountRemove(name) => remove_account(name),
        Op::AccountSelect(name) => select_account(name),
    }
}

// Both of these are the cores of the CLI's own commands, for the reason
// `create` calls `add_tunnel`: which names are free, what moves with a label and
// which tunnels may not leave their account at all are answered in one place,
// and the dialog is a second way to ask rather than a second set of rules. The
// cores, not the `cmd_` wrappers: a println under the alternate screen lands on
// the drawn page, so what the CLI would print goes into the status instead.
async fn rename_tunnel(rename: &RenameTunnel) -> Result<String> {
    let done =
        relocate::rename_tunnel(Some(&rename.account), &rename.name, &rename.new_name).await?;
    Ok(status_line(&done.message_with_warnings()))
}

// `interactive` is false: the terminal is in raw mode and nothing can answer a
// login prompt, so an expired destination login fails with the command to run
async fn move_tunnel(moving: &MoveTunnel) -> Result<String> {
    let done = relocate::move_tunnel(
        &moving.name,
        Some(&moving.from),
        &moving.to,
        moving.rename_to.as_deref(),
        false,
    )
    .await?;
    Ok(status_line(&done.message_with_warnings()))
}

// The status is one line, and the core's message is one per fact
fn status_line(message: &str) -> String {
    message.lines().collect::<Vec<_>>().join(". ")
}

// The four below are the cores of the CLI's own commands, for the reason
// `create` calls `cmd_add`: what an account may be called, which zone is real
// and whether an account may go at all are answered in one place, and the page
// is a second way to ask rather than a second set of rules. The cores, not the
// `cmd_` wrappers: a println under the alternate screen lands on top of the
// drawn page, so what the CLI would print goes into the status instead.
async fn add_account(new: &NewAccount) -> Result<String> {
    account::account_add(
        &new.configuration,
        &new.name,
        account::AddOptions::default(),
    )
    .await?;
    Ok(format!("added account {}", new.name))
}

fn edit_account(edit: &AccountEdit) -> Result<String> {
    let edited = account::account_edit(
        &edit.name,
        edit.project.as_deref(),
        edit.zone.as_deref(),
        None,
    )?;
    Ok(match account::stale_line(&edited.stale) {
        Some(line) => format!("{} updated. {line}", edit.name),
        None => format!("{} updated", edit.name),
    })
}

// The page has already asked the question `--yes` would answer. It does not
// answer the refusal underneath: an account that still holds tunnels is
// refused here all the same.
fn remove_account(name: &str) -> Result<String> {
    account::account_remove(name)?;
    Ok(format!("removed account {name}"))
}

fn select_account(name: &str) -> Result<String> {
    account::account_select(name)?;
    Ok(format!("selected account {name}"))
}

// What the draft means to `add`: a tunnel to a host the instance reaches names
// that host as the target and the instance as the way to it, while a tunnel to
// the instance's own port names the instance
pub fn add_arguments(new: &NewTunnel) -> (String, Option<String>) {
    // A SOCKS tunnel names the instance alone; the client names the rest
    if new.mode == TunnelMode::Socks || new.host.trim().is_empty() {
        (format!("{}:{}", new.instance, new.remote_port), None)
    } else {
        (
            format!("{}:{}", new.host.trim(), new.remote_port),
            Some(new.instance.clone()),
        )
    }
}

// The CLI commands are the only place that knows how to validate a target and
// build a relay route, so the TUI calls them rather than keeping a second copy
async fn create(new: &NewTunnel) -> Result<String> {
    match new.mode {
        TunnelMode::Access | TunnelMode::Socks => {
            let (target, via) = add_arguments(new);
            let added = crate::commands::access::add_tunnel_with(
                Some(&new.account),
                crate::commands::access::AddRequest {
                    name: &new.name,
                    target: &target,
                    via: via.as_deref(),
                    // Empty means the instance was typed, not picked: looked up
                    zone: (!new.zone.is_empty()).then_some(new.zone.as_str()),
                    local_port: Some(new.local_port),
                    dest_group: None,
                    region: None,
                    network: None,
                    socks: new.mode == TunnelMode::Socks,
                    start: true,
                },
                true,
            )
            .await?;
            if !added.warnings.is_empty() {
                return Ok(format!(
                    "created {}. {}",
                    new.name,
                    added.warnings.join(". ")
                ));
            }
        }
        TunnelMode::Public => {
            // The cores, not `cmd_expose`: it prints, and so does `cmd_start`
            let req = crate::commands::expose::ExposeRequest {
                name: &new.name,
                target: &new.local_target,
                domain: Some(&new.domain),
                private: false,
            };
            let exposed = crate::commands::expose::expose_tunnel(Some(&new.account), &req).await?;
            // The route and record exist by now, so say so if the start fails
            start_tunnel(Some(&new.account), &new.name)
                .await
                .with_context(|| {
                    format!(
                        "{} was created at {} but not started",
                        new.name, exposed.url
                    )
                })?;
            if exposed.certificate_state != "ACTIVE" {
                return Ok(format!(
                    "created {}. certificate {}: HTTPS works once it is ACTIVE",
                    new.name, exposed.certificate_state
                ));
            }
        }
    }
    Ok(format!("created {}", new.name))
}

/// The whole edit as one step on the loaded state, so the checks and the write
/// share the lock `TunnelState::update` holds. `runs` and `is_free` are the
/// caller's because both read the machine: a live run's port is recorded
/// outside tunnels.toml, and a bind probe is the only way to see a stranger.
/// Every check runs before the first write, so a refused edit leaves the state
/// as it was.
fn apply_edit(
    state: &mut TunnelState,
    edit: &EditTunnel,
    account: &str,
    runs: &std::collections::HashMap<u16, String>,
    is_free: impl Fn(u16) -> bool,
) -> Result<PersistentTunnel> {
    let mut used = state.used_local_ports();
    let tunnel = state
        .find_for_account_mut(&edit.name, account)
        .with_context(|| format!("No tunnel named '{}'", edit.name))?;

    match &mut tunnel.spec {
        TunnelSpec::Access {
            remote_port,
            local_port,
            ..
        } => {
            let usage = |text: &str| anyhow::Error::from(GtunnelError::usage(text.to_string()));
            let (remote, local) = edit
                .value
                .split_once(':')
                .ok_or_else(|| usage("Write the new ports as <remote>:<local>"))?;
            let remote: u16 = remote
                .trim()
                .parse()
                .map_err(|_| usage("Remote port is not a port"))?;
            let local: u16 = local
                .trim()
                .parse()
                .map_err(|_| usage("Local port is not a port"))?;
            // `parse_access_target` refuses 0 for the remote port the same way
            if remote == 0 {
                return Err(usage("Remote port must be between 1 and 65535"));
            }
            // Keeping the port is not a claim on it: the tunnel may be running
            // on it right now, and its own row is in `used`
            if local != *local_port {
                used.remove(local_port);
                if let Some(run) = runs.get(&local).filter(|_| !used.contains(&local)) {
                    return Err(usage(&format!(
                        "Local port {local} is already used by the run '{run}'"
                    )));
                }
                used.extend(runs.keys().copied());
                check_local_port(local, &used, is_free)?;
            }
            *remote_port = remote;
            *local_port = local;
        }
        TunnelSpec::Expose {
            local_target,
            private,
            ..
        } => match edit.value.trim() {
            "" => {
                return Err(GtunnelError::usage("The local target cannot be empty").into());
            }
            "private" => *private = true,
            "public" => *private = false,
            other => *local_target = other.to_string(),
        },
    }

    Ok(tunnel.clone())
}

async fn edit_tunnel(edit: &EditTunnel) -> Result<String> {
    let (config, acct) = resolve(Some(&edit.account))?;
    let updated = TunnelState::update(|state| {
        let runs = crate::ephemeral::live_run_local_ports()?;
        apply_edit(state, edit, &acct.name, &runs, local_port_is_free)
    })?;

    // A public tunnel's access rule lives on the backend, not in tunnels.toml
    if updated.is_expose() {
        let client = GcpClient::for_account(&acct);
        routes::ensure_route(&client, &acct, &updated).await?;
    }

    let spec = daemon::service_spec(&config, &updated)?;
    let was_running = daemon::status(&spec.label).await == TunnelStatus::Running;
    daemon::install(&spec).await?;
    if was_running {
        daemon::start(&spec.label).await?;
    }
    Ok(format!("{} updated", edit.name))
}

// What the status line says once the core has seen the tunnel running; a tunnel
// that failed comes back as the core's error, whose text `execute` shows
fn running_line(started: &Started) -> String {
    format!("{} running on {}", started.name, started.url)
}

async fn toggle_auto_start(account: &str, name: &str) -> Result<String> {
    let (config, acct) = resolve(Some(account))?;
    let (now_on, spec) = TunnelState::update(|state| {
        let tunnel = state
            .find_for_account_mut(name, &acct.name)
            .with_context(|| format!("No tunnel named '{name}' in account '{}'", acct.name))?;
        tunnel.auto_start = !tunnel.auto_start;
        let spec = daemon::service_spec(&config, &tunnel.clone())?;
        Ok((tunnel.auto_start, spec))
    })?;
    daemon::set_auto_start(&spec).await?;
    Ok(format!(
        "{name} auto-start {}",
        if now_on { "on" } else { "off" }
    ))
}

// An ephemeral run keeps its port until it exits; importing records it so the
// next start is gtunnel's
async fn import(account: &str, name: &str) -> Result<String> {
    let (config, acct) = resolve(Some(account))?;
    let (record, _) = list_ephemeral()?
        .into_iter()
        .find(|(r, _)| r.name == name && r.account_name == acct.name)
        .with_context(|| format!("No run named '{name}'"))?;

    let tunnel = PersistentTunnel {
        name: record.name.clone(),
        account_name: acct.name.clone(),
        auto_start: false,
        spec: record.spec.clone(),
    };
    TunnelState::update(|state| state.add(tunnel.clone()))?;
    daemon::install(&daemon::service_spec(&config, &tunnel)?).await?;
    // The run holds the local port and, for a public tunnel, the relay port;
    // the managed service cannot take over until it lets go
    // A run that already exited is not signalled, and the wait below treats it
    // the same as a clean exit
    record.terminate();
    // Only a route has a teardown to outwait; a local port is free once gcloud is
    let settle = if tunnel.is_expose() {
        IMPORT_SETTLE
    } else {
        Duration::ZERO
    };
    let exited = record.wait_for_handover(IMPORT_HANDOVER, settle).await;
    record.remove()?;

    // The run tears its own route down as it dies, taking the backend, host
    // rule and DNS record the imported tunnel now owns, so the route is
    // rebuilt once the run's own process is gone and not a moment before
    if tunnel.is_expose() {
        if !exited {
            bail!(
                "Run {} did not exit within {}s, so '{name}' was recorded but its route was left \
                 to the run. Stop that process, then run `gtunnel restart {name}`",
                record.pid,
                IMPORT_HANDOVER.as_secs()
            );
        }
        let client = GcpClient::for_account(&acct);
        routes::ensure_route(&client, &acct, &tunnel).await?;
    }
    Ok(format!("{name} is now managed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // The refresh fails into the status line; an empty list would make every
    // live run vanish without a word
    #[test]
    fn an_unreadable_run_directory_fails_the_refresh() {
        let dir = crate::config::testing::TempConfigDir::new();
        std::fs::write(dir.path().join("run"), "not a directory").unwrap();
        let loaded = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(load_entries("dev"));
        let error = loaded.expect_err("the run directory cannot be read");
        assert!(format!("{error:#}").contains("run"), "{error:#}");
    }

    // A `cmd_` account command prints its confirmation, and under the
    // alternate screen that line lands on the drawn page and stays there
    #[test]
    fn the_accounts_page_calls_the_cores_that_print_nothing() {
        let source = include_str!("ops.rs");
        let needle = concat!("account::", "cmd_");
        let calls: Vec<&str> = source.lines().filter(|l| l.contains(needle)).collect();
        assert!(calls.is_empty(), "printing commands called: {calls:?}");
    }

    fn access(name: &str, local_port: u16) -> PersistentTunnel {
        PersistentTunnel {
            name: name.to_string(),
            account_name: "dev".to_string(),
            auto_start: false,
            spec: TunnelSpec::Access {
                target: AccessTarget::Instance {
                    instance: "bastion".to_string(),
                    zone: "europe-west1-b".to_string(),
                },
                remote_port: 22,
                local_port,
            },
        }
    }

    fn state_with(tunnels: Vec<PersistentTunnel>) -> TunnelState {
        TunnelState {
            tunnels,
            ..Default::default()
        }
    }

    fn edit(name: &str, value: &str) -> EditTunnel {
        EditTunnel {
            account: "dev".to_string(),
            name: name.to_string(),
            value: value.to_string(),
        }
    }

    fn no_runs() -> std::collections::HashMap<u16, String> {
        std::collections::HashMap::new()
    }

    // An edit that is refused writes nothing: the caller saves only on Ok, and
    // the state it held must still equal what was loaded
    #[test]
    fn a_port_edit_refuses_what_add_refuses_and_changes_nothing() {
        let mut state = state_with(vec![access("db", 15000), access("api", 15001)]);
        let before = state.clone();
        let mut runs = no_runs();
        runs.insert(15002, "scratch".to_string());

        let cases = [
            ("5432:0", "Local port must be between 1 and 65535"),
            ("0:15009", "Remote port must be between 1 and 65535"),
            ("5432:15001", "already used by another gtunnel tunnel"),
            ("5432:15002", "already used by the run 'scratch'"),
            ("5432:15003", "already in use on this machine"),
            ("5432", "<remote>:<local>"),
            ("x:15009", "Remote port is not a port"),
        ];
        for (value, expect) in cases {
            let err = apply_edit(&mut state, &edit("db", value), "dev", &runs, |p| p != 15003)
                .unwrap_err();
            assert!(err.to_string().contains(expect), "{value}: {err}");
            assert_eq!(state, before, "{value} must not write");
        }
    }

    #[test]
    fn a_port_edit_may_keep_the_tunnels_own_port_even_while_it_is_bound() {
        let mut state = state_with(vec![access("db", 15000)]);
        let saved = apply_edit(
            &mut state,
            &edit("db", "5432:15000"),
            "dev",
            &no_runs(),
            |_| false,
        )
        .expect("its own port is not a claim");
        assert!(matches!(
            saved.spec,
            TunnelSpec::Access {
                remote_port: 5432,
                local_port: 15000,
                ..
            }
        ));
    }

    #[test]
    fn a_port_edit_saves_a_free_new_port() {
        let mut state = state_with(vec![access("db", 15000)]);
        let saved = apply_edit(
            &mut state,
            &edit("db", " 5432 : 15009 "),
            "dev",
            &no_runs(),
            |_| true,
        )
        .unwrap();
        assert!(matches!(
            saved.spec,
            TunnelSpec::Access {
                remote_port: 5432,
                local_port: 15009,
                ..
            }
        ));
    }

    #[test]
    fn an_expose_edit_of_only_spaces_is_refused() {
        let mut state = state_with(vec![PersistentTunnel {
            name: "site".to_string(),
            account_name: "dev".to_string(),
            auto_start: false,
            spec: TunnelSpec::Expose {
                local_target: "localhost:3000".to_string(),
                domain: "site.example.com".to_string(),
                hostname: "site.example.com".to_string(),
                relay_port: 8080,
                private: false,
            },
        }]);
        let before = state.clone();
        let err = apply_edit(&mut state, &edit("site", "   "), "dev", &no_runs(), |_| {
            true
        })
        .unwrap_err();
        assert_eq!(crate::error::kind_of(&err), crate::error::ErrorKind::Usage);
        assert_eq!(state, before);
    }

    // An unmanaged tunnel started with --listen-on-stdin has no local port in
    // its `ps` line, so there is nothing to dial. That is a port gtunnel does
    // not know, not a tunnel that is down, and the row said down.
    #[tokio::test]
    async fn a_tunnel_with_no_local_port_is_unknown_rather_than_unhealthy() {
        assert_eq!(
            probe_health(&access("pid-72420", 0)).await,
            HealthStatus::Unknown
        );
    }

    // The chart and the latency are a property of the port, not of who started
    // it: an unmanaged tunnel whose port is known is measured like any other,
    // and one whose port is unknown has nothing to measure
    #[test]
    fn metrics_are_collected_for_an_unmanaged_tunnel_that_has_a_port() {
        let mut known = TunnelEntry::new(
            access("pid-1", 5455),
            TunnelStatus::Running,
            TunnelKind::External,
        );
        // above every kernel's pid ceiling, so kill answers ESRCH for whoever
        // runs the test; pid 1 is init, a real process
        const NO_SUCH_PID: u32 = i32::MAX as u32;
        known.external = Some(ExternalTunnel {
            pid: NO_SUCH_PID,
            target: "bastion".to_string(),
            remote_port: 22,
            local_port: Some(5455),
            zone: None,
        });
        let unknown = TunnelEntry::new(
            access("pid-2", 0),
            TunnelStatus::Running,
            TunnelKind::External,
        );
        let stopped = TunnelEntry::new(
            access("db", 6000),
            TunnelStatus::Stopped,
            TunnelKind::Managed,
        );
        let running = TunnelEntry::new(
            access("api", 6001),
            TunnelStatus::Running,
            TunnelKind::Managed,
        );

        let targets = metric_targets(
            &[known, unknown, stopped, running],
            None,
            std::time::Instant::now(),
        );
        let names: Vec<&str> = targets.iter().map(|t| t.tunnel.name.as_str()).collect();
        assert_eq!(names, vec!["pid-1", "api"], "{names:?}");
        assert_eq!(
            targets[0].pid,
            Some(NO_SUCH_PID),
            "an unmanaged row carries its pid"
        );
        assert_eq!(
            targets[1].pid, None,
            "a managed row is read from its service"
        );
    }

    fn stranger(pid: u32, target: &str, remote_port: u16) -> ExternalTunnel {
        ExternalTunnel {
            pid,
            target: target.to_string(),
            remote_port,
            local_port: Some(15379),
            zone: None,
        }
    }

    // The pid was the only unique thing about a stranger, but it is also the
    // only thing the reader cannot use: the row refuses every action, so the
    // name's whole job is to say which service already holds the port.
    #[test]
    fn an_unmanaged_tunnel_is_named_for_its_target_rather_than_its_pid() {
        let taken = HashSet::new();
        assert_eq!(
            external_name(&stranger(48210, "cache-1", 6379), &taken),
            "cache-1:6379"
        );
    }

    #[test]
    fn two_unmanaged_tunnels_to_one_target_are_told_apart_by_pid() {
        let mut taken = HashSet::new();
        let first = external_name(&stranger(48210, "cache-1", 6379), &taken);
        taken.insert(first.clone());
        let second = external_name(&stranger(48211, "cache-1", 6379), &taken);
        assert_eq!(first, "cache-1:6379");
        assert_eq!(second, "cache-1:6379@48211");
    }

    // A stranger reaching a target a managed tunnel already names would
    // otherwise shadow it in a list keyed by name
    #[test]
    fn an_unmanaged_name_gives_way_to_a_name_the_account_already_uses() {
        let taken = HashSet::from(["cache-1:6379".to_string()]);
        assert_eq!(
            external_name(&stranger(48210, "cache-1", 6379), &taken),
            "cache-1:6379@48210"
        );
    }

    #[test]
    fn the_ports_the_add_dialog_avoids_include_a_live_runs() {
        let _dir = crate::config::testing::TempConfigDir::new();
        crate::ephemeral::EphemeralRecord {
            name: "scratch".to_string(),
            account_name: "prod".to_string(),
            pid: std::process::id(),
            spec: TunnelSpec::Access {
                target: AccessTarget::Instance {
                    instance: "bastion".to_string(),
                    zone: "europe-west1-b".to_string(),
                },
                remote_port: 5432,
                local_port: 17777,
            },
            started_at: 1_700_000_000,
            ttl_secs: None,
            pid_start: None,
            owner_pid: None,
            owner_start: None,
        }
        .save()
        .unwrap();
        assert!(used_ports(&TunnelState::default()).contains(&17777));
    }

    // The TUI takes a row's health from the metrics probe when one ran, so the
    // two must not be able to disagree about the same outcome
    #[tokio::test]
    async fn the_metrics_probe_and_the_health_probe_give_the_same_verdict() {
        use tokio::io::AsyncWriteExt;
        let config = crate::config::Config::default();
        // Answers with a banner
        let (answering, answering_addr) = crate::probe::testing::bound().await;
        let answering_port = answering_addr.port();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = answering.accept().await {
                let _ = sock.write_all(b"SSH-2.0-OpenSSH_10.0p2\r\n").await;
            }
        });
        // Accepts and never says anything: a stalled tunnel
        let stalled_port = crate::probe::testing::stalled_peer().await.port();
        // Bound and dropped: the connection is refused
        let refused_port = crate::probe::testing::refused_addr().port();
        // Closes without a byte after writing a refusal to the tunnel's log:
        // the case only the log can tell from a server that speaks last
        let log = std::env::temp_dir().join(format!("gtunnel-verdict-{}.log", std::process::id()));
        std::fs::write(&log, "").expect("write log");
        let (refusing, refusing_addr) = crate::probe::testing::bound().await;
        let refusing_port = refusing_addr.port();
        let writer = log.clone();
        tokio::spawn(async move {
            use std::io::Write;
            while let Ok((sock, _)) = refusing.accept().await {
                let mut f = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&writer)
                    .expect("open log");
                writeln!(f, "Error while connecting [4033: 'not authorized'].").expect("append");
                drop(sock);
            }
        });

        // Every probe reads a temp log and a temp marker, never the user's
        // config directory
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        let quiet = dir.join(format!("gtunnel-quiet-{pid}.log"));
        std::fs::write(&quiet, "").expect("write log");
        // What a supervisor leaves after stopping the job for expired credentials
        let marker = dir.join(format!("gtunnel-auth-marker-{pid}"));
        std::fs::write(&marker, "").expect("write marker");
        // A stalled port waits out the whole timeout, once per probe and case,
        // so the cases share a short one
        let trail = |log: &std::path::Path, marker: Option<&std::path::Path>| Trail {
            log: log.to_path_buf(),
            marker: marker.map(std::path::Path::to_path_buf),
            timeout: Duration::from_millis(200),
        };
        // The cases run at once: each waits out its own probes, and only the
        // refusal case writes to a log, which no other case reads
        let config = std::sync::Arc::new(config);
        let mut runs = tokio::task::JoinSet::new();
        for (what, port, probe, expected) in [
            (
                "answered",
                answering_port,
                trail(&quiet, None),
                HealthStatus::Healthy,
            ),
            (
                "refused",
                refused_port,
                trail(&quiet, None),
                HealthStatus::Unhealthy,
            ),
            (
                "timed out",
                stalled_port,
                trail(&quiet, None),
                HealthStatus::Unhealthy,
            ),
            (
                "closed after a refusal",
                refusing_port,
                trail(&log, None),
                HealthStatus::Unhealthy,
            ),
            (
                "refused with a marker",
                refused_port,
                trail(&quiet, Some(&marker)),
                HealthStatus::AuthExpired,
            ),
            (
                "timed out with a marker",
                stalled_port,
                trail(&quiet, Some(&marker)),
                HealthStatus::AuthExpired,
            ),
            (
                "answered despite a marker",
                answering_port,
                trail(&quiet, Some(&marker)),
                HealthStatus::Healthy,
            ),
        ] {
            let config = std::sync::Arc::clone(&config);
            runs.spawn(async move {
                let tunnel = access("verdict", port);
                let from_health = probe_health_at(&tunnel, &probe).await;
                let from_metrics = crate::probe::collect_unmanaged_at(
                    &config,
                    &tunnel,
                    std::process::id(),
                    None,
                    &probe,
                    true,
                )
                .await
                .health;
                (what, expected, from_health, from_metrics)
            });
        }
        while let Some(run) = runs.join_next().await {
            let (what, expected, from_health, from_metrics) = run.expect("case");
            assert_eq!(from_health, expected, "{what}: the health probe");
            assert_eq!(from_metrics, Some(from_health), "{what}: the metrics probe");
        }
    }

    fn instance(
        name: &str,
        status: &str,
        network: &str,
        gke: bool,
    ) -> crate::gcp::compute::Instance {
        crate::gcp::compute::Instance {
            name: name.to_string(),
            zone: "europe-west1-b".to_string(),
            status: status.to_string(),
            network: Some(network.to_string()),
            tags: Vec::new(),
            internal_ip: None,
            labels: gke
                .then(|| ("goog-gke-node".to_string(), String::new()))
                .into_iter()
                .collect(),
            metadata: Vec::new(),
            metadata_fingerprint: None,
            machine_type: None,
            creation_timestamp: None,
        }
    }

    fn iap_rule(network: &str) -> crate::gcp::compute::Firewall {
        crate::gcp::compute::Firewall {
            name: "allow-iap".to_string(),
            network: format!("https://x/projects/p/global/networks/{network}"),
            direction: "INGRESS".to_string(),
            source_ranges: vec!["35.235.240.0/20".to_string()],
            allowed: vec![crate::gcp::compute::FirewallAllow {
                ip_protocol: "tcp".to_string(),
                ports: vec!["22".to_string()],
            }],
            target_tags: Vec::new(),
            disabled: false,
        }
    }

    #[test]
    fn the_picker_ranks_iap_reachable_instances_first_then_by_name() {
        let instances = vec![
            instance("alpha", "RUNNING", "other", false),
            instance("zulu", "RUNNING", "default", false),
            instance("mike", "RUNNING", "default", false),
        ];
        let got = rank_choices(instances, Some(&[iap_rule("default")]));
        let order: Vec<_> = got.iter().map(|c| (c.name.as_str(), c.iap)).collect();
        assert_eq!(order, [("mike", true), ("zulu", true), ("alpha", false)]);
    }

    #[test]
    fn stopped_instances_and_gke_nodes_are_flagged_hidden() {
        let instances = vec![
            instance("running", "RUNNING", "default", false),
            instance("stopped", "TERMINATED", "default", false),
            instance("node", "RUNNING", "default", true),
        ];
        let got = rank_choices(instances, None);
        let hidden: Vec<_> = got.iter().map(|c| (c.name.as_str(), c.hidden)).collect();
        assert_eq!(
            hidden,
            [("node", true), ("running", false), ("stopped", true)]
        );
    }

    #[test]
    fn a_failed_firewall_list_ranks_nothing_and_marks_nothing() {
        let instances = vec![
            instance("b", "RUNNING", "default", false),
            instance("a", "RUNNING", "default", false),
        ];
        for rules in [None, Some(&[][..])] {
            let got = rank_choices(instances.clone(), rules);
            assert!(got.iter().all(|c| !c.iap));
            assert_eq!(got[0].name, "a");
        }
    }

    const SCRATCH_CONFIG: &str = r#"selected_account = "demo"

[[accounts]]
name = "demo"
gcloud_configuration = "work"
project = "example-dev-1a2b"
default_zone = "europe-west1-b"
"#;

    const SCRATCH_TUNNELS: &str = r#"[[tunnels]]
name = "db"
account_name = "demo"
auto_start = false

[tunnels.spec]
mode = "access"
remote_port = 5432
local_port = 15432

[tunnels.spec.target]
kind = "instance"
instance = "bastion"
zone = "europe-west1-b"
"#;

    /// A config dir holding `config` and, when given, `tunnels`
    fn scratch(config: &str, tunnels: Option<&str>) -> crate::config::testing::TempConfigDir {
        let dir = crate::config::testing::TempConfigDir::new();
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        if let Some(tunnels) = tunnels {
            std::fs::write(dir.path().join("tunnels.toml"), tunnels).unwrap();
        }
        dir
    }

    fn exec(op: Op) -> OpResult {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(execute("demo", op))
    }

    // ClearLog marks no row pending (`pending_row`), so its result names none
    #[test]
    fn clearing_a_log_succeeds_and_says_so() {
        let _dir = scratch(SCRATCH_CONFIG, Some(SCRATCH_TUNNELS));
        let r = exec(Op::ClearLog("db".into()));
        assert!(r.ok, "{}", r.message);
        assert_eq!(r.message, "db log cleared");
        assert!(r.reload && !r.from_create && !r.from_account);
        assert_eq!(r.name, None);
    }

    #[test]
    fn toggling_an_unknown_tunnel_fails_and_rereads_the_records() {
        let _dir = scratch(SCRATCH_CONFIG, Some(SCRATCH_TUNNELS));
        let r = exec(Op::ToggleAutoStart("nope".into()));
        assert!(!r.ok);
        assert!(
            r.message.contains("No tunnel named 'nope'"),
            "{}",
            r.message
        );
        assert!(r.reload && !r.from_create && !r.from_account);
        assert_eq!(r.name.as_deref(), Some("nope"));
    }

    #[test]
    fn importing_a_run_that_does_not_exist_fails_and_rereads_the_records() {
        let _dir = scratch(SCRATCH_CONFIG, Some(SCRATCH_TUNNELS));
        let r = exec(Op::Import("nope".into()));
        assert!(!r.ok);
        assert!(r.message.contains("No run named 'nope'"), "{}", r.message);
        assert!(r.reload && !r.from_create && !r.from_account);
        assert_eq!(r.name, None);
    }

    #[test]
    fn an_edit_with_a_bad_port_pair_fails_and_leaves_the_record() {
        let dir = scratch(SCRATCH_CONFIG, Some(SCRATCH_TUNNELS));
        let r = exec(Op::Edit(EditTunnel {
            account: "demo".into(),
            name: "db".into(),
            value: "5432".into(),
        }));
        assert!(!r.ok);
        assert!(
            r.message
                .contains("Write the new ports as <remote>:<local>"),
            "{}",
            r.message
        );
        assert!(r.reload && !r.from_create && !r.from_account);
        assert_eq!(r.name.as_deref(), Some("db"));
        let after = std::fs::read_to_string(dir.path().join("tunnels.toml")).unwrap();
        assert_eq!(after, SCRATCH_TUNNELS);
    }

    #[test]
    fn a_public_create_without_a_relay_fails_and_marks_from_create() {
        let _dir = scratch(SCRATCH_CONFIG, Some(SCRATCH_TUNNELS));
        let r = exec(Op::Create(NewTunnel {
            account: "demo".into(),
            name: "web".into(),
            mode: TunnelMode::Public,
            local_target: "localhost:8080".into(),
            ..NewTunnel::default()
        }));
        assert!(!r.ok);
        assert!(
            r.message.contains("No relay for account 'demo'"),
            "{}",
            r.message
        );
        assert!(r.from_create && !r.from_account);
        assert_eq!(r.zone_needed, None);
        assert_eq!(r.name, None);
    }

    #[test]
    fn selecting_an_unknown_account_fails_and_marks_from_account() {
        let _dir = scratch(SCRATCH_CONFIG, Some(SCRATCH_TUNNELS));
        let r = exec(Op::AccountSelect("nope".into()));
        assert!(!r.ok);
        assert!(r.from_account && !r.from_create);
        assert_eq!(r.name, None);
        assert!(!r.reload);
    }

    #[test]
    fn removing_the_selected_account_that_holds_tunnels_is_refused() {
        let dir = scratch(SCRATCH_CONFIG, Some(SCRATCH_TUNNELS));
        let r = exec(Op::AccountRemove("demo".into()));
        assert!(!r.ok, "{}", r.message);
        assert!(r.from_account);
        let config = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(config.contains("name = \"demo\""), "{config}");
    }

    #[test]
    fn editing_an_accounts_zone_reports_updated() {
        let _dir = scratch(SCRATCH_CONFIG, None);
        let r = exec(Op::AccountEdit(AccountEdit {
            name: "demo".into(),
            zone: Some("europe-west1-c".into()),
            project: None,
        }));
        assert!(r.ok, "{}", r.message);
        assert!(r.message.starts_with("demo updated"), "{}", r.message);
        assert!(r.from_account);
    }

    // The dialogs reach `gcloud` and the relay only after the core has checked
    // what it can check on its own, so each refusal below comes before any call
    #[test]
    fn a_rename_of_a_tunnel_that_is_not_there_is_refused() {
        let _dir = scratch(SCRATCH_CONFIG, Some(SCRATCH_TUNNELS));
        let r = exec(Op::Rename(RenameTunnel {
            account: "demo".into(),
            name: "nope".into(),
            new_name: "db2".into(),
        }));
        assert!(!r.ok, "{}", r.message);
        assert!(r.message.contains("nope"), "{}", r.message);
    }

    #[test]
    fn a_move_onto_the_same_account_is_refused_with_the_way_to_rename() {
        let _dir = scratch(SCRATCH_CONFIG, Some(SCRATCH_TUNNELS));
        let r = exec(Op::Move(MoveTunnel {
            name: "db".into(),
            from: "demo".into(),
            to: "demo".into(),
            rename_to: None,
        }));
        assert!(!r.ok, "{}", r.message);
        assert!(r.message.contains("gtunnel rename"), "{}", r.message);
    }

    #[test]
    fn an_account_added_without_a_configuration_is_refused() {
        let _dir = scratch(SCRATCH_CONFIG, None);
        let r = exec(Op::AccountAdd(NewAccount {
            configuration: String::new(),
            name: "prod".into(),
        }));
        assert!(!r.ok, "{}", r.message);
        assert!(r.message.contains("cannot be empty"), "{}", r.message);
        assert!(r.from_account);
    }

    #[test]
    fn a_status_line_is_one_line_with_a_full_stop_between_facts() {
        assert_eq!(status_line("moved db to prod"), "moved db to prod");
        assert_eq!(
            status_line("moved db to prod\nWarning: old job stays\nWarning: dns"),
            "moved db to prod. Warning: old job stays. Warning: dns"
        );
        assert_eq!(status_line(""), "");
    }

    #[test]
    fn a_running_tunnel_is_reported_with_its_name_and_url() {
        let started = Started {
            name: "db".into(),
            url: "localhost:15432".into(),
        };
        assert_eq!(running_line(&started), "db running on localhost:15432");
    }

    fn entry(name: &str, port: u16, status: TunnelStatus) -> TunnelEntry {
        TunnelEntry::new(access(name, port), status, TunnelKind::Managed)
    }

    #[test]
    fn only_a_running_row_with_a_known_port_is_measured() {
        let entries = [
            entry("up", 15000, TunnelStatus::Running),
            entry("down", 15001, TunnelStatus::Stopped),
            entry("failed", 15002, TunnelStatus::Error),
            entry("stdin", 0, TunnelStatus::Running),
        ];
        let targets = metric_targets(&entries, None, std::time::Instant::now());
        let names: Vec<_> = targets.iter().map(|t| t.tunnel.name.as_str()).collect();
        assert_eq!(names, ["up"]);
        assert_eq!(targets[0].pid, None);
    }

    #[test]
    fn only_the_selected_row_is_probed_before_its_check_is_stale() {
        let now = std::time::Instant::now();
        let mut entries = [
            entry("a", 15000, TunnelStatus::Running),
            entry("b", 15001, TunnelStatus::Running),
        ];
        for e in entries.iter_mut() {
            e.health_at = Some(now);
        }
        let probes = |selected| {
            metric_targets(&entries, selected, now)
                .iter()
                .map(|t| t.probe)
                .collect::<Vec<_>>()
        };
        assert_eq!(probes(Some("a")), [true, false]);
        assert_eq!(probes(Some("b")), [false, true]);
        assert_eq!(probes(None), [false, false]);
    }

    #[test]
    fn an_unmanaged_row_is_measured_through_the_pid_discovery_gave_it() {
        let mut stranger = entry("redis", 15379, TunnelStatus::Running);
        stranger.kind = TunnelKind::External;
        stranger.external = Some(ExternalTunnel {
            pid: 4242,
            target: "cache-1".into(),
            remote_port: 6379,
            local_port: Some(15379),
            zone: None,
        });
        let targets = metric_targets(&[stranger], None, std::time::Instant::now());
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].pid, Some(4242));
    }

    fn run_record(name: &str, account: &str, pid: u32) -> crate::ephemeral::EphemeralRecord {
        crate::ephemeral::EphemeralRecord {
            name: name.to_string(),
            account_name: account.to_string(),
            pid,
            spec: access(name, 15900).spec,
            started_at: 1_700_000_000,
            ttl_secs: Some(600),
            pid_start: None,
            owner_pid: None,
            owner_start: None,
        }
    }

    fn load(account: &str) -> Vec<TunnelEntry> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(load_entries(account))
            .expect("the list loads")
            .0
    }

    #[test]
    fn the_list_holds_the_runs_of_the_account_on_screen_and_no_others() {
        let _dir = scratch(SCRATCH_CONFIG, None);
        run_record("gt-mine", "demo", std::process::id())
            .save()
            .unwrap();
        run_record("gt-dead", "demo", i32::MAX as u32)
            .save()
            .unwrap();
        run_record("gt-theirs", "prod", std::process::id())
            .save()
            .unwrap();

        let runs: Vec<_> = load("demo")
            .into_iter()
            .filter(|e| e.kind == TunnelKind::Ephemeral)
            .map(|e| (e.name().to_string(), e.status, e.expires_at))
            .collect();
        assert_eq!(
            runs,
            [
                (
                    "gt-dead".to_string(),
                    TunnelStatus::Error,
                    Some(1_700_000_600)
                ),
                (
                    "gt-mine".to_string(),
                    TunnelStatus::Running,
                    Some(1_700_000_600)
                ),
            ]
        );
    }

    #[test]
    fn a_port_nothing_listens_on_reads_unhealthy_and_an_unknown_port_reads_unknown() {
        let _dir = scratch(SCRATCH_CONFIG, None);
        // A port that was bound a moment ago and is free now: the connect is refused
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let shut = rt.block_on(probe_health(&access("db", port)));
        assert_eq!(shut, HealthStatus::Unhealthy);
        let unknown = rt.block_on(probe_health(&access("db", 0)));
        assert_eq!(unknown, HealthStatus::Unknown);
    }

    #[test]
    fn no_metrics_come_back_when_gtunnel_is_not_initialised() {
        let _dir = crate::config::testing::TempConfigDir::new();
        let target = MetricTarget {
            tunnel: access("db", 15000),
            pid: None,
            probe: false,
        };
        let got = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(collect(&target, false, None));
        assert!(got.is_none());
    }

    #[test]
    fn an_initialised_gtunnel_measures_the_row() {
        let _dir = scratch(SCRATCH_CONFIG, Some(SCRATCH_TUNNELS));
        let target = MetricTarget {
            tunnel: PersistentTunnel {
                account_name: "demo".to_string(),
                ..access("db", 15432)
            },
            pid: None,
            probe: false,
        };
        let got = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(collect(&target, false, None));
        assert!(got.is_some());
    }

    /// The `db` row of the scratch `demo` account, which no service manager
    /// runs, once `marker` has been written for it under `run/`.
    fn stopped_row_with(marker: impl Fn(&std::path::Path, &str)) -> TunnelEntry {
        let dir = scratch(SCRATCH_CONFIG, Some(SCRATCH_TUNNELS));
        let label = daemon::platform_label("demo", "db");
        std::fs::create_dir_all(dir.path().join("run")).unwrap();
        marker(dir.path(), &label);
        let mut rows = load("demo");
        assert_eq!(rows.len(), 1, "the one declared tunnel");
        let row = rows.remove(0);
        assert_ne!(row.status, TunnelStatus::Running);
        row
    }

    #[test]
    fn a_stopped_row_reads_as_the_login_its_supervisor_stopped_on() {
        let row = stopped_row_with(|dir, label| {
            let marker = daemon::auth_marker_in(dir, label);
            std::fs::write(marker, crate::failure::Failure::LoginExpired.slug()).unwrap();
        });
        assert_eq!(row.health, HealthStatus::AuthExpired);
    }

    #[test]
    fn a_stopped_row_whose_restart_budget_ran_out_reads_as_crash_looping() {
        let row = stopped_row_with(|dir, label| {
            std::fs::write(daemon::crash_marker_in(dir, label), "exit 255").unwrap();
        });
        assert_eq!(row.health, HealthStatus::CrashLooping);
    }

    #[test]
    fn a_stopped_row_with_no_marker_reads_as_neither() {
        let row = stopped_row_with(|_, _| {});
        assert_ne!(row.health, HealthStatus::AuthExpired);
        assert_ne!(row.health, HealthStatus::CrashLooping);
    }
}
