use anyhow::Result;
use std::collections::HashSet;

use crate::commands::{confirm, resolve};
use crate::config::{Account, Config};
use crate::ephemeral::{list_ephemeral, EphemeralRecord};
use crate::expose::naming::Names;
use crate::expose::routes;
use crate::gcp::compute::{BackendService, NamedPort, UrlMap};
use crate::gcp::dns::RecordSet;
use crate::gcp::{certmanager, compute, dns, gcloud, iap, GcpClient};
use crate::lifecycle::now_secs;
use crate::probe::Holder;
use crate::state::{local_port_is_free, AccessTarget, PersistentTunnel, TunnelSpec, TunnelState};

// Advice is pasted into a shell, so a path with a space must stay one argument.
// Single quotes only: nothing inside them is expanded, and an embedded quote
// closes, escapes and reopens the string.
fn shell_quote(path: &str) -> String {
    let plain = !path.is_empty()
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+=:@%,".contains(c));
    if plain {
        path.to_string()
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}

pub const TUNNEL_ROLE: &str = "roles/iap.tunnelResourceAccessor";

// Why a credential file cannot be used, found by reading the file before gcloud
// is asked for a token. Each variant is something the user fixes on disk, so
// none of them carries the file's content: a key must never reach a log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialFileProblem {
    Missing,
    NotJson,
    UnknownType(String),
    ReadableByOthers,
    NotAbsolute,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    GcloudMissing,
    GcloudAuth {
        account: String,
        // Set for an account that names one: `gcloud auth login` is then the
        // wrong advice, because the key and not a person is what must sign in
        credential_file: Option<String>,
        // Built where the account is at hand, because the right login names
        // its configuration and depends on whether anyone is at a terminal
        advice: String,
    },
    // What is wrong with the file itself, found before any token is asked for
    // so a bad file is named even when the probe fails after it
    CredentialFile {
        account: String,
        path: String,
        problem: CredentialFileProblem,
    },
    // `writable`: pip can install into gcloud's own site-packages, so no
    // `--user`. `site_packages`: gcloud runs its Python with them, so no
    // variable is needed for a --user install to be seen
    NumpyMissing {
        writable: bool,
        site_packages: bool,
    },
    // The tunnel's own log carries gcloud's NumPy warning, so this tunnel was
    // started by a gcloud whose Python has no NumPy: the probe above asks
    // the gcloud on PATH, and a service can run another
    NumpyWarned {
        tunnel: String,
    },
    StaleState {
        tunnel: String,
    },
    // An `expose` that claimed a name and a relay port and never finished, so
    // the port stays held until this is cleared
    StaleReservation {
        tunnel: String,
    },
    // A service on this machine that no record in tunnels.toml owns: the mirror of
    // StaleState. Machine-wide, so it carries a label and no account.
    OrphanService {
        label: String,
    },
    MissingInstance {
        tunnel: String,
    },
    FirewallMissing {
        tunnel: String,
        command: String,
    },
    // The project's firewall rules could not be listed, so whether a rule
    // exists is unknown: reporting every tunnel's rule as missing would send
    // the person to create one that is already there
    FirewallUnread {
        account: String,
        reason: String,
    },
    IamMissing {
        tunnel: String,
        role: &'static str,
    },
    PortConflict {
        tunnel: String,
        port: u16,
    },
    // tunnels.toml says one thing about starting at login, the service manager
    // another. The record is what the user edits, so the record wins the fix.
    AutoStartDrift {
        tunnel: String,
        record: bool,
        installed: bool,
    },
    DeadEphemeral {
        name: String,
    },
    RelayMissing {
        account: String,
    },
    // A relay that no `relay up` has converged since an upgrade. Not
    // fixable by `--fix`: the repair is `relay up`, which asks before it runs.
    RelayOutOfDate {
        account: String,
        what: &'static str,
    },
    // The relay boots from an image family once and nothing patches it after:
    // with no external IP and no Cloud NAT it cannot reach the mirrors, and a
    // kernel update needs a reboot nobody schedules. Age is the only signal.
    RelayImageOld {
        account: String,
        days: u64,
    },
    CertNotActive {
        domain: String,
        state: String,
    },
    OrphanDns {
        zone: String,
        fqdn: String,
    },
    UnknownDns {
        zone: String,
        fqdn: String,
    },
    OrphanBackend {
        name: String,
    },
    OrphanHostRule {
        host: String,
    },
    OrphanNamedPort {
        name: String,
    },
    // One job for the whole machine, so it carries no account or tunnel
    WatchdogMissing,
    // An account made before `run` and `run-*` were reserved. It keeps
    // working; only its log files can collide with a run's, so the person
    // decides when to rename it
    ReservedAccountName {
        account: String,
    },
    // The tunnel's own log says it ran out of descriptors, with whoever is
    // holding its connections now. None when lsof is not there to ask
    DescriptorsExhausted {
        tunnel: String,
        holder: Option<Holder>,
    },
    // The run directory cannot be read, so which runs are live is unknown: a
    // scan that read it as empty would call a run's DNS record an orphan.
    // Machine-wide and report only, since the cause is the directory's.
    RunDirUnreadable {
        reason: String,
    },
    // A file in the run directory that this version cannot parse, most often a
    // record a newer gtunnel wrote. Its process may be alive and its port is
    // still held, so the file is left alone: deleting it is the one thing that
    // would free a port something is using.
    UnreadableRunRecord {
        file: String,
        reason: String,
    },
    // A key in one of the two hand-edited files that the structs drop on load.
    // Report only: which of the file's keys was meant is the person's call,
    // and gtunnel rewriting a file they edit would lose their layout.
    UnknownKey {
        file: String,
        path: String,
    },
    // A key in config.toml that an exported variable outvotes, so editing the
    // file changes nothing. Report only: the variable is the shell's, and the
    // person decides which of the two to unset.
    SettingOverridden {
        key: String,
        variable: String,
        file: String,
        effective: String,
    },
    // A variable the shell sets whose value is not the one in the tunnel's
    // service definition, so the supervised gcloud sees another gcloud, proxy
    // or CA than this shell does. Names only, never values: a proxy URL can
    // carry a password and a finding is printed, logged and sent as JSON.
    ServiceEnvDrift {
        tunnel: String,
        variable: String,
    },
    // The one machine-wide watchdog watches another config directory than the
    // one this shell uses, so these tunnels have no wedge recovery. Report
    // only: reinstalling from here would take the watchdog away from the
    // directory it watches now, and which one should have it is the person's
    // call. Directories only, never another environment value.
    WatchdogConfigDir {
        watched: String,
        current: String,
    },
    // Notifications are on and this machine cannot show one. Report only: the
    // missing piece is the desktop's, never gtunnel's to install.
    NotifierUnavailable {
        reason: String,
    },
}

impl Finding {
    // gtunnel removes only what it created; everything else is explained so the
    // person decides
    pub fn fixable(&self) -> bool {
        matches!(
            self,
            Finding::StaleState { .. }
                | Finding::StaleReservation { .. }
                | Finding::OrphanService { .. }
                | Finding::AutoStartDrift { .. }
                | Finding::DeadEphemeral { .. }
                | Finding::OrphanDns { .. }
                | Finding::OrphanBackend { .. }
                | Finding::OrphanHostRule { .. }
                | Finding::OrphanNamedPort { .. }
                | Finding::WatchdogMissing
        )
    }

    pub fn describe(&self) -> String {
        match self {
            Finding::GcloudMissing => {
                "gcloud is not on PATH. Install the Google Cloud SDK".to_string()
            }
            Finding::GcloudAuth {
                account,
                credential_file: None,
                advice,
            } => format!("gcloud has no usable credentials for account '{account}'. {advice}"),
            Finding::GcloudAuth {
                account,
                credential_file: Some(_),
                advice,
            } => format!("Account '{account}' has no token. {advice}"),
            Finding::CredentialFile {
                account,
                path,
                problem,
            } => match problem {
                CredentialFileProblem::Missing => {
                    format!("Account '{account}': the credential file {path} does not exist or cannot be read")
                }
                CredentialFileProblem::NotJson => {
                    format!("Account '{account}': the credential file {path} is not JSON")
                }
                CredentialFileProblem::UnknownType(kind) => format!(
                    "Account '{account}': the credential file {path} has type '{kind}'; \
                     expected service_account or external_account"
                ),
                CredentialFileProblem::ReadableByOthers => format!(
                    "Account '{account}': the key {path} is readable by other users. \
                     Run `chmod 600 {}`",
                    shell_quote(path)
                ),
                CredentialFileProblem::NotAbsolute => format!(
                    "Account '{account}': credential_file {path} is not an absolute path, so a \
                     service cannot resolve it. Run `gtunnel account edit {account} \
                     --credential-file <absolute path>`, or `--credential-file \"\"` to clear it"
                ),
            },
            Finding::NumpyMissing {
                writable,
                site_packages,
            } => {
                let user = if *writable { "" } else { " --user" };
                let variable = if *site_packages {
                    String::new()
                } else {
                    " gcloud runs that Python without site packages, so also export \
                     `CLOUDSDK_PYTHON_SITEPACKAGES=1` and `gtunnel restart` each running tunnel \
                     so its service carries it."
                        .to_string()
                };
                format!(
                    "gcloud's Python is missing numpy, which makes IAP tunnels slow. Install it: \
                     `$(gcloud info --format=\"value(basic.python_location)\") -m pip install{user} \
                     numpy`.{variable}"
                )
            }
            Finding::NumpyWarned { tunnel } => format!(
                "Tunnel '{tunnel}': gcloud warned that it runs without NumPy, which slows large \
                 transfers over IAP. {NUMPY_ADVICE}, then `gtunnel restart {tunnel}`"
            ),
            Finding::StaleState { tunnel } => {
                format!("Tunnel '{tunnel}' is in tunnels.toml but has no service installed")
            }
            Finding::StaleReservation { tunnel } => format!(
                "Tunnel '{tunnel}' claimed a relay port more than {} minutes ago and never \
                 finished exposing",
                crate::state::RESERVATION_STALE_SECS / 60
            ),
            Finding::OrphanService { label } => format!(
                "Service {label} is installed but no tunnel in tunnels.toml owns it, so it may \
                 still hold a local port at login"
            ),
            Finding::MissingInstance { tunnel } => {
                format!("Tunnel '{tunnel}' points at an instance that no longer exists")
            }
            Finding::FirewallMissing { tunnel, command } => {
                format!("Tunnel '{tunnel}' has no firewall rule for IAP:\n    {command}")
            }
            Finding::FirewallUnread { account, reason } => format!(
                "Account '{account}': could not read firewall rules: {reason}; the IAP firewall \
                 check was skipped"
            ),
            Finding::IamMissing { tunnel, role } => {
                format!("Tunnel '{tunnel}' needs {role} on the instance or project")
            }
            Finding::PortConflict { tunnel, port } => {
                format!("Tunnel '{tunnel}' wants local port {port}, which is already in use")
            }
            Finding::AutoStartDrift {
                tunnel,
                record,
                installed,
            } => {
                if *installed {
                    format!(
                        "Tunnel '{tunnel}' starts at login, but tunnels.toml has auto-start off. \
                         Run `gtunnel autostart {tunnel} --off` to match the record, or \
                         `--on` to keep it"
                    )
                } else {
                    let _ = record;
                    format!(
                        "Tunnel '{tunnel}' has auto-start on in tunnels.toml but nothing starts it \
                         at login. Run `gtunnel autostart {tunnel} --on` to install it"
                    )
                }
            }
            Finding::DeadEphemeral { name } => {
                format!("Run record '{name}' belongs to a process that is gone")
            }
            Finding::RelayMissing { account } => format!(
                "Account '{account}' has Expose tunnels but no relay. Run `gtunnel relay up`"
            ),
            Finding::RelayOutOfDate { account, what } => format!(
                "The relay for account '{account}' has an out-of-date {what}. Run \
                 `gtunnel relay up` to update it in place"
            ),
            Finding::RelayImageOld { account, days } => format!(
                "The relay for account '{account}' was built {days} days ago and its image has \
                 not been patched since. Run `gtunnel relay up --recreate` to rebuild it \
                 (exposed URLs are down while it runs)"
            ),
            Finding::CertNotActive { domain, state } => {
                format!("Certificate for {domain} is {state}, so HTTPS does not work yet")
            }
            Finding::OrphanDns { zone, fqdn } => {
                format!("DNS record {fqdn} in zone {zone} points at the relay but has no tunnel")
            }
            Finding::UnknownDns { zone, fqdn } => format!(
                "DNS record {fqdn} in zone {zone} points at the relay but gtunnel did not \
                 create it. Remove it yourself if it is stale: `gcloud dns record-sets delete \
                 {fqdn} --type=A --zone={zone}`"
            ),
            Finding::OrphanBackend { name } => {
                format!("Backend service {name} has no tunnel")
            }
            Finding::OrphanHostRule { host } => {
                format!("Load balancer host rule for {host} has no tunnel")
            }
            Finding::OrphanNamedPort { name } => {
                format!("Named port {name} on the relay has no tunnel")
            }
            Finding::DescriptorsExhausted { tunnel, holder } => {
                let who = match holder {
                    // The line in the log may be hours old; the count is
                    // from a listing taken just now, so say which is which
                    // rather than letting a bystander read as the cause
                    Some(h) => format!(
                        "{} (pid {}) is holding {} of its connections right now",
                        h.command, h.pid, h.count
                    ),
                    None => "the process holding its connections could not be identified, \
                             which is what `lsof` being absent looks like"
                        .to_string(),
                };
                format!(
                    "Tunnel '{tunnel}' ran out of file descriptors: {who}. Deal with that, \
                     then `gtunnel restart {tunnel}`"
                )
            }
            Finding::RunDirUnreadable { reason } => format!(
                "The run directory cannot be read ({reason}), so live runs are not known and \
                 nothing that depends on them was checked"
            ),
            Finding::UnreadableRunRecord { file, reason } => format!(
                "Run record {file} cannot be read by this version ({reason}). The run is not \
                 listed or reaped, and the ports it names stay reserved. Upgrade gtunnel; if it \
                 is damaged, stop its process and delete the file"
            ),
            Finding::ReservedAccountName { account } => format!(
                "Account '{account}' has a reserved name: run logs are written as \
                 run-<account>-<name>.log, so its tunnel logs can share a file with a run. \
                 Rename the account: add one under a new name, `gtunnel move` its tunnels, then \
                 `gtunnel account remove {account}`"
            ),
            Finding::UnknownKey { file, path } => format!(
                "{file} has a key gtunnel ignores: {path}. Edit the file and remove or move it"
            ),
            Finding::SettingOverridden {
                key,
                variable,
                file,
                effective,
            } => format!(
                "{key} is {effective} here because {variable} is set in the environment; \
                 config.toml says '{file}' and is ignored for it. Unset {variable} to use the file"
            ),
            Finding::ServiceEnvDrift { tunnel, variable } => format!(
                "{variable} in this shell differs from the one in the service of tunnel '{tunnel}', \
                 so its gcloud may not see what this shell does. Run `gtunnel restart {tunnel}` \
                 to write the shell's value"
            ),
            Finding::WatchdogMissing => format!(
                "No watchdog is installed, so a tunnel that wedges stays wedged until someone \
                 notices. Run `gtunnel watch install` to check every {}s",
                crate::settings::current().watch_interval.as_secs()
            ),
            Finding::WatchdogConfigDir { watched, current } => format!(
                "The watchdog watches the tunnels in {watched}, not the ones in {current}, \
                 so a tunnel here that wedges stays wedged. Run `gtunnel watch install` \
                 from this shell to watch {current} instead"
            ),
            Finding::NotifierUnavailable { reason } => {
                format!("Desktop notifications are on but cannot be shown: {reason}")
            }
        }
    }
}

// The answer `Too many open files` sends a person here for. The log is the
// trigger rather than the connection count, because the count a tunnel wedges
// at is whatever ceiling its unit was installed with, and an old unit's is 256.
pub fn out_of_descriptors(log: &str) -> bool {
    log.contains("Too many open files")
}

// Google's own fix (IAP TCP forwarding, "Increasing the TCP upload
// bandwidth"). gcloud bundles a Python of its own, so the system's NumPy does
// not count. A package install of the SDK leaves that Python root-owned, so
// `--user` is the form that works without sudo; the bundled Python reads user
// site-packages by itself, and only a Python gcloud runs with `-S` needs the
// variable. The variable is one the service definition already carries, so a
// restart picks it up. Only gcloud before 591 prints the warning this goes with
const NUMPY_ADVICE: &str = "Install numpy into gcloud's Python: \
    `$(gcloud info --format=\"value(basic.python_location)\") -m pip install --user numpy`, and \
    if `gcloud info --format=\"value(basic.site_packages)\"` says False, set \
    `CLOUDSDK_PYTHON_SITEPACKAGES=1`";

pub fn numpy_warned(tunnel: &str, log: &str) -> Option<Finding> {
    log.contains(crate::failure::NUMPY_WARNING)
        .then(|| Finding::NumpyWarned {
            tunnel: tunnel.to_string(),
        })
}

pub fn descriptors_exhausted(tunnel: &str, log: &str, holders: &[Holder]) -> Option<Finding> {
    out_of_descriptors(log).then(|| Finding::DescriptorsExhausted {
        tunnel: tunnel.to_string(),
        holder: holders.first().cloned(),
    })
}

/// Accounts the name rule would refuse today. Pure, because it reads only the
/// config and needs neither gcloud nor the network.
pub fn reserved_accounts(config: &Config) -> Vec<String> {
    config
        .accounts
        .iter()
        .filter(|a| crate::config::is_reserved_account_name(&a.name))
        .map(|a| a.name.clone())
        .collect()
}

/// Keys the two config files carry that gtunnel drops on load.
///
/// Reads the files itself rather than taking the parsed structs, because the
/// structs are what lost the keys. A missing file is nothing to report, and so
/// is one that does not parse: loading already stops on that with the line.
pub fn unknown_key_findings(dir: &std::path::Path) -> Vec<Finding> {
    let mut out = Vec::new();
    let mut scan = |file: &str, keys: Option<Vec<String>>| {
        out.extend(
            keys.unwrap_or_default()
                .into_iter()
                .map(|path| Finding::UnknownKey {
                    file: file.to_string(),
                    path,
                }),
        );
    };
    let read = |file: &str| std::fs::read_to_string(dir.join(file)).ok();
    scan(
        "config.toml",
        read("config.toml").and_then(|t| crate::config::unknown_keys::<Config>(&t).ok()),
    );
    scan(
        "tunnels.toml",
        read("tunnels.toml").and_then(|t| crate::state::unknown_tunnel_keys(&t).ok()),
    );
    out
}

/// One finding per key the environment overrides. `env` is a parameter so the
/// finding is tested without touching the process environment.
pub fn setting_override_findings(cfg: &Config, env: crate::settings::EnvFn) -> Vec<Finding> {
    // A value that does not resolve is not an override: the command that was
    // typed has already refused it by name
    let Ok(resolved) = crate::settings::resolve(cfg, env) else {
        return Vec::new();
    };
    resolved
        .overrides
        .into_iter()
        .map(|o| Finding::SettingOverridden {
            key: o.key.to_string(),
            variable: o.variable.to_string(),
            file: o.file,
            effective: o.effective,
        })
        .collect()
}

/// The forwarded variables the shell sets whose value differs from the one in
/// `installed`, a tunnel's service definition. A variable the shell lacks is
/// not reported: a shell without the proxy proves nothing about the job's.
pub fn service_env_findings(
    tunnel: &str,
    installed: &str,
    get: &dyn Fn(&str) -> Option<String>,
) -> Vec<Finding> {
    crate::daemon::FORWARDED_ENV_VARS
        .into_iter()
        .filter_map(|name| {
            let shell = get(name).filter(|v| !v.trim().is_empty())?;
            (crate::daemon::forwarded_in(installed, name).as_deref() != Some(shell.as_str())).then(
                || Finding::ServiceEnvDrift {
                    tunnel: tunnel.to_string(),
                    variable: name.to_string(),
                },
            )
        })
        .collect()
}

/// Reads the file's `type` field and its mode, and nothing else: the rest of a
/// key is a secret, and a finding is printed, logged and sent as JSON. A
/// workload identity file holds no secret, so only a key is held to a mode.
pub fn credential_file_finding(account: &str, path: &std::path::Path) -> Option<Finding> {
    let problem = credential_file_problem(path)?;
    Some(Finding::CredentialFile {
        account: account.to_string(),
        path: path.display().to_string(),
        problem,
    })
}

fn credential_file_problem(path: &std::path::Path) -> Option<CredentialFileProblem> {
    // Before reading: a relative path would be read against the shell's
    // directory here, and a service would resolve it against nothing
    if !path.is_absolute() {
        return Some(CredentialFileProblem::NotAbsolute);
    }
    let Ok(bytes) = std::fs::read(path) else {
        return Some(CredentialFileProblem::Missing);
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Some(CredentialFileProblem::NotJson);
    };
    let kind = value.get("type").and_then(|t| t.as_str()).unwrap_or("");
    match kind {
        "service_account" => {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path).ok()?.permissions().mode();
            (mode & 0o077 != 0).then_some(CredentialFileProblem::ReadableByOthers)
        }
        "external_account" => None,
        other => Some(CredentialFileProblem::UnknownType(other.to_string())),
    }
}

// The watchdog is machine-wide, so doctor reports it once rather than once per
// account. It is only worth reporting when there is a tunnel for it to watch:
// a fresh install with nothing in tunnels.toml is not missing anything.
// An unreadable directory is a finding of its own: dropping it to "no runs"
// would also drop every dead record it holds, and say nothing about why
fn run_record_findings(runs: Result<Vec<(EphemeralRecord, bool)>>) -> Vec<(String, Finding)> {
    match runs {
        Ok(runs) => runs
            .into_iter()
            .filter(|(_, alive)| !alive)
            .map(|(record, _)| {
                (
                    record.account_name.clone(),
                    Finding::DeadEphemeral { name: record.name },
                )
            })
            .collect(),
        Err(e) => vec![(
            String::new(),
            Finding::RunDirUnreadable {
                reason: format!("{e:#}"),
            },
        )],
    }
}

fn unreadable_record_findings(
    records: Vec<crate::ephemeral::UnreadableRecord>,
) -> Vec<(String, Finding)> {
    records
        .into_iter()
        .map(|r| {
            (
                r.account.unwrap_or_default(),
                Finding::UnreadableRunRecord {
                    file: r.file,
                    reason: r.reason,
                },
            )
        })
        .collect()
}

pub fn watchdog_finding(installed: bool, tunnels: usize) -> Option<Finding> {
    (!installed && tunnels > 0).then_some(Finding::WatchdogMissing)
}

/// The installed watchdog definition `installed` against `current`, the
/// directory this shell uses. A definition without `GTUNNEL_CONFIG_DIR` was
/// written from the default directory, `default`.
pub fn watchdog_dir_finding(
    installed: &str,
    current: &std::path::Path,
    default: &std::path::Path,
) -> Option<Finding> {
    // A blank value is dropped by the supervisor, which then reads the default
    let value = crate::daemon::forwarded_in(installed, "GTUNNEL_CONFIG_DIR")
        .filter(|v| !v.trim().is_empty());
    let watched = value.as_deref().map_or(default, std::path::Path::new);
    // Two spellings of one directory (`/tmp` and `/private/tmp` on macOS) are
    // the same directory; a path that does not resolve is compared as written
    let resolved = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.into());
    (resolved(watched) != resolved(current)).then(|| Finding::WatchdogConfigDir {
        watched: watched.display().to_string(),
        current: current.display().to_string(),
    })
}

/// Where the machine-wide watchdog's definition is read from on macOS: the
/// `~/Library/LaunchAgents` copy every install writes. The copy under
/// `config_dir()/agents` was written from this same directory, so it can never
/// disagree with it.
#[cfg(target_os = "macos")]
fn watchdog_definition_path() -> Result<std::path::PathBuf> {
    crate::daemon::launchd::agent_path(crate::daemon::watchdog_label())
}

/// The watchdog definition the whole machine runs, whichever directory it was
/// installed from.
fn machine_watchdog_text() -> Option<String> {
    #[cfg(target_os = "macos")]
    return std::fs::read_to_string(watchdog_definition_path().ok()?).ok();
    #[cfg(not(target_os = "macos"))]
    crate::daemon::installed_watchdog_text()
}

/// Asked only with notifications on: off, a machine with no notifier is fine.
pub fn notifier_finding(
    enabled: bool,
    probe: impl FnOnce() -> Result<(), String>,
) -> Option<Finding> {
    if !enabled {
        return None;
    }
    probe()
        .err()
        .map(|reason| Finding::NotifierUnavailable { reason })
}

/// Services installed on this machine that no record in `tunnels.toml` owns.
///
/// The comparison is against the labels the records produce, never against a
/// label taken apart: an account or a tunnel name may itself hold a dot or a
/// dash, so splitting a label back into the two is a guess. The watchdog is
/// one job for the machine and owns no record, so it is never an orphan.
pub fn orphan_services(installed: &[String], expected: &HashSet<String>) -> Vec<String> {
    let watchdog = crate::daemon::watchdog_label();
    let watchdog_unit = format!("{watchdog}.service");
    let mut orphans: Vec<String> = installed
        .iter()
        .filter(|label| {
            !expected.contains(*label) && *label != watchdog && **label != watchdog_unit
        })
        .cloned()
        .collect();
    // The two macOS directories hold the same definition twice
    orphans.sort();
    orphans.dedup();
    orphans
}

// The label a definition file stands for, or None for a file that is not a
// gtunnel job. The prefix is what keeps another tool's plist from being read
// as an orphan and then removed.
#[cfg(target_os = "macos")]
fn label_of_file(file_name: &str) -> Option<String> {
    let label = file_name.strip_suffix(".plist")?;
    label.starts_with("com.gtunnel.").then(|| label.to_string())
}

#[cfg(not(target_os = "macos"))]
fn label_of_file(file_name: &str) -> Option<String> {
    (file_name.starts_with("gtunnel-") && file_name.ends_with(".service"))
        .then(|| file_name.to_string())
}

// Only these directories are ever listed. Both macOS ones are shared with every
// other config dir on the machine (LaunchAgents is keyed to the home, not to
// GTUNNEL_CONFIG_DIR), so a file found here is judged by `owned_by` first.
fn service_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(target_os = "macos")]
    {
        if let Ok(dir) = crate::daemon::launchd::agents_dir() {
            dirs.push(dir);
        }
        if let Ok(dir) = crate::config::config_dir() {
            dirs.push(dir.join("agents"));
        }
    }
    #[cfg(not(target_os = "macos"))]
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".config/systemd/user"));
    }
    dirs
}

/// Whether a service definition belongs to the config dir `config_dir`.
///
/// `tunnels.toml` only speaks for its own config dir, but the service manager's
/// directory holds every config dir's services. A service logs to
/// `<config_dir>/logs/`, so its log path is the one thing in the file that
/// names its owner. A file whose log path cannot be read belongs to nobody:
/// guessing wrong here deletes a service someone else is running.
pub fn owned_by(text: &str, config_dir: &std::path::Path) -> bool {
    #[cfg(target_os = "macos")]
    let log = crate::daemon::launchd::plist_log_path(text);
    #[cfg(not(target_os = "macos"))]
    let log = crate::daemon::systemd::unit_log_path(text);
    log.is_some_and(|log| crate::daemon::is_within(&log, &config_dir.join("logs")))
}

/// The thin caller over [`orphan_services`]: lists `dirs` and builds the
/// expected labels from every record in every account. A directory that cannot
/// be read holds nothing to report. A file inside `config_dir` is this
/// config's by location; any other is a candidate only if `owned_by` says so.
pub fn find_orphan_services(
    dirs: &[std::path::PathBuf],
    tunnels: &[crate::state::PersistentTunnel],
    config_dir: &std::path::Path,
) -> Vec<String> {
    let expected: HashSet<String> = tunnels
        .iter()
        .map(|t| crate::daemon::platform_label(&t.account_name, &t.name))
        .collect();
    let mut installed = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        // Exactly `agents/`, never the config dir as a whole: it can be `$HOME`,
        // which contains the shared LaunchAgents directory
        let ours_by_location = dir == &config_dir.join("agents");
        for entry in entries.flatten() {
            let Some(label) = entry
                .file_name()
                .into_string()
                .ok()
                .and_then(|name| label_of_file(&name))
            else {
                continue;
            };
            if ours_by_location
                || std::fs::read_to_string(entry.path())
                    .is_ok_and(|text| owned_by(&text, config_dir))
            {
                installed.push(label);
            }
        }
    }
    orphan_services(&installed, &expected)
}

// The exact command that makes an Access tunnel's port reachable through IAP
pub fn firewall_fix_command(acct: &Account, network: &str, port: u16) -> String {
    format!(
        "gcloud compute firewall-rules create gt-allow-iap-{port} --project={} \
         --network={network} --direction=INGRESS --allow=tcp:{port} \
         --source-ranges=35.235.240.0/20",
        acct.project
    )
}

fn host_rules(map: &UrlMap) -> Vec<String> {
    map.0
        .get("hostRules")
        .and_then(|r| r.as_array())
        .map(|rules| {
            rules
                .iter()
                .filter_map(|rule| rule.get("hosts").and_then(|h| h.as_array()))
                .flatten()
                .filter_map(|host| host.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

// A running `gtunnel run` publishes a hostname that tunnels.toml never sees, so
// its route is owned until the process is gone
pub fn ephemeral_ownership(
    records: &[(EphemeralRecord, bool)],
    account: &str,
) -> (HashSet<String>, HashSet<String>) {
    let mut hostnames = HashSet::new();
    let mut names = HashSet::new();
    for (record, alive) in records {
        if !alive || record.account_name != account {
            continue;
        }
        if let TunnelSpec::Expose { hostname, .. } = &record.spec {
            hostnames.insert(hostname.clone());
            names.insert(record.name.clone());
        }
    }
    (hostnames, names)
}

// Everything that owns a route right now: tunnels.toml plus the live runs.
// Both are re-read at fix time, not at scan time.
pub fn live_ownership(
    tunnels: &[PersistentTunnel],
    records: &[(EphemeralRecord, bool)],
    account: &str,
) -> (HashSet<String>, HashSet<String>) {
    let (mut hostnames, mut names) = ephemeral_ownership(records, account);
    for t in tunnels {
        if t.account_name != account {
            continue;
        }
        if let TunnelSpec::Expose { hostname, .. } = &t.spec {
            hostnames.insert(hostname.clone());
            names.insert(t.name.clone());
        }
    }
    (hostnames, names)
}

// The fix pass runs after a confirmation prompt, so `gtunnel run` or
// `gtunnel expose` can claim a route between the scan and the delete
pub fn claimed_since_scan(
    finding: &Finding,
    hostnames: &HashSet<String>,
    tunnels: &HashSet<String>,
    names: &Names,
) -> bool {
    match finding {
        Finding::OrphanDns { fqdn, .. } => hostnames.contains(fqdn.trim_end_matches('.')),
        Finding::OrphanHostRule { host } => hostnames.contains(host),
        Finding::OrphanBackend { name } => tunnels.iter().any(|t| names.backend(t) == *name),
        Finding::OrphanNamedPort { name } => tunnels.iter().any(|t| names.named_port(t) == *name),
        _ => false,
    }
}

// Relay resources whose tunnel is gone. Only resources gtunnel named are
// considered, so a hand-made record or backend is never touched
#[allow(clippy::too_many_arguments)]
pub fn find_expose_orphans(
    state_hostnames: &HashSet<String>,
    state_names: &HashSet<String>,
    relay_ip: &str,
    records: &[(String, RecordSet)],
    backends: &[BackendService],
    url_map: &UrlMap,
    named_ports: &[NamedPort],
    names: &Names,
) -> Vec<Finding> {
    let mut findings = Vec::new();

    // Account names share dash-separated prefixes, so the name alone cannot say
    // whose backend this is; only the owner tag gtunnel wrote can
    let owner = names.owner();
    let backend_prefix = format!("gt-{}-", names.account);

    // A Cloud DNS record carries no description, so pointing at the relay IP
    // proves nothing on its own. A record is gtunnel's only when gtunnel still
    // holds a resource it did tag for the same tunnel.
    let mut owned_labels: HashSet<&str> = HashSet::new();
    for backend in backends {
        if backend.description.as_deref() == Some(owner.as_str())
            && let Some(tunnel) = backend.name.strip_prefix(&backend_prefix)
        {
            owned_labels.insert(tunnel);
        }
    }
    for port in named_ports {
        if let Some(tunnel) = port.name.strip_prefix("gt-") {
            owned_labels.insert(tunnel);
        }
    }
    let owned_hosts: HashSet<String> = host_rules(url_map).into_iter().collect();

    for (zone, record) in records {
        if record.rtype != "A" || record.rrdatas != [relay_ip.to_string()] {
            continue;
        }
        let hostname = record.name.trim_end_matches('.');
        if state_hostnames.contains(hostname) {
            continue;
        }
        let label = hostname.split('.').next().unwrap_or_default();
        if owned_hosts.contains(hostname) || owned_labels.contains(label) {
            findings.push(Finding::OrphanDns {
                zone: zone.clone(),
                fqdn: record.name.clone(),
            });
        } else {
            findings.push(Finding::UnknownDns {
                zone: zone.clone(),
                fqdn: record.name.clone(),
            });
        }
    }

    for backend in backends {
        if backend.description.as_deref() != Some(owner.as_str()) {
            continue;
        }
        let Some(tunnel) = backend.name.strip_prefix(&backend_prefix) else {
            continue;
        };
        if backend.name == names.default_backend || state_names.contains(tunnel) {
            continue;
        }
        findings.push(Finding::OrphanBackend {
            name: backend.name.clone(),
        });
    }

    for host in host_rules(url_map) {
        if !state_hostnames.contains(&host) {
            findings.push(Finding::OrphanHostRule { host });
        }
    }

    let default_port = names.default_named_port();
    for port in named_ports {
        let Some(tunnel) = port.name.strip_prefix("gt-") else {
            continue;
        };
        if port.name == default_port || state_names.contains(tunnel) {
            continue;
        }
        findings.push(Finding::OrphanNamedPort {
            name: port.name.clone(),
        });
    }

    findings
}

// Everything gtunnel can see about one account, without changing anything
/// The Python gcloud runs, as `gcloud info` reports it, and whether it runs
/// it with site packages. Without them gcloud's wrapper passes `-S`, and a
/// NumPy installed with `--user` is not seen. The bundled Python turns them
/// on by itself, which is why a --user install works there with no variable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcloudPython {
    pub path: String,
    pub site_packages: bool,
}

// `value(basic.python_location,basic.site_packages)` prints the two on one
// line, tab-separated, the boolean spelled as Python spells it. An unset
// location is blank
pub fn gcloud_python(stdout: &str) -> Option<GcloudPython> {
    let line = stdout.lines().next()?;
    let mut fields = line.split('\t');
    let path = fields.next()?.trim();
    if path.is_empty() {
        return None;
    }
    Some(GcloudPython {
        path: path.to_string(),
        site_packages: fields.next().is_some_and(|f| f.trim() == "True"),
    })
}

/// What the NumPy check learned. `writable` is whether pip can install into
/// that Python's own site-packages, which decides the advice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NumpyCheck {
    pub missing: bool,
    pub writable: bool,
    pub site_packages: bool,
}

// One run answers both: the first line says whether pip's target directory
// is writable, the exit says whether numpy imports
const NUMPY_PROBE: &str = "import os, sysconfig\n\
print(os.access(sysconfig.get_paths()['purelib'], os.W_OK))\n\
import numpy";

// Without numpy gcloud falls back to a pure-Python socket loop, and an IAP
// tunnel runs several times slower. A probe that cannot run reports nothing:
// a finding nobody can act on is worse than silence
async fn numpy_check() -> Option<NumpyCheck> {
    let gcloud_path = gcloud::find_gcloud()?;
    numpy_check_at(
        &gcloud_path,
        crate::proc::GCLOUD_BOUND,
        crate::proc::LOCAL_TOOL_BOUND,
    )
    .await
}

// Both children are bounded and read nothing from stdin: under MCP stdin is
// the JSON-RPC stream, and a gcloud that hangs would hold every later tool
// call behind this one. Running out of time is the same as not being able to
// run: no finding, because the check never learned the answer.
async fn numpy_check_at(
    gcloud_path: &std::path::Path,
    gcloud_bound: std::time::Duration,
    python_bound: std::time::Duration,
) -> Option<NumpyCheck> {
    let mut info = tokio::process::Command::new(gcloud_path);
    info.args([
        "info",
        "--format=value(basic.python_location,basic.site_packages)",
    ])
    .stdin(std::process::Stdio::null());
    let info = crate::proc::output_within(info, gcloud_bound, "gcloud info")
        .await
        .ok()?;
    if !info.status.success() {
        return None;
    }
    let python = gcloud_python(&String::from_utf8_lossy(&info.stdout))?;
    // The question asked of the Python the way gcloud runs it
    let mut probe = tokio::process::Command::new(&python.path);
    if !python.site_packages {
        probe.arg("-S");
    }
    probe
        .args(["-c", NUMPY_PROBE])
        .stdin(std::process::Stdio::null());
    let out = crate::proc::output_within(probe, python_bound, "python import numpy")
        .await
        .ok()?;
    let writable = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .is_some_and(|l| l.trim() == "True");
    Some(NumpyCheck {
        missing: !out.status.success(),
        writable,
        site_packages: python.site_packages,
    })
}

pub async fn run_doctor(
    cfg: &Config,
    state: &TunnelState,
    accounts: &[&Account],
) -> Vec<(String, Finding)> {
    let mut out = Vec::new();

    if gcloud::find_gcloud().is_none() {
        out.push((String::new(), Finding::GcloudMissing));
    } else if let Some(check) = numpy_check().await
        && check.missing
    {
        out.push((
            String::new(),
            Finding::NumpyMissing {
                writable: check.writable,
                site_packages: check.site_packages,
            },
        ));
    }

    if let Some(finding) = watchdog_finding(
        crate::daemon::watchdog_installed().await,
        state.tunnels.len(),
    ) {
        out.push((String::new(), finding));
    }

    // Nothing to watch, nothing to report; an unresolvable path skips the check
    if !state.tunnels.is_empty()
        && let Some(installed) = machine_watchdog_text()
        && let (Ok(current), Ok(default)) = (
            crate::config::config_dir(),
            crate::config::default_config_dir(),
        )
        && let Some(finding) = watchdog_dir_finding(&installed, &current, &default)
    {
        out.push((String::new(), finding));
    }

    // The check blocks, on a process or on a runtime of its own, so it leaves
    // this one's worker thread
    let enabled = crate::settings::current().notifications;
    let probe = if enabled {
        tokio::task::spawn_blocking(crate::notify::check)
            .await
            .unwrap_or(Ok(()))
    } else {
        Ok(())
    };
    if let Some(finding) = notifier_finding(enabled, || probe) {
        out.push((String::new(), finding));
    }

    for account in reserved_accounts(cfg) {
        out.push((account.clone(), Finding::ReservedAccountName { account }));
    }

    // The files are shared by every account, so these carry none
    if let Ok(config_dir) = crate::config::config_dir() {
        for finding in unknown_key_findings(&config_dir) {
            out.push((String::new(), finding));
        }
    }

    for finding in setting_override_findings(cfg, &|name| std::env::var(name).ok()) {
        out.push((String::new(), finding));
    }

    // Machine-wide like the watchdog: a service has no account the scan could
    // file it under, since the record that would name it is the thing missing
    if let Ok(config_dir) = crate::config::config_dir() {
        for label in find_orphan_services(&service_dirs(), &state.tunnels, &config_dir) {
            out.push((String::new(), Finding::OrphanService { label }));
        }
    }

    for (account, tunnel) in stale_reservations(state, now_secs()) {
        out.push((account, Finding::StaleReservation { tunnel }));
    }

    out.extend(run_record_findings(list_ephemeral()));
    out.extend(unreadable_record_findings(
        crate::ephemeral::unreadable_records().unwrap_or_default(),
    ));

    for acct in accounts {
        out.extend(
            account_findings(cfg, state, acct)
                .await
                .into_iter()
                .map(|f| (acct.name.clone(), f)),
        );
    }
    out
}

/// Reservations old enough that the `expose` which made them is not coming
/// back, as (account, tunnel).
fn stale_reservations(state: &TunnelState, now: u64) -> Vec<(String, String)> {
    state
        .reservations
        .iter()
        .filter(|r| r.is_stale(now))
        .map(|r| (r.tunnel.account_name.clone(), r.tunnel.name.clone()))
        .collect()
}

/// The saved tunnels plus the ones an `expose` is still building. Both own
/// their relay resources: the route exists before the record is committed, so
/// without the reservations `doctor` would call a route in progress an orphan.
fn owners(state: &TunnelState) -> Vec<PersistentTunnel> {
    state
        .tunnels
        .iter()
        .chain(state.reservations.iter().map(|r| &r.tunnel))
        .cloned()
        .collect()
}

/// The StaleState removal, decided against the state as it is now. The scan saw
/// a record with no service, but `add` writes the record before it installs the
/// service, so by the time the fix runs the service may exist. Records carry no
/// creation time, so this re-check is the whole guard.
fn remove_stale_record(
    state: &mut TunnelState,
    account: &str,
    tunnel: &str,
    installed: bool,
    stopped: bool,
) -> Result<()> {
    if installed || !stopped {
        anyhow::bail!("a tunnel claimed it since the scan");
    }
    state.remove_for_account(tunnel, account);
    Ok(())
}

// The same advice `run` gives, and for a credential file the same `; gcloud
// said:` reason, so doctor is never the vaguer of the two
fn gcloud_auth_finding(acct: &Account, interactive: bool, err: &anyhow::Error) -> Finding {
    let mut advice = crate::failure::Failure::of(err)
        .unwrap_or(crate::failure::Failure::LoginExpired)
        .advice(acct, interactive);
    if acct.credential_file.is_some()
        && let Some(reason) = gcloud::gcloud_reason(&format!("{err:#}"))
    {
        advice.push_str(&format!("; gcloud said: {reason}"));
    }
    Finding::GcloudAuth {
        account: acct.name.clone(),
        credential_file: acct
            .credential_file
            .as_ref()
            .map(|p| p.display().to_string()),
        advice,
    }
}

// An Err is the one finding for the account; a list that is merely empty is
// still a list, and every tunnel is judged against it
async fn read_firewalls(
    client: &GcpClient,
    acct: &Account,
) -> std::result::Result<Vec<compute::Firewall>, Finding> {
    compute::list_firewalls(client, &acct.project)
        .await
        .map_err(|e| Finding::FirewallUnread {
            account: acct.name.clone(),
            reason: e
                .root_cause()
                .to_string()
                .lines()
                .next()
                .unwrap_or_default()
                .to_string(),
        })
}

fn firewall_finding(
    acct: &Account,
    tunnel: &str,
    rules: &std::result::Result<Vec<compute::Firewall>, Finding>,
    network: &str,
    tags: &[String],
    port: u16,
) -> Option<Finding> {
    let rules = rules.as_ref().ok()?;
    if compute::firewall_allows_iap(rules, network, tags, port) {
        return None;
    }
    Some(Finding::FirewallMissing {
        tunnel: tunnel.to_string(),
        command: firewall_fix_command(acct, network, port),
    })
}

async fn account_findings(_cfg: &Config, state: &TunnelState, acct: &Account) -> Vec<Finding> {
    let mut findings = Vec::new();
    let client = GcpClient::for_account(acct);

    // Before the token, because a tunnel out of descriptors is a local fact
    // and the expired credentials that often accompany it must not hide it
    for tunnel in state.tunnels_for_account(&acct.name) {
        let Ok(log_path) = tunnel.log_path() else {
            continue;
        };
        let log = crate::daemon::read_tail(&log_path, crate::daemon::TAIL_WINDOW);
        // Report only, and ahead of the token: an unreachable gcloud is the
        // very thing a mismatched proxy or CA causes
        let label = crate::daemon::platform_label(&acct.name, &tunnel.name);
        if let Some(installed) = crate::daemon::installed_service_text(&label) {
            findings.extend(service_env_findings(&tunnel.name, &installed, &|name| {
                std::env::var(name).ok()
            }));
        }
        findings.extend(numpy_warned(&tunnel.name, &log));
        // The lsof listing is only asked for once the log has earned it
        if !out_of_descriptors(&log) {
            continue;
        }
        let port = match &tunnel.spec {
            TunnelSpec::Access { local_port, .. } => *local_port,
            TunnelSpec::Expose { .. } => 0,
        };
        findings.extend(descriptors_exhausted(
            &tunnel.name,
            &log,
            &crate::probe::holders_for_port(port),
        ));
    }

    // Before the token probe, so a bad file is named even when the probe fails
    if let Some(file) = &acct.credential_file {
        findings.extend(credential_file_finding(&acct.name, file));
    }

    if let Err(e) = gcloud::print_access_token(acct).await {
        findings.push(gcloud_auth_finding(acct, gcloud::is_interactive(), &e));
        // Without a token nothing else can be checked against GCP
        return findings;
    }

    let tunnels = state.tunnels_for_account(&acct.name);
    let firewalls = read_firewalls(&client, acct).await;
    if let Err(unread) = &firewalls {
        findings.push(unread.clone());
    }

    for tunnel in &tunnels {
        let label = crate::daemon::platform_label(&acct.name, &tunnel.name);
        if crate::daemon::status(&label).await == crate::state::TunnelStatus::Stopped
            && !service_installed(&label)
        {
            findings.push(Finding::StaleState {
                tunnel: tunnel.name.clone(),
            });
        }

        // A tunnel the user set to start at login, or set not to, against what
        // the service manager will actually do at the next login
        let at_login = starts_at_login(&label);
        if at_login != tunnel.auto_start {
            findings.push(Finding::AutoStartDrift {
                tunnel: tunnel.name.clone(),
                record: tunnel.auto_start,
                installed: at_login,
            });
        }

        match &tunnel.spec {
            TunnelSpec::Access {
                target,
                remote_port,
                local_port,
            } => {
                if !local_port_is_free(*local_port)
                    && crate::daemon::status(&label).await != crate::state::TunnelStatus::Running
                {
                    findings.push(Finding::PortConflict {
                        tunnel: tunnel.name.clone(),
                        port: *local_port,
                    });
                }
                if let AccessTarget::Instance { instance, zone } = target {
                    match compute::get_instance(&client, &acct.project, zone, instance).await {
                        Ok(None) => findings.push(Finding::MissingInstance {
                            tunnel: tunnel.name.clone(),
                        }),
                        Ok(Some(found)) => {
                            let network = found.network.clone().unwrap_or_else(|| "default".into());
                            findings.extend(firewall_finding(
                                acct,
                                &tunnel.name,
                                &firewalls,
                                &network,
                                &found.tags,
                                *remote_port,
                            ));
                            if let Ok(false) =
                                iap::can_tunnel_instance(&client, &acct.project, zone, instance)
                                    .await
                            {
                                findings.push(Finding::IamMissing {
                                    tunnel: tunnel.name.clone(),
                                    role: TUNNEL_ROLE,
                                });
                            }
                        }
                        Err(_) => {}
                    }
                } else if let AccessTarget::DestGroup { region, group, .. } = target {
                    // Without this arm a destination-group tunnel got no IAM check
                    // at all, and a missing role looked healthy
                    if let Ok(false) =
                        iap::can_tunnel_dest_group(&client, &acct.project, region, group).await
                    {
                        findings.push(Finding::IamMissing {
                            tunnel: tunnel.name.clone(),
                            role: TUNNEL_ROLE,
                        });
                    }
                }
            }
            TunnelSpec::Expose { .. } => {
                if acct.expose.is_none() {
                    findings.push(Finding::RelayMissing {
                        account: acct.name.clone(),
                    });
                }
            }
        }
    }

    if let Some(expose) = &acct.expose {
        findings.extend(relay_findings(&client, acct, expose, &owners(state)).await);
    }

    findings
}

// On macOS the definition gtunnel loads and unloads lives in <config>/agents;
// LaunchAgents holds a copy only while auto-start is on, so asking it whether a
// service exists reported every stopped tunnel as stale state to be deleted.
#[cfg(target_os = "macos")]
fn service_installed(label: &str) -> bool {
    match crate::daemon::launchd::plist_path(label) {
        Ok(path) => path.exists(),
        Err(_) => true,
    }
}

#[cfg(not(target_os = "macos"))]
fn service_installed(label: &str) -> bool {
    let Some(home) = dirs::home_dir() else {
        return true;
    };
    home.join(".config/systemd/user").join(label).exists()
}

// Whether something will start this tunnel at login, which on macOS is the
// LaunchAgents copy and on Linux the systemd `enable` symlink
fn starts_at_login(label: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        crate::daemon::launchd::agent_path(label)
            .map(|p| p.exists())
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "macos"))]
    {
        dirs::home_dir()
            .map(|home| {
                home.join(".config/systemd/user/default.target.wants")
                    .join(label)
                    .exists()
            })
            .unwrap_or(false)
    }
}

// Past this the relay has missed a quarter of Debian's security updates
const RELAY_IMAGE_MAX_AGE_DAYS: u64 = 90;

// Days since `created` when that is past the limit. An unreadable timestamp
// is no finding: guessing would tell the person to rebuild a healthy relay.
fn relay_image_age_days(created: &str, now: std::time::SystemTime) -> Option<u64> {
    let created = crate::timefmt::parse_rfc3339(created).ok()?;
    let days = now.duration_since(created).ok()?.as_secs() / 86_400;
    (days > RELAY_IMAGE_MAX_AGE_DAYS).then_some(days)
}

// What `relay up` would rewrite, read without writing. A failed read is
// not a finding: the other checks already say when GCP cannot be reached.
async fn relay_drift(
    client: &GcpClient,
    acct: &Account,
    expose: &crate::config::ExposeConfig,
) -> Vec<Finding> {
    let names = Names::new(&acct.name);
    let mut findings = Vec::new();
    if let Ok(Some(vm)) =
        compute::get_instance(client, &acct.project, &expose.relay_zone, &names.relay_vm).await
    {
        if vm.startup_script() != Some(compute::RELAY_STARTUP_SCRIPT) {
            findings.push(Finding::RelayOutOfDate {
                account: acct.name.clone(),
                what: "startup script",
            });
        }
        if let Some(days) = vm
            .creation_timestamp
            .as_deref()
            .and_then(|t| relay_image_age_days(t, std::time::SystemTime::now()))
        {
            findings.push(Finding::RelayImageOld {
                account: acct.name.clone(),
                days,
            });
        }
    }
    if let Ok(Some(false)) =
        compute::health_check_is_current(client, &acct.project, &names.health_check).await
    {
        findings.push(Finding::RelayOutOfDate {
            account: acct.name.clone(),
            what: "health check",
        });
    }
    findings
}

async fn relay_findings(
    client: &GcpClient,
    acct: &Account,
    expose: &crate::config::ExposeConfig,
    owned: &[PersistentTunnel],
) -> Vec<Finding> {
    let names = Names::new(&acct.name);
    let mut findings = relay_drift(client, acct, expose).await;

    for domain in &expose.domains {
        if let Ok(state) = certmanager::certificate_state(
            client,
            &acct.project,
            &names.certificate(&domain.domain),
        )
        .await
            && state != "ACTIVE"
        {
            findings.push(Finding::CertNotActive {
                domain: domain.domain.clone(),
                state,
            });
        }
    }

    let Ok(Some(relay_ip)) =
        compute::get_global_address(client, &acct.project, &names.address).await
    else {
        return findings;
    };

    let (state_hostnames, mut state_names) = live_ownership(owned, &[], &acct.name);

    // Without the runs, a record one of them owns would read as an orphan, and
    // `--fix` would delete it; the machine-wide scan reports why nothing is checked
    let Ok(runs) = list_ephemeral() else {
        return findings;
    };
    let (ephemeral_hostnames, ephemeral_names) = ephemeral_ownership(&runs, &acct.name);
    let mut state_hostnames = state_hostnames;
    state_hostnames.extend(ephemeral_hostnames);
    state_names.extend(ephemeral_names);

    let mut records = Vec::new();
    for domain in &expose.domains {
        if let Ok(found) = dns::list_record_sets(client, &acct.project, &domain.managed_zone).await
        {
            records.extend(
                found
                    .into_iter()
                    .map(|record| (domain.managed_zone.clone(), record)),
            );
        }
    }
    let backends = compute::list_backend_services(client, &acct.project)
        .await
        .unwrap_or_default();
    let url_map = compute::get_url_map(client, &acct.project, &names.url_map)
        .await
        .ok()
        .flatten()
        .unwrap_or(UrlMap(serde_json::json!({})));
    let (named_ports, _) = compute::get_named_ports(
        client,
        &acct.project,
        &expose.relay_zone,
        &names.instance_group,
    )
    .await
    .unwrap_or_default();

    findings.extend(find_expose_orphans(
        &state_hostnames,
        &state_names,
        &relay_ip,
        &records,
        &backends,
        &url_map,
        &named_ports,
        &names,
    ));
    findings
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct FindingJson {
    pub account: String,
    pub description: String,
    pub fixable: bool,
}

#[allow(clippy::print_stdout, clippy::print_stderr)]
pub async fn cmd_doctor(
    account: Option<&str>,
    fix: bool,
    assume_yes: bool,
    all: bool,
    json: bool,
) -> Result<()> {
    let (config, acct) = resolve(account)?;
    let state = TunnelState::load()?;
    let accounts: Vec<&Account> = if all {
        config.accounts.iter().collect()
    } else {
        vec![config
            .accounts
            .iter()
            .find(|a| a.name == acct.name)
            .unwrap_or(&acct)]
    };

    let findings = run_doctor(&config, &state, &accounts).await;
    if json {
        let json_findings: Vec<FindingJson> = findings
            .iter()
            .map(|(account_name, finding)| FindingJson {
                account: account_name.clone(),
                description: finding.describe(),
                fixable: finding.fixable(),
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&json_findings)?);
        return Ok(());
    }

    if findings.is_empty() {
        println!("Nothing to report");
        return Ok(());
    }

    let mut current = None;
    for (account_name, finding) in &findings {
        if current.as_deref() != Some(account_name.as_str()) {
            if account_name.is_empty() {
                println!("gtunnel:");
            } else {
                println!("account {account_name}:");
            }
            current = Some(account_name.clone());
        }
        let marker = if finding.fixable() { "-" } else { "!" };
        println!("  {marker} {}", finding.describe());
    }

    if !fix {
        let fixable = findings.iter().filter(|(_, f)| f.fixable()).count();
        if fixable > 0 {
            println!("\n{fixable} of these can be fixed with `gtunnel doctor --fix`");
        }
        return Ok(());
    }

    let fixable: Vec<(String, Finding)> =
        findings.into_iter().filter(|(_, f)| f.fixable()).collect();
    if fixable.is_empty() {
        println!("\nNothing here is gtunnel's to remove");
        return Ok(());
    }
    if !confirm(
        &format!("\nRemove {} leftover(s)?", fixable.len()),
        assume_yes,
    )? {
        println!("Cancelled");
        return Ok(());
    }

    for (account_name, finding) in fixable {
        // Read per fix: each can await gcloud, and the file is only locked
        // for the one removal that writes it
        let state = TunnelState::load()?;
        match apply_fix(
            &config,
            &state,
            &account_name,
            &finding,
            &GcpClient::for_account,
        )
        .await
        {
            // Not every fix is a removal: auto-start drift is reconciled, not deleted
            Ok(()) => println!("  fixed: {}", finding.describe()),
            Err(e) => eprintln!("  failed: {} ({e:#})", finding.describe()),
        }
    }
    Ok(())
}

/// `client_for` is how a relay fix reaches GCP for an account:
/// `GcpClient::for_account`, or a fake server under test.
async fn apply_fix(
    config: &Config,
    state: &TunnelState,
    account_name: &str,
    finding: &Finding,
    client_for: &(dyn Fn(&Account) -> GcpClient + Sync),
) -> Result<()> {
    let acct = config.get_account(Some(account_name)).ok();
    // Re-read both owners: `gtunnel expose` writes tunnels.toml and `gtunnel
    // run` writes a record, and either can land between the scan and here
    // Refused when unreadable: an empty list would let a run's own record be
    // removed as unclaimed
    let runs = list_ephemeral()?;
    let (hostnames, tunnels) = live_ownership(&owners(state), &runs, account_name);
    if claimed_since_scan(finding, &hostnames, &tunnels, &Names::new(account_name)) {
        anyhow::bail!("a tunnel claimed it since the scan");
    }
    match finding {
        Finding::StaleState { tunnel } => {
            // The status is awaited here because the closure holds the lock and
            // cannot; the install check stays inside it
            let label = crate::daemon::platform_label(account_name, tunnel);
            let stopped =
                crate::daemon::status(&label).await == crate::state::TunnelStatus::Stopped;
            TunnelState::update(|state| {
                remove_stale_record(
                    state,
                    account_name,
                    tunnel,
                    service_installed(&label),
                    stopped,
                )
            })
        }
        // The age is judged again under the lock: the expose may have finished,
        // or a new one taken the name, since the scan
        Finding::StaleReservation { tunnel } => TunnelState::update(|state| {
            let still_stale = state.reservations.iter().any(|r| {
                r.tunnel.name == *tunnel
                    && r.tunnel.account_name == account_name
                    && r.is_stale(now_secs())
            });
            if !still_stale {
                anyhow::bail!("a tunnel claimed it since the scan");
            }
            state.release_reservation(tunnel, account_name);
            Ok(())
        }),
        // Re-checked against the record set just loaded: a tunnel added since the
        // scan may own this label, and uninstalling it would take that tunnel down
        Finding::OrphanService { label } => {
            let config_dir = crate::config::config_dir()?;
            if !find_orphan_services(&service_dirs(), &state.tunnels, &config_dir).contains(label) {
                anyhow::bail!("a tunnel claimed it since the scan");
            }
            // The launchd domain is shared by every config dir, so the plain
            // uninstall's boot-out by label could stop another config's job
            #[cfg(target_os = "macos")]
            return crate::daemon::launchd::uninstall_orphan(label, &config_dir).await;
            // The unit file passed the ownership rule above, and its path is
            // the only thing systemd keys it by
            #[cfg(not(target_os = "macos"))]
            crate::daemon::uninstall(label).await
        }
        // tunnels.toml is what the user edits, so the record is the truth the
        // service manager is brought back to
        Finding::AutoStartDrift { tunnel, .. } => {
            let t = state
                .find_for_account(tunnel, account_name)
                .ok_or_else(|| anyhow::anyhow!("Tunnel '{tunnel}' is gone"))?
                .clone();
            let spec = crate::daemon::service_spec(config, &t)?;
            crate::daemon::set_auto_start(&spec).await
        }
        Finding::DeadEphemeral { name } => {
            let path = crate::ephemeral::record_path(account_name, name)?;
            if path.exists() {
                std::fs::remove_file(path)?;
            }
            Ok(())
        }
        Finding::OrphanDns { zone, fqdn } => {
            let acct = acct.ok_or_else(|| anyhow::anyhow!("Account '{account_name}' not found"))?;
            let client = client_for(acct);
            dns::delete_record_set(&client, &acct.project, zone, fqdn, "A").await
        }
        Finding::OrphanBackend { name } => {
            let acct = acct.ok_or_else(|| anyhow::anyhow!("Account '{account_name}' not found"))?;
            let client = client_for(acct);
            if let Some(op) = compute::delete_backend_service(&client, &acct.project, name).await? {
                client.wait_operation(&op).await?;
            }
            Ok(())
        }
        Finding::OrphanHostRule { host } => {
            let acct = acct.ok_or_else(|| anyhow::anyhow!("Account '{account_name}' not found"))?;
            let client = client_for(acct);
            let names = Names::new(&acct.name);
            routes::retry_on_precondition(routes::fingerprint_attempts(), || async {
                let Some(map) =
                    compute::get_url_map(&client, &acct.project, &names.url_map).await?
                else {
                    return Ok(());
                };
                let updated = compute::without_host_rule(&map, host);
                if updated == map {
                    return Ok(());
                }
                let op = compute::update_url_map(&client, &acct.project, &names.url_map, &updated)
                    .await?;
                client.wait_operation(&op).await
            })
            .await
        }
        Finding::OrphanNamedPort { name } => {
            let acct = acct.ok_or_else(|| anyhow::anyhow!("Account '{account_name}' not found"))?;
            let expose = acct
                .expose
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Account '{account_name}' has no relay"))?;
            let client = client_for(acct);
            let names = Names::new(&acct.name);
            routes::retry_on_precondition(routes::fingerprint_attempts(), || async {
                let (ports, fingerprint) = compute::get_named_ports(
                    &client,
                    &acct.project,
                    &expose.relay_zone,
                    &names.instance_group,
                )
                .await?;
                if !ports.iter().any(|p| p.name == *name) {
                    return Ok(());
                }
                let kept = compute::remove_named_port(&ports, name);
                let op = compute::set_named_ports(
                    &client,
                    &acct.project,
                    &expose.relay_zone,
                    &names.instance_group,
                    &kept,
                    fingerprint.as_deref(),
                )
                .await?;
                client.wait_operation(&op).await
            })
            .await
        }
        // The binary that runs the watchdog is this one: a path baked from
        // `cargo run` or a moved binary would install a job that cannot start
        Finding::WatchdogMissing => {
            crate::daemon::install_watchdog(&crate::update::exe_path()?).await
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Account;
    use crate::ephemeral::EphemeralRecord;
    use crate::gcp::compute::{BackendService, NamedPort, UrlMap};
    use crate::gcp::dns::RecordSet;

    // Advice is pasted into a shell: a path is quoted when the shell would
    // change it, and left alone when it would not
    #[test]
    fn a_path_is_quoted_only_when_the_shell_would_change_it() {
        for plain in ["/home/me/key.json", "a-b_c+d=e:f@g%h,i.j", "relative/key"] {
            assert_eq!(shell_quote(plain), plain);
        }
        assert_eq!(shell_quote(""), "''", "an empty path is still one argument");
        assert_eq!(shell_quote("/with space/key"), "'/with space/key'");
        assert_eq!(shell_quote("a$b"), "'a$b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn only_a_gtunnel_service_unit_names_a_label() {
        assert_eq!(
            label_of_file("gtunnel-demo-db.service").as_deref(),
            Some("gtunnel-demo-db.service")
        );
        for other in [
            "other.service",
            "gtunnel-demo-db.timer",
            "gtunnel-demo-db",
            "demo-gtunnel-db.service",
        ] {
            assert_eq!(label_of_file(other), None, "{other}");
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn services_are_looked_for_in_the_users_systemd_directory() {
        let home = dirs::home_dir().expect("a home directory");
        assert_eq!(service_dirs(), [home.join(".config/systemd/user")]);
    }

    const RELAY_IP: &str = "34.1.2.3";

    fn account() -> Account {
        Account {
            name: "dev".to_string(),
            gcloud_configuration: "dev".to_string(),
            project: "proj-1".to_string(),
            default_zone: "europe-west1-b".to_string(),
            impersonate_service_account: None,
            credential_file: None,
            expose: None,
        }
    }

    fn record(name: &str, ip: &str) -> (String, RecordSet) {
        (
            "example".to_string(),
            RecordSet {
                name: format!("{name}.dev.example.com."),
                rtype: "A".to_string(),
                ttl: 60,
                rrdatas: vec![ip.to_string()],
            },
        )
    }

    fn backend(name: &str) -> BackendService {
        owned_backend(name, Some("gtunnel:dev"))
    }

    fn owned_backend(name: &str, description: Option<&str>) -> BackendService {
        BackendService {
            name: name.to_string(),
            port_name: Some("gt-x".to_string()),
            iap_enabled: false,
            description: description.map(|d| d.to_string()),
            timeout_sec: None,
            draining_timeout_sec: None,
        }
    }

    fn expose_record(name: &str, hostname: &str, alive: bool) -> (EphemeralRecord, bool) {
        (
            EphemeralRecord {
                name: name.to_string(),
                account_name: "dev".to_string(),
                pid: 1234,
                spec: TunnelSpec::Expose {
                    local_target: "localhost:3000".to_string(),
                    domain: "dev.example.com".to_string(),
                    hostname: hostname.to_string(),
                    relay_port: 30001,
                    private: false,
                },
                started_at: 0,
                ttl_secs: None,
                pid_start: None,
                owner_pid: None,
                owner_start: None,
            },
            alive,
        )
    }

    #[test]
    fn a_running_ephemeral_tunnel_owns_its_route() {
        let records = vec![
            expose_record("gt-live", "gt-live.dev.example.com", true),
            expose_record("gt-dead", "gt-dead.dev.example.com", false),
        ];
        let (hostnames, names) = ephemeral_ownership(&records, "dev");
        assert_eq!(
            hostnames,
            ["gt-live.dev.example.com".to_string()]
                .into_iter()
                .collect::<HashSet<String>>()
        );
        assert_eq!(
            names,
            ["gt-live".to_string()]
                .into_iter()
                .collect::<HashSet<String>>()
        );
        // Another account's running tunnel is not this account's to keep or remove
        assert!(ephemeral_ownership(&records, "prod").0.is_empty());
    }

    #[test]
    fn a_route_claimed_between_the_scan_and_the_fix_is_not_removed() {
        let names = Names::new("dev");
        let records = vec![expose_record("gt-live", "gt-live.dev.example.com", true)];
        let (hostnames, tunnels) = live_ownership(&[], &records, "dev");
        let claimed = |f: &Finding| claimed_since_scan(f, &hostnames, &tunnels, &names);

        assert!(claimed(&Finding::OrphanDns {
            zone: "example".to_string(),
            fqdn: "gt-live.dev.example.com.".to_string(),
        }));
        assert!(claimed(&Finding::OrphanHostRule {
            host: "gt-live.dev.example.com".to_string(),
        }));
        assert!(claimed(&Finding::OrphanBackend {
            name: "gt-dev-gt-live".to_string(),
        }));
        assert!(claimed(&Finding::OrphanNamedPort {
            name: "gt-gt-live".to_string(),
        }));
        assert!(!claimed(&Finding::OrphanBackend {
            name: "gt-dev-old".to_string(),
        }));
    }

    #[test]
    fn a_backend_gtunnel_did_not_create_is_never_an_orphan() {
        let names = Names::new("dev");
        let backends = vec![
            // Another account whose name starts with this one's
            owned_backend("gt-dev-api-web", Some("gtunnel:dev-api")),
            // Someone else's backend that happens to match the naming scheme
            owned_backend("gt-dev-handmade", None),
            owned_backend("gt-dev-old", Some("gtunnel:dev")),
        ];
        let findings = find_expose_orphans(
            &HashSet::new(),
            &HashSet::new(),
            RELAY_IP,
            &[],
            &backends,
            &url_map(&[]),
            &[],
            &names,
        );
        assert_eq!(
            findings,
            vec![Finding::OrphanBackend {
                name: "gt-dev-old".to_string()
            }]
        );
    }

    fn url_map(hosts: &[&str]) -> UrlMap {
        let mut map = UrlMap(serde_json::json!({"name": "gt-dev-urlmap"}));
        for host in hosts {
            map = crate::gcp::compute::with_host_rule(&map, host, "projects/p/x");
        }
        map
    }

    #[test]
    fn expose_orphans_are_exactly_the_resources_state_does_not_know() {
        let names = Names::new("dev");
        let state_hostnames: HashSet<String> =
            ["api.dev.example.com".to_string()].into_iter().collect();
        let state_names: HashSet<String> = ["api".to_string()].into_iter().collect();
        let records = vec![
            record("api", RELAY_IP),
            record("old", RELAY_IP),
            // Another service's record, pointing somewhere else entirely
            record("www", "203.0.113.9"),
        ];
        let backends = vec![
            backend("gt-dev-api"),
            backend("gt-dev-old"),
            backend("gt-dev-default"),
        ];
        let map = url_map(&["api.dev.example.com"]);
        let ports = vec![
            NamedPort {
                name: "gt-api".to_string(),
                port: 30001,
            },
            NamedPort {
                name: "gt-default".to_string(),
                port: 30999,
            },
        ];

        let findings = find_expose_orphans(
            &state_hostnames,
            &state_names,
            RELAY_IP,
            &records,
            &backends,
            &map,
            &ports,
            &names,
        );

        assert_eq!(findings.len(), 2, "{findings:?}");
        assert!(findings.iter().any(
            |f| matches!(f, Finding::OrphanDns { fqdn, .. } if fqdn == "old.dev.example.com.")
        ));
        assert!(findings
            .iter()
            .any(|f| matches!(f, Finding::OrphanBackend { name } if name == "gt-dev-old")));
    }

    // Cloud DNS records carry no description, so pointing at the relay IP was
    // the whole test and `doctor --fix` deleted a record someone made by hand
    #[test]
    fn a_hand_made_record_pointing_at_the_relay_is_reported_but_not_deletable() {
        let names = Names::new("dev");
        let findings = find_expose_orphans(
            &HashSet::new(),
            &HashSet::new(),
            RELAY_IP,
            &[record("legacy", RELAY_IP)],
            &[],
            &url_map(&[]),
            &[],
            &names,
        );
        assert_eq!(
            findings,
            vec![Finding::UnknownDns {
                zone: "example".to_string(),
                fqdn: "legacy.dev.example.com.".to_string(),
            }]
        );
        assert!(!findings[0].fixable());
    }

    // The fix pass runs after a prompt, so `gtunnel expose` can claim a route
    // between the scan and the delete just as `gtunnel run` can
    #[test]
    fn a_managed_tunnel_added_between_the_scan_and_the_fix_keeps_its_route() {
        let names = Names::new("dev");
        let hostnames: HashSet<String> = ["api.dev.example.com".to_string()].into_iter().collect();
        let tunnels: HashSet<String> = ["api".to_string()].into_iter().collect();

        assert!(claimed_since_scan(
            &Finding::OrphanBackend {
                name: "gt-dev-api".to_string()
            },
            &hostnames,
            &tunnels,
            &names
        ));
        assert!(claimed_since_scan(
            &Finding::OrphanDns {
                zone: "example".to_string(),
                fqdn: "api.dev.example.com.".to_string(),
            },
            &hostnames,
            &tunnels,
            &names
        ));
        assert!(!claimed_since_scan(
            &Finding::OrphanBackend {
                name: "gt-dev-gone".to_string()
            },
            &hostnames,
            &tunnels,
            &names
        ));
    }

    #[test]
    fn an_orphan_host_rule_and_named_port_are_reported() {
        let names = Names::new("dev");
        let findings = find_expose_orphans(
            &HashSet::new(),
            &HashSet::new(),
            RELAY_IP,
            &[],
            &[],
            &url_map(&["gone.dev.example.com"]),
            &[NamedPort {
                name: "gt-gone".to_string(),
                port: 30002,
            }],
            &names,
        );
        assert!(findings.iter().any(
            |f| matches!(f, Finding::OrphanHostRule { host } if host == "gone.dev.example.com")
        ));
        assert!(findings
            .iter()
            .any(|f| matches!(f, Finding::OrphanNamedPort { name } if name == "gt-gone")));
    }

    #[test]
    fn the_firewall_fix_command_is_exact() {
        assert_eq!(
            firewall_fix_command(&account(), "default", 5432),
            "gcloud compute firewall-rules create gt-allow-iap-5432 --project=proj-1 \
             --network=default --direction=INGRESS --allow=tcp:5432 \
             --source-ranges=35.235.240.0/20"
        );
    }

    // doctor reported "Nothing to report" while four tunnels were set to start at
    // login, because it never compared the record against what launchd holds
    #[test]
    fn auto_start_drift_describes_both_sides() {
        let on_disk = Finding::AutoStartDrift {
            tunnel: "k8s-dev".to_string(),
            record: false,
            installed: true,
        };
        let text = on_disk.describe();
        assert!(text.contains("k8s-dev"), "{text}");
        assert!(text.contains("login"), "{text}");
        assert!(on_disk.fixable());

        let other_way = Finding::AutoStartDrift {
            tunnel: "k8s-dev".to_string(),
            record: true,
            installed: false,
        }
        .describe();
        assert!(other_way.contains("k8s-dev"), "{other_way}");
        assert_ne!(other_way, text, "the two directions must not read alike");
    }

    // The canonical definition moved to <config>/agents when auto-start stopped
    // meaning "loaded": looking in LaunchAgents reported every stopped tunnel
    // with auto-start off as stale, and the fix for stale is to delete it
    #[cfg(target_os = "macos")]
    #[test]
    fn an_installed_service_is_found_by_its_own_definition_not_the_login_copy() {
        let _temp = crate::config::testing::TempConfigDir::new();
        let label = "com.gtunnel.test.doctor-installed";
        assert!(!service_installed(label), "nothing is installed yet");

        let path = crate::daemon::launchd::plist_path(label).expect("path");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, "<plist/>").expect("write");
        assert!(
            service_installed(label),
            "a definition in {} is an installed service",
            path.display()
        );
    }

    fn saved_expose(account: &str, name: &str, port: u16) -> PersistentTunnel {
        PersistentTunnel {
            spec: TunnelSpec::Expose {
                local_target: "3000".to_string(),
                domain: "example.com".to_string(),
                hostname: format!("{name}.example.com"),
                relay_port: port,
                private: false,
            },
            name: name.to_string(),
            account_name: account.to_string(),
            auto_start: false,
        }
    }

    fn state_with_record(account: &str, name: &str) -> TunnelState {
        let mut state = TunnelState::default();
        state
            .add(saved_expose(account, name, 30001))
            .expect("fixture adds");
        state
    }

    // `add` writes the record and then installs the service, so a scan that
    // ran between the two named a tunnel that is not stale
    #[test]
    fn a_stale_state_fix_for_a_tunnel_whose_service_now_exists_removes_nothing() {
        let mut state = state_with_record("dev", "web");
        let err = remove_stale_record(&mut state, "dev", "web", true, true).unwrap_err();
        assert!(
            err.to_string().contains("claimed it since the scan"),
            "{err}"
        );
        assert!(state.find_for_account("web", "dev").is_some());
    }

    #[test]
    fn a_stale_state_fix_for_a_tunnel_that_is_now_running_removes_nothing() {
        let mut state = state_with_record("dev", "web");
        assert!(remove_stale_record(&mut state, "dev", "web", false, false).is_err());
        assert!(state.find_for_account("web", "dev").is_some());
    }

    #[test]
    fn a_stale_state_fix_removes_a_record_that_is_still_stale() {
        let mut state = state_with_record("dev", "web");
        remove_stale_record(&mut state, "dev", "web", false, true).expect("removed");
        assert!(state.tunnels.is_empty());
    }

    #[test]
    fn only_a_reservation_past_the_window_is_stale_and_it_is_fixable() {
        let mut state = TunnelState::default();
        for name in ["old", "new"] {
            let at = if name == "old" { 1_000 } else { 5_000 };
            state
                .reserve_relay_port(name, "dev", &HashSet::new(), at, |p| {
                    saved_expose("dev", name, p)
                })
                .expect("reserved");
        }
        let now = 1_000 + crate::state::RESERVATION_STALE_SECS + 1;
        assert_eq!(
            stale_reservations(&state, now),
            vec![("dev".to_string(), "old".to_string())]
        );
        assert!(Finding::StaleReservation {
            tunnel: "old".to_string()
        }
        .fixable());
    }

    // The route exists before the record is committed; counting only saved
    // tunnels would make doctor delete a route that is being built
    #[test]
    fn a_route_being_built_is_owned_by_its_reservation() {
        let mut state = TunnelState::default();
        state
            .reserve_relay_port("web", "dev", &HashSet::new(), 0, |p| {
                saved_expose("dev", "web", p)
            })
            .expect("reserved");
        let (hostnames, names) = live_ownership(&owners(&state), &[], "dev");
        assert!(hostnames.contains("web.example.com"));
        assert!(names.contains("web"));
    }

    // What gtunnel created, it may remove; what it only found, it explains
    #[test]
    fn an_unreadable_run_directory_is_a_finding_not_an_empty_list() {
        let found = run_record_findings(Err(anyhow::anyhow!("Permission denied")));
        assert_eq!(found.len(), 1);
        let (account, finding) = &found[0];
        assert_eq!(account, "", "machine-wide, like the watchdog");
        assert!(matches!(finding, Finding::RunDirUnreadable { .. }));
        assert!(!finding.fixable());
        assert!(finding.describe().contains("Permission denied"));
        // A readable one with nothing dead says nothing
        assert!(run_record_findings(Ok(Vec::new())).is_empty());
    }

    #[test]
    fn an_unreadable_run_record_is_a_report_only_finding_for_its_account() {
        let found = unreadable_record_findings(vec![crate::ephemeral::UnreadableRecord {
            file: "dev-mesh.json".to_string(),
            reason: "unknown variant".to_string(),
            account: Some("dev".to_string()),
            local_port: Some(15999),
            relay_port: None,
        }]);
        assert_eq!(found.len(), 1);
        let (account, finding) = &found[0];
        assert_eq!(account, "dev");
        assert!(!finding.fixable(), "deleting it would free a held port");
        assert!(finding.describe().contains("dev-mesh.json"));
        assert!(unreadable_record_findings(Vec::new()).is_empty());
    }

    fn wiremock_client(server: &wiremock::MockServer) -> GcpClient {
        GcpClient::new(
            crate::gcp::client::TokenSource::Static("tok".to_string()),
            crate::gcp::client::Endpoints::single(&server.uri()),
        )
    }

    async fn serve_firewalls(response: wiremock::ResponseTemplate) -> wiremock::MockServer {
        use wiremock::matchers::{method, path};
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/projects/proj-1/global/firewalls"))
            .respond_with(response)
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn a_firewall_list_that_is_refused_is_one_skipped_finding_and_no_missing_rule() {
        let server = serve_firewalls(
            wiremock::ResponseTemplate::new(403).set_body_string("compute.firewalls.list denied"),
        )
        .await;
        let acct = account();

        let rules = read_firewalls(&wiremock_client(&server), &acct).await;
        let unread = rules.as_ref().expect_err("a 403 is not an empty list");
        assert!(matches!(unread, Finding::FirewallUnread { account, .. } if account == "dev"));
        let text = unread.describe();
        assert!(text.contains("could not read firewall rules"), "{text}");
        assert!(text.contains("403"), "{text}");
        assert!(text.contains("check was skipped"), "{text}");

        let judged = firewall_finding(&acct, "k8s", &rules, "default", &[], 443);
        assert_eq!(judged, None);
    }

    #[tokio::test]
    async fn a_firewall_list_that_is_empty_still_reports_a_missing_rule_per_tunnel() {
        let server = serve_firewalls(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})),
        )
        .await;
        let acct = account();

        let rules = read_firewalls(&wiremock_client(&server), &acct).await;
        assert!(rules.is_ok());
        let judged = firewall_finding(&acct, "k8s", &rules, "default", &[], 443);
        assert!(matches!(
            judged,
            Some(Finding::FirewallMissing { ref tunnel, .. }) if tunnel == "k8s"
        ));
    }

    #[test]
    fn an_unread_firewall_finding_is_not_fixable() {
        assert!(!Finding::FirewallUnread {
            account: "dev".to_string(),
            reason: "403".to_string()
        }
        .fixable());
    }

    #[test]
    fn only_gtunnels_own_leftovers_are_fixable() {
        assert!(Finding::StaleState {
            tunnel: "db".to_string()
        }
        .fixable());
        assert!(Finding::DeadEphemeral {
            name: "gt-abc123".to_string()
        }
        .fixable());
        assert!(Finding::OrphanDns {
            zone: "example".to_string(),
            fqdn: "old.dev.example.com.".to_string()
        }
        .fixable());
        assert!(!Finding::FirewallMissing {
            tunnel: "db".to_string(),
            command: "gcloud ...".to_string()
        }
        .fixable());
        assert!(!Finding::IamMissing {
            tunnel: "db".to_string(),
            role: "roles/iap.tunnelResourceAccessor"
        }
        .fixable());
        assert!(!Finding::GcloudMissing.fixable());
    }

    fn write_credential(dir: &std::path::Path, body: &str, mode: u32) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("ci-key.json");
        std::fs::write(&path, body).expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("chmod");
        path
    }

    fn problem_of(path: &std::path::Path) -> Option<CredentialFileProblem> {
        match credential_file_finding("ci", path) {
            Some(Finding::CredentialFile { problem, .. }) => Some(problem),
            Some(other) => panic!("unexpected finding {other:?}"),
            None => None,
        }
    }

    #[test]
    fn a_relative_credential_file_is_named_and_says_how_to_fix_it() {
        for path in ["~/ci-key.json", "ci-key.json"] {
            let finding = credential_file_finding("ci", std::path::Path::new(path)).expect("found");
            assert_eq!(
                problem_of(std::path::Path::new(path)),
                Some(CredentialFileProblem::NotAbsolute),
                "{path}"
            );
            let text = finding.describe();
            assert!(text.contains("'ci'") && text.contains(path), "{text}");
            assert!(text.contains("absolute"), "{text}");
            assert!(text.contains("account edit ci --credential-file"), "{text}");
        }
    }

    #[test]
    fn a_missing_credential_file_is_named() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            problem_of(&dir.path().join("absent.json")),
            Some(CredentialFileProblem::Missing)
        );
    }

    #[test]
    fn a_credential_file_that_is_not_json_is_named() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_credential(dir.path(), "not json", 0o600);
        assert_eq!(problem_of(&path), Some(CredentialFileProblem::NotJson));
    }

    #[test]
    fn a_credential_file_of_a_type_gcloud_will_not_take_here_is_named() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_credential(dir.path(), r#"{"type":"authorized_user"}"#, 0o600);
        assert_eq!(
            problem_of(&path),
            Some(CredentialFileProblem::UnknownType(
                "authorized_user".to_string()
            ))
        );
    }

    #[test]
    fn a_service_account_key_readable_by_others_is_flagged() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_credential(dir.path(), r#"{"type":"service_account"}"#, 0o644);
        assert_eq!(
            problem_of(&path),
            Some(CredentialFileProblem::ReadableByOthers)
        );
    }

    #[test]
    fn the_chmod_advice_pastes_as_one_argument_when_the_path_has_a_space() {
        let text = Finding::CredentialFile {
            account: "ci".to_string(),
            path: "/secrets/my keys/ci-key.json".to_string(),
            problem: CredentialFileProblem::ReadableByOthers,
        }
        .describe();
        assert!(
            text.contains("chmod 600 '/secrets/my keys/ci-key.json'"),
            "{text}"
        );
    }

    #[test]
    fn the_chmod_advice_escapes_a_single_quote_in_the_path() {
        let text = Finding::CredentialFile {
            account: "ci".to_string(),
            path: "/secrets/it's.json".to_string(),
            problem: CredentialFileProblem::ReadableByOthers,
        }
        .describe();
        assert!(
            text.contains(r"chmod 600 '/secrets/it'\''s.json'"),
            "{text}"
        );
    }

    #[test]
    fn a_private_service_account_key_gives_no_finding() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_credential(dir.path(), r#"{"type":"service_account"}"#, 0o600);
        assert_eq!(problem_of(&path), None);
    }

    #[test]
    fn a_workload_identity_file_is_not_a_secret_so_its_mode_is_not_flagged() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_credential(dir.path(), r#"{"type":"external_account"}"#, 0o644);
        assert_eq!(problem_of(&path), None);
    }

    #[test]
    fn the_finding_never_prints_the_files_content() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_credential(
            dir.path(),
            r#"{"type":"authorized_user","private_key":"SECRET-MARKER"}"#,
            0o600,
        );
        let text = credential_file_finding("ci", &path)
            .expect("finding")
            .describe();
        assert!(!text.contains("SECRET-MARKER"), "{text}");
    }

    #[test]
    fn the_auth_finding_names_the_configuration_the_account_runs_on() {
        let mut acct = account();
        acct.gcloud_configuration = "work".to_string();
        let err = anyhow::anyhow!("probe failed: ERROR: no credentials");
        let text = gcloud_auth_finding(&acct, true, &err).describe();
        assert!(text.contains("--configuration=work"), "{text}");
    }

    #[test]
    fn the_auth_finding_does_not_send_a_runner_to_a_browser() {
        let err = anyhow::anyhow!("probe failed: ERROR: no credentials");
        let text = gcloud_auth_finding(&account(), false, &err).describe();
        assert!(text.contains("No terminal to log in from"), "{text}");
    }

    #[test]
    fn a_credential_file_failure_keeps_gcloud_s_own_reason() {
        let mut acct = account();
        acct.credential_file = Some("/secrets/ci-key.json".into());
        let err = anyhow::anyhow!(
            "Could not get a gcloud access token: gcloud auth print-access-token failed: \n\
             INFO: Using file\nERROR: missing token_uri in the key"
        );
        let text = gcloud_auth_finding(&acct, false, &err).describe();
        assert!(text.contains("/secrets/ci-key.json"), "{text}");
        assert!(
            text.contains("; gcloud said: ERROR: missing token_uri in the key"),
            "{text}"
        );
    }

    #[test]
    fn every_finding_describes_itself_without_panicking() {
        let findings = vec![
            Finding::GcloudMissing,
            Finding::GcloudAuth {
                account: "dev".to_string(),
                credential_file: None,
                advice: "Run `gcloud auth login --configuration=dev` and try again".to_string(),
            },
            Finding::GcloudAuth {
                account: "ci".to_string(),
                credential_file: Some("/secrets/ci-key.json".to_string()),
                advice: "The credential file gave no token".to_string(),
            },
            Finding::CredentialFile {
                account: "ci".to_string(),
                path: "/secrets/ci-key.json".to_string(),
                problem: CredentialFileProblem::UnknownType("authorized_user".to_string()),
            },
            Finding::NumpyMissing {
                writable: false,
                site_packages: true,
            },
            Finding::NumpyWarned {
                tunnel: "db".to_string(),
            },
            Finding::StaleState {
                tunnel: "db".to_string(),
            },
            Finding::StaleReservation {
                tunnel: "web".to_string(),
            },
            Finding::MissingInstance {
                tunnel: "db".to_string(),
            },
            Finding::PortConflict {
                tunnel: "db".to_string(),
                port: 15432,
            },
            Finding::RelayMissing {
                account: "dev".to_string(),
            },
            Finding::RelayOutOfDate {
                account: "dev".to_string(),
                what: "health check",
            },
            Finding::RelayImageOld {
                account: "dev".to_string(),
                days: 120,
            },
            Finding::CertNotActive {
                domain: "dev.example.com".to_string(),
                state: "PROVISIONING".to_string(),
            },
        ];
        for finding in findings {
            assert!(!finding.describe().is_empty());
        }
    }
    // The hint `Too many open files` leaves in the log sends the person to
    // `gtunnel doctor`, so doctor has to be able to answer. Who is holding the
    // connections is a local fact: no account, no token, no GCP
    #[test]
    fn doctor_names_whoever_is_holding_a_wedged_tunnels_connections() {
        let holders = [Holder {
            pid: 4471,
            command: "my-client".to_string(),
            count: 3804,
        }];
        assert_eq!(
            descriptors_exhausted("k8s", "debug1: nothing wrong here", &holders),
            None
        );

        let text = descriptors_exhausted("k8s", "accept: Too many open files", &holders)
            .expect("a finding")
            .describe();
        assert!(text.contains("my-client"), "{text}");
        assert!(text.contains("4471"), "{text}");
        assert!(text.contains("3804"), "{text}");

        // Without lsof there is no holder to name, and naming nobody beats
        // naming the wrong process
        let unknown = descriptors_exhausted("k8s", "accept: Too many open files", &[])
            .expect("a finding")
            .describe();
        assert!(unknown.contains("k8s"), "{unknown}");
        assert!(!unknown.contains("my-client"), "{unknown}");
    }

    // gcloud prints this once per tunnel start, ahead of the first connection,
    // as a WARNING block that spans two lines
    const NUMPY_WARNING_LOG: &str = "Testing if tunnel connection works.\n\
        WARNING: \n\
        To increase the performance of the tunnel, consider installing NumPy. For instructions,\n\
        please see https://cloud.google.com/iap/docs/using-tcp-forwarding#increasing_the_tcp_upload_bandwidth\n\
        Listening on port [15432].\n";

    #[test]
    fn doctor_reports_a_tunnel_whose_log_carries_gclouds_numpy_warning() {
        assert_eq!(
            numpy_warned("k8s", "Listening on port [15432].\n"),
            None,
            "an ordinary log is not a finding"
        );
        let finding = numpy_warned("k8s", NUMPY_WARNING_LOG).expect("a finding");
        assert_eq!(
            finding,
            Finding::NumpyWarned {
                tunnel: "k8s".to_string()
            }
        );
        let text = finding.describe();
        assert!(text.contains("'k8s'"), "{text}");
        assert!(text.contains("-m pip install --user numpy"), "{text}");
        assert!(text.contains("CLOUDSDK_PYTHON_SITEPACKAGES=1"), "{text}");
        assert!(text.contains("gtunnel restart k8s"), "{text}");
        assert!(!finding.fixable());
    }

    #[test]
    fn the_numpy_log_hint_and_the_doctor_finding_read_the_same_line() {
        let hint = crate::tunnel::diagnose_log_line(
            "WARNING: To increase the performance of the tunnel, consider installing NumPy. For instructions,",
            false,
        )
        .expect("a hint");
        assert!(hint.contains("gtunnel doctor"), "{hint}");
        assert!(NUMPY_WARNING_LOG.contains(crate::failure::NUMPY_WARNING));
    }

    #[test]
    fn doctor_names_an_account_whose_name_is_now_reserved() {
        let mut cfg = Config::default();
        for name in ["run", "run-eu", "runner", "dev"] {
            let mut a = account();
            a.name = name.to_string();
            // Pushed directly: add_account would refuse the reserved ones
            cfg.accounts.push(a);
        }
        assert_eq!(reserved_accounts(&cfg), vec!["run", "run-eu"]);
        let finding = Finding::ReservedAccountName {
            account: "run".to_string(),
        };
        assert!(!finding.fixable());
        assert!(finding.describe().contains("Rename the account"));
    }

    // The watchdog is what turns the breaker into something that acts while
    // nobody is watching, so doctor has to say when it is absent. It is a
    // decision about two facts, and taking them as arguments is what makes it
    // testable: asking launchd for real would make this a test of the machine
    #[test]
    fn doctor_reports_the_watchdog_as_not_installed_when_it_is_not() {
        assert_eq!(watchdog_finding(false, 2), Some(Finding::WatchdogMissing));
        assert_eq!(watchdog_finding(true, 2), None);
        // No tunnels, nothing to watch: an install with nothing in it yet is
        // not a machine missing its watchdog
        assert_eq!(watchdog_finding(false, 0), None);
    }

    // One watchdog serves the whole machine, and since it carries
    // GTUNNEL_CONFIG_DIR it watches the directory it was installed from. A
    // definition in each format, so the plist and the unit are both read
    #[test]
    fn doctor_reports_a_watchdog_that_watches_another_config_dir() {
        let plist = |dir: &str| {
            format!(
                "<dict>\n<key>EnvironmentVariables</key>\n<dict>\n\
                 <key>PATH</key>\n<string>/usr/bin</string>\n\
                 <key>GTUNNEL_CONFIG_DIR</key>\n<string>{dir}</string>\n</dict>\n</dict>\n"
            )
        };
        let unit = |dir: &str| {
            format!(
                "[Service]\nEnvironment=PATH=/usr/bin\nEnvironment=GTUNNEL_CONFIG_DIR={dir}\n\
                 \n[Timer]\nOnUnitActiveSec=60\n"
            )
        };
        let default = std::path::Path::new("/home/you/.gtunnel");
        let current = std::path::Path::new("/home/you/.gtunnel");
        let other = "/tmp/cfgdemo";
        for installed in [plist(other), unit(other)] {
            let finding = watchdog_dir_finding(&installed, current, default);
            assert_eq!(
                finding,
                Some(Finding::WatchdogConfigDir {
                    watched: other.to_string(),
                    current: current.display().to_string(),
                }),
                "{installed}"
            );
            let text = finding.unwrap().describe();
            assert!(
                text.contains(other)
                    && text.contains("/home/you/.gtunnel")
                    && text.contains("gtunnel watch install"),
                "{text}"
            );
            // Directories only: no other value of the definition is printed
            assert!(!text.contains("/usr/bin"), "{text}");
        }
    }

    // install_watchdog writes a copy into the agents/ of the directory it ran
    // from, so the copy under this shell's directory always agrees with it.
    // The definition that tells the directories apart is the home-keyed one,
    // the same for every directory. Only the path is asked: nothing is read
    #[cfg(target_os = "macos")]
    #[test]
    fn doctor_reads_the_watchdog_definition_outside_the_config_dir() {
        let temp = crate::config::testing::TempConfigDir::new();
        let path = watchdog_definition_path().unwrap();
        assert!(!path.starts_with(temp.path()), "{}", path.display());
    }

    #[test]
    fn a_symlinked_spelling_of_this_config_dir_is_not_reported() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("cfg");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let installed = format!(
            "<key>GTUNNEL_CONFIG_DIR</key>\n<string>{}</string>\n",
            link.display()
        );
        let default = std::path::Path::new("/home/you/.gtunnel");
        assert_eq!(watchdog_dir_finding(&installed, &real, default), None);
    }

    #[test]
    fn a_watchdog_is_reported_only_when_its_directory_differs_from_this_one() {
        let default = std::path::Path::new("/home/you/.gtunnel");
        let throwaway = std::path::Path::new("/tmp/cfgdemo");
        let with_dir = "<key>GTUNNEL_CONFIG_DIR</key>\n<string>/tmp/cfgdemo</string>\n";
        let without = "<key>PATH</key>\n<string>/usr/bin</string>\n";
        let cases: [(&str, &str, &std::path::Path, bool); 4] = [
            ("same directory", with_dir, throwaway, false),
            ("no value, default directory", without, default, false),
            ("no value, another directory", without, throwaway, true),
            ("a value, default directory", with_dir, default, true),
        ];
        for (case, installed, current, reported) in cases {
            assert_eq!(
                watchdog_dir_finding(installed, current, default).is_some(),
                reported,
                "{case}"
            );
        }
    }

    #[test]
    fn a_missing_notifier_is_reported_only_with_notifications_on() {
        let missing = || Err("no session bus".to_string());
        assert_eq!(
            notifier_finding(true, missing),
            Some(Finding::NotifierUnavailable {
                reason: "no session bus".into()
            })
        );
        assert_eq!(notifier_finding(true, || Ok(())), None);
        assert_eq!(
            notifier_finding(false, || panic!("not probed when off")),
            None
        );
        let f = Finding::NotifierUnavailable { reason: "x".into() };
        assert!(!f.fixable(), "the missing piece is the desktop's");
        assert!(
            f.describe().contains("cannot be shown: x"),
            "{}",
            f.describe()
        );
    }

    fn expected(labels: &[&str]) -> HashSet<String> {
        labels.iter().map(|l| l.to_string()).collect()
    }

    #[test]
    fn a_service_no_record_owns_is_an_orphan() {
        let owned = crate::daemon::platform_label("dev", "db");
        let gone = crate::daemon::platform_label("dev", "gone");
        let found = orphan_services(&[owned.clone(), gone.clone()], &expected(&[&owned]));
        assert_eq!(found, vec![gone]);
    }

    #[test]
    fn a_service_is_owned_only_by_a_record_in_its_own_account() {
        // `db` exists in prod only; dev's service for it has no record
        let prod = crate::daemon::platform_label("prod", "db");
        let dev = crate::daemon::platform_label("dev", "db");
        let found = orphan_services(&[prod.clone(), dev.clone()], &expected(&[&prod]));
        assert_eq!(found, vec![dev]);
    }

    #[test]
    fn the_watchdog_is_never_an_orphan() {
        let watchdog = crate::daemon::watchdog_label().to_string();
        let found = orphan_services(&[watchdog], &expected(&[]));
        assert!(found.is_empty(), "the watchdog is not a tunnel: {found:?}");
    }

    #[test]
    fn a_service_listed_in_two_directories_is_reported_once() {
        let gone = crate::daemon::platform_label("dev", "gone");
        let found = orphan_services(&[gone.clone(), gone.clone()], &expected(&[]));
        assert_eq!(found, vec![gone]);
    }

    #[test]
    fn an_orphan_is_fixable_and_describes_itself() {
        let finding = Finding::OrphanService {
            label: "com.gtunnel.dev.gone".to_string(),
        };
        assert!(finding.fixable());
        assert!(finding.describe().contains("com.gtunnel.dev.gone"));
    }

    #[cfg(target_os = "macos")]
    fn persistent(account: &str, name: &str) -> crate::state::PersistentTunnel {
        crate::state::PersistentTunnel {
            name: name.to_string(),
            account_name: account.to_string(),
            auto_start: false,
            spec: TunnelSpec::Access {
                target: AccessTarget::Instance {
                    instance: "bastion".to_string(),
                    zone: "europe-west1-b".to_string(),
                },
                remote_port: 5432,
                local_port: 15432,
            },
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_orphan_plist_in_the_config_dir_is_found_and_the_watchdog_plist_is_not() {
        let temp = crate::config::testing::TempConfigDir::new();
        let agents = temp.path().join("agents");
        std::fs::create_dir_all(&agents).expect("mkdir");
        for label in [
            "com.gtunnel.dev.db",
            "com.gtunnel.dev.gone",
            crate::daemon::launchd::WATCHDOG_LABEL,
        ] {
            std::fs::write(agents.join(format!("{label}.plist")), "<plist/>").expect("write");
        }
        // Not ours: files that merely live beside the others
        std::fs::write(agents.join("com.example.other.plist"), "<plist/>").expect("write");
        std::fs::write(agents.join("notes.txt"), "x").expect("write");

        let found = find_orphan_services(&[agents], &[persistent("dev", "db")], temp.path());
        assert_eq!(found, vec!["com.gtunnel.dev.gone".to_string()]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_directory_that_does_not_exist_holds_no_orphans() {
        let temp = crate::config::testing::TempConfigDir::new();
        let found = find_orphan_services(&[temp.path().join("absent")], &[], temp.path());
        assert!(found.is_empty());
    }

    // The definition the host's service manager would hold for a tunnel whose
    // log is `log`, and the file name it lives under
    fn service_text(label: &str, log: &std::path::Path) -> String {
        let spec = crate::daemon::ServiceSpec {
            label: label.to_string(),
            program: std::path::PathBuf::from("/usr/bin/gcloud"),
            args: vec!["compute".to_string()],
            log_path: log.to_path_buf(),
            env: vec![],
            auto_start: true,
            description: "db".to_string(),
        };
        #[cfg(target_os = "macos")]
        {
            crate::daemon::launchd::render_plist(&spec)
        }
        #[cfg(not(target_os = "macos"))]
        {
            crate::daemon::systemd::render_unit(&spec)
        }
    }

    fn service_file_name(label: &str) -> String {
        if cfg!(target_os = "macos") {
            format!("{label}.plist")
        } else {
            label.to_string()
        }
    }

    #[test]
    fn a_service_logging_into_this_config_dir_belongs_to_it() {
        let cfg = std::path::Path::new("/tmp/cfg-a");
        let text = service_text("x", &cfg.join("logs/dev-db.log"));
        assert!(owned_by(&text, cfg));
    }

    #[test]
    fn a_service_logging_into_another_config_dir_does_not() {
        let text = service_text("x", std::path::Path::new("/tmp/cfg-b/logs/dev-db.log"));
        assert!(!owned_by(&text, std::path::Path::new("/tmp/cfg-a")));
        // A prefix of the name is not a parent directory
        let text = service_text("x", std::path::Path::new("/tmp/cfg-ab/logs/dev-db.log"));
        assert!(!owned_by(&text, std::path::Path::new("/tmp/cfg-a")));
    }

    #[test]
    fn a_log_path_that_climbs_out_of_the_config_dir_does_not_belong_to_it() {
        let cfg = std::path::Path::new("/tmp/cfg-a");
        let text = service_text("x", &cfg.join("logs/../../cfg-b/logs/dev-db.log"));
        assert!(!owned_by(&text, cfg));
    }

    #[test]
    fn a_service_whose_log_cannot_be_read_belongs_to_nobody() {
        let cfg = std::path::Path::new("/tmp/cfg-a");
        assert!(!owned_by("", cfg));
        assert!(!owned_by("not a service definition", cfg));
    }

    #[test]
    fn a_service_installed_for_another_config_dir_is_not_an_orphan() {
        let temp = crate::config::testing::TempConfigDir::new();
        let installed = tempfile::tempdir().expect("tempdir");
        let other = tempfile::tempdir().expect("tempdir");
        let label = crate::daemon::platform_label("prod", "k8s");
        std::fs::write(
            installed.path().join(service_file_name(&label)),
            service_text(&label, &other.path().join("logs/prod-k8s.log")),
        )
        .expect("write");

        // This config has no record of it, and it is still not this config's to judge
        let found = find_orphan_services(&[installed.path().to_path_buf()], &[], temp.path());
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_service_installed_for_this_config_dir_without_a_record_is_an_orphan() {
        let temp = crate::config::testing::TempConfigDir::new();
        let installed = tempfile::tempdir().expect("tempdir");
        let label = crate::daemon::platform_label("dev", "gone");
        std::fs::write(
            installed.path().join(service_file_name(&label)),
            service_text(&label, &temp.path().join("logs/dev-gone.log")),
        )
        .expect("write");

        let found = find_orphan_services(&[installed.path().to_path_buf()], &[], temp.path());
        assert_eq!(found, vec![label]);
    }

    #[test]
    fn a_config_dir_that_contains_the_service_dir_does_not_make_it_ours() {
        // GTUNNEL_CONFIG_DIR=$HOME: LaunchAgents is inside it, and shared
        let home = tempfile::tempdir().expect("tempdir");
        let other = tempfile::tempdir().expect("tempdir");
        let agents = home.path().join("Library/LaunchAgents");
        std::fs::create_dir_all(&agents).expect("mkdir");
        let label = crate::daemon::platform_label("prod", "k8s");
        std::fs::write(
            agents.join(service_file_name(&label)),
            service_text(&label, &other.path().join("logs/prod-k8s.log")),
        )
        .expect("write");

        let found = find_orphan_services(&[agents], &[], home.path());
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn a_relative_config_dir_does_not_make_a_service_dir_ours() {
        let home = tempfile::tempdir().expect("tempdir");
        let other = tempfile::tempdir().expect("tempdir");
        let agents = home.path().join("Library/LaunchAgents");
        std::fs::create_dir_all(&agents).expect("mkdir");
        let label = crate::daemon::platform_label("prod", "k8s");
        std::fs::write(
            agents.join(service_file_name(&label)),
            service_text(&label, &other.path().join("logs/prod-k8s.log")),
        )
        .expect("write");

        let relative = std::path::Path::new("Library");
        let found = find_orphan_services(&[agents], &[], relative);
        assert!(found.is_empty(), "{found:?}");
        // A relative path is judged as written: its own logs dir still counts
        let text = service_text(&label, std::path::Path::new("rel-cfg/logs/prod-k8s.log"));
        assert!(owned_by(&text, std::path::Path::new("rel-cfg")));
        assert!(!owned_by(&text, std::path::Path::new("other-cfg")));
    }

    #[test]
    fn an_unparsable_or_unreadable_service_file_is_not_an_orphan() {
        let temp = crate::config::testing::TempConfigDir::new();
        let installed = tempfile::tempdir().expect("tempdir");
        let junk = crate::daemon::platform_label("dev", "junk");
        let binary = crate::daemon::platform_label("dev", "binary");
        std::fs::write(installed.path().join(service_file_name(&junk)), "junk").expect("write");
        std::fs::write(
            installed.path().join(service_file_name(&binary)),
            [0xff, 0xfe, 0x00],
        )
        .expect("write");

        let found = find_orphan_services(&[installed.path().to_path_buf()], &[], temp.path());
        assert!(found.is_empty(), "{found:?}");
    }

    // The two files the person edits by hand. `log_level` typed below the last
    // table is the mistake that sent this check into being
    const CONFIG_WITH_STRAY_KEY: &str = "selected_account = \"dev\"\n\
        [[accounts]]\nname = \"dev\"\ngcloud_configuration = \"default\"\n\
        project = \"example-dev-1a2b\"\ndefault_zone = \"europe-west1-b\"\n\
        log_level = \"debug\"\n";

    const TUNNELS_WITH_STRAY_KEY: &str = "[[tunnels]]\nname = \"db\"\naccount_name = \"dev\"\n\
        [tunnels.spec]\nmode = \"access\"\nremote_port = 5432\nremote_prot = 5432\n\
        local_port = 5432\n[tunnels.spec.target]\nkind = \"instance\"\n\
        instance = \"bastion\"\nzone = \"europe-west1-b\"\n";

    #[test]
    fn doctor_reports_a_shell_variable_that_differs_from_a_definition() {
        let installed = "<key>HTTPS_PROXY</key>\n<string>http://old.example:3128</string>\n\
                         <key>CLOUDSDK_CONFIG</key>\n<string>/home/you/gcloud</string>\n\
                         <key>NO_PROXY</key>\n<string>localhost</string>\n";
        let get = |name: &str| match name {
            "HTTPS_PROXY" => Some("http://proxy.example:3128".to_string()),
            "CLOUDSDK_CONFIG" => Some("/home/you/gcloud".to_string()),
            // Set in the shell and absent from the definition
            "SSL_CERT_FILE" => Some("/etc/ca.pem".to_string()),
            // Absent from the shell: a shell that lacks it proves nothing
            "NO_PROXY" => None,
            _ => None,
        };
        let findings = service_env_findings("db", installed, &get);
        assert_eq!(
            findings,
            vec![
                Finding::ServiceEnvDrift {
                    tunnel: "db".to_string(),
                    variable: "HTTPS_PROXY".to_string(),
                },
                Finding::ServiceEnvDrift {
                    tunnel: "db".to_string(),
                    variable: "SSL_CERT_FILE".to_string(),
                },
            ]
        );
        let text = findings[0].describe();
        assert!(
            text.contains("HTTPS_PROXY") && text.contains("gtunnel restart db"),
            "{text}"
        );
        // A proxy URL can carry a password and a finding is printed and logged
        assert!(
            !text.contains("proxy.example") && !text.contains("old.example"),
            "{text}"
        );
        assert!(!findings[0].fixable());
        assert!(service_env_findings("db", installed, &|_| None).is_empty());
    }

    #[test]
    fn doctor_reports_an_unknown_key_in_config_toml() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("config.toml"), CONFIG_WITH_STRAY_KEY).expect("write");
        let findings = unknown_key_findings(dir.path());
        assert_eq!(
            findings,
            vec![Finding::UnknownKey {
                file: "config.toml".to_string(),
                path: "accounts[0].log_level".to_string(),
            }]
        );
        assert_eq!(
            findings[0].describe(),
            "config.toml has a key gtunnel ignores: accounts[0].log_level. \
             Edit the file and remove or move it"
        );
    }

    #[test]
    fn doctor_reports_an_unknown_key_in_tunnels_toml() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("tunnels.toml"), TUNNELS_WITH_STRAY_KEY).expect("write");
        let findings = unknown_key_findings(dir.path());
        assert_eq!(
            findings,
            vec![Finding::UnknownKey {
                file: "tunnels.toml".to_string(),
                path: "tunnels[0].spec.remote_prot".to_string(),
            }]
        );
    }

    #[test]
    fn doctor_says_nothing_for_a_clean_config() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Nothing at all, a file that does not parse (load reports that), and
        // a file gtunnel wrote itself are all silent
        assert!(unknown_key_findings(dir.path()).is_empty());
        std::fs::write(dir.path().join("config.toml"), "selected_account = ").expect("write");
        assert!(unknown_key_findings(dir.path()).is_empty());
        let mut config = Config::default();
        config.accounts.push(account());
        let text = toml::to_string_pretty(&config).expect("serialize");
        std::fs::write(dir.path().join("config.toml"), text).expect("write");
        assert!(unknown_key_findings(dir.path()).is_empty());
    }

    #[test]
    fn the_schema_marker_and_a_newer_kind_of_tunnel_are_not_unknown_keys() {
        let dir = tempfile::tempdir().expect("tempdir");
        let text = "schema_version = 1\n\n[[tunnels]]\nname = \"mesh\"\naccount_name = \"dev\"\n\n[tunnels.spec]\nmode = \"mesh_relay\"\npeers = 3\n";
        std::fs::write(dir.path().join("tunnels.toml"), text).expect("write");
        assert!(unknown_key_findings(dir.path()).is_empty());
    }

    #[test]
    fn doctor_names_a_setting_the_environment_overrides_and_what_to_unset() {
        let cfg = Config {
            start_deadline: "45s".to_string(),
            ..Config::default()
        };
        let findings = setting_override_findings(&cfg, &|name| {
            (name == "GTUNNEL_START_DEADLINE_MS").then(|| "1500".to_string())
        });
        assert_eq!(findings.len(), 1, "{findings:?}");
        let text = findings[0].describe();
        for part in [
            "start_deadline",
            "1s 500ms",
            "GTUNNEL_START_DEADLINE_MS",
            "45s",
            "Unset GTUNNEL_START_DEADLINE_MS",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(!findings[0].fixable(), "the variable is the shell's");
    }

    #[test]
    fn doctor_names_the_environment_override_of_every_key() {
        for (variable, value, key, default) in [
            (
                "GTUNNEL_LIST_PROBE_TIMEOUT",
                "2s",
                "list_probe_timeout",
                "'500ms'",
            ),
            (
                "GTUNNEL_UPDATE_CHECK_INTERVAL",
                "1h",
                "update_check_interval",
                "'6h'",
            ),
            ("GTUNNEL_WATCH_INTERVAL", "10s", "watch.interval", "'30s'"),
            ("GTUNNEL_LOGS_MAX_SIZE", "4MiB", "logs.max_size", "'8MiB'"),
            (
                "GTUNNEL_GCP_HTTP_TIMEOUT",
                "1m",
                "gcp.http_timeout",
                "'30s'",
            ),
        ] {
            let findings = setting_override_findings(&Config::default(), &|name| {
                (name == variable).then(|| value.to_string())
            });
            assert_eq!(findings.len(), 1, "{variable}: {findings:?}");
            let text = findings[0].describe();
            for part in [key, value, default, &format!("Unset {variable}")] {
                assert!(text.contains(part), "{variable}: {part}: {text}");
            }
        }
    }

    #[test]
    fn doctor_says_nothing_about_settings_when_no_variable_differs() {
        let cfg = Config::default();
        assert!(setting_override_findings(&cfg, &|_| None).is_empty());
        assert!(setting_override_findings(&cfg, &|name| {
            (name == "GTUNNEL_DISCOVERY").then(|| "true".to_string())
        })
        .is_empty());
        // A value that does not resolve is refused by name elsewhere
        assert!(setting_override_findings(&cfg, &|name| {
            (name == "GTUNNEL_START_DEADLINE").then(|| "soon".to_string())
        })
        .is_empty());
    }

    #[test]
    fn fix_leaves_an_unknown_key_alone() {
        let finding = Finding::UnknownKey {
            file: "config.toml".to_string(),
            path: "log_level".to_string(),
        };
        assert!(!finding.fixable());
    }

    #[test]
    fn an_unknown_key_serializes_like_its_siblings() {
        let finding = Finding::UnknownKey {
            file: "tunnels.toml".to_string(),
            path: "tunnels[0].spec.remote_prot".to_string(),
        };
        let json = serde_json::to_value(FindingJson {
            account: String::new(),
            description: finding.describe(),
            fixable: finding.fixable(),
        })
        .expect("json");
        assert_eq!(json["account"], "");
        assert_eq!(json["fixable"], false);
        assert!(
            json["description"]
                .as_str()
                .expect("a string")
                .contains("tunnels[0].spec.remote_prot"),
            "{json}"
        );
    }

    // `value(basic.python_location,basic.site_packages)` prints the two
    // tab-separated; gcloud spells the boolean as Python does
    #[test]
    fn gclouds_python_and_its_site_packages_are_read_from_one_line() {
        assert_eq!(
            gcloud_python("/opt/sdk/python3\tTrue\n"),
            Some(GcloudPython {
                path: "/opt/sdk/python3".to_string(),
                site_packages: true,
            })
        );
        assert_eq!(
            gcloud_python("/usr/bin/python3\tFalse\n").map(|p| p.site_packages),
            Some(false)
        );
        assert_eq!(gcloud_python("\n"), None);
    }

    // A fake gcloud naming a fake Python that records its arguments, so the
    // check is seen asking the question the way gcloud would run that Python
    fn fake_sdk(site_packages: bool, python_body: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let python = dir.path().join("python3");
        std::fs::write(
            &python,
            format!(
                "#!/bin/sh\necho \"$@\" > {}/args\n{python_body}\n",
                dir.path().display()
            ),
        )
        .expect("write");
        let gcloud = dir.path().join("gcloud");
        let flag = if site_packages { "True" } else { "False" };
        std::fs::write(
            &gcloud,
            format!(
                "#!/bin/sh\nprintf '%s\\t{flag}\\n' '{}'\n",
                python.display()
            ),
        )
        .expect("write");
        for f in [&python, &gcloud] {
            std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        (dir, gcloud)
    }

    #[tokio::test]
    async fn without_site_packages_the_numpy_check_runs_python_as_gcloud_does() {
        // gcloud's wrapper adds -S when site packages are off, so a NumPy
        // installed with --user is invisible to it and must be to the check
        let (dir, gcloud) = fake_sdk(false, "echo False; exit 1");
        let bound = std::time::Duration::from_secs(5);
        let check = numpy_check_at(&gcloud, bound, bound).await;
        assert_eq!(
            check,
            Some(NumpyCheck {
                missing: true,
                writable: false,
                site_packages: false
            })
        );
        let args = std::fs::read_to_string(dir.path().join("args")).expect("args");
        assert!(args.starts_with("-S "), "{args}");

        let (dir, gcloud) = fake_sdk(true, "echo True; exit 0");
        let check = numpy_check_at(&gcloud, bound, bound).await;
        assert_eq!(
            check,
            Some(NumpyCheck {
                missing: false,
                writable: true,
                site_packages: true
            })
        );
        let args = std::fs::read_to_string(dir.path().join("args")).expect("args");
        assert!(!args.contains("-S"), "{args}");
    }

    // The advice is the command that works on this machine: `--user` only
    // where pip cannot write gcloud's own site-packages (a root-owned package
    // install), the variable only where gcloud runs its Python without them
    #[test]
    fn the_numpy_advice_fits_the_python_it_is_for() {
        let text = |writable, site_packages| {
            Finding::NumpyMissing {
                writable,
                site_packages,
            }
            .describe()
        };
        let root_owned = text(false, true);
        assert!(
            root_owned.contains("pip install --user numpy"),
            "{root_owned}"
        );
        assert!(
            !root_owned.contains("CLOUDSDK_PYTHON_SITEPACKAGES"),
            "{root_owned}"
        );
        let no_site = text(true, false);
        assert!(no_site.contains("pip install numpy"), "{no_site}");
        assert!(!no_site.contains("--user"), "{no_site}");
        assert!(
            no_site.contains("CLOUDSDK_PYTHON_SITEPACKAGES=1"),
            "{no_site}"
        );
        assert!(no_site.contains("gtunnel restart"), "{no_site}");
    }

    #[tokio::test]
    async fn a_gcloud_that_hangs_ends_the_numpy_check_within_its_bound() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let fake = dir.path().join("gcloud");
        std::fs::write(&fake, "#!/bin/sh\nexec sleep 30\n").expect("write");
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        let bound = std::time::Duration::from_millis(300);
        let began = std::time::Instant::now();
        let check = numpy_check_at(&fake, bound, bound).await;
        assert_eq!(check, None, "a check that timed out reports no finding");
        assert!(
            began.elapsed() < std::time::Duration::from_secs(5),
            "took {:?}",
            began.elapsed()
        );
    }

    fn expose_config() -> crate::config::ExposeConfig {
        crate::config::ExposeConfig {
            relay_instance: "gt-dev-relay".to_string(),
            relay_zone: "europe-west1-b".to_string(),
            network: "default".to_string(),
            default_domain: "dev.example.com".to_string(),
            domains: vec![],
        }
    }

    async fn drift_server(script: &str, interval: u32) -> wiremock::MockServer {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, ResponseTemplate};
        let server = wiremock::MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r".*/instances/.*"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "name": "gt-dev-relay",
                "status": "RUNNING",
                "metadata": {"items": [{"key": "startup-script", "value": script}]}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r".*/healthChecks/.*"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "type": "TCP",
                "tcpHealthCheck": {"portSpecification": "USE_SERVING_PORT"},
                "checkIntervalSec": interval,
                "timeoutSec": 5,
                "healthyThreshold": 1,
                "unhealthyThreshold": 3
            })))
            .mount(&server)
            .await;
        server
    }

    fn drift_client(server: &wiremock::MockServer) -> GcpClient {
        GcpClient::new(
            crate::gcp::TokenSource::Static("tok".to_string()),
            crate::gcp::Endpoints::single(&server.uri()),
        )
    }

    // `relay up` converges these now, so a relay that has not been through it
    // since an upgrade is a finding with a one-line fix
    #[tokio::test]
    async fn a_relay_with_an_old_script_and_health_check_is_reported_out_of_date() {
        let server = drift_server("#!/bin/bash\necho old\n", 10).await;

        let findings = relay_drift(&drift_client(&server), &account(), &expose_config()).await;

        let described: Vec<String> = findings.iter().map(|f| f.describe()).collect();
        assert_eq!(described.len(), 2, "{described:?}");
        assert!(described.iter().any(|d| d.contains("startup script")));
        assert!(described.iter().any(|d| d.contains("health check")));
        assert!(described.iter().all(|d| d.contains("gtunnel relay up")));
        assert!(findings.iter().all(|f| !f.fixable()));
    }

    fn days_ago(days: u64) -> String {
        let at = std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86_400);
        crate::timefmt::format_rfc3339_seconds(at).to_string()
    }

    #[test]
    fn doctor_flags_a_relay_image_older_than_90_days() {
        let now = std::time::SystemTime::now();
        assert_eq!(relay_image_age_days(&days_ago(120), now), Some(120));
        assert_eq!(relay_image_age_days(&days_ago(91), now), Some(91));
        assert_eq!(relay_image_age_days(&days_ago(90), now), None);
        assert_eq!(relay_image_age_days(&days_ago(5), now), None);
        assert_eq!(relay_image_age_days("not a timestamp", now), None);
    }

    #[test]
    fn the_old_image_finding_names_the_rebuild_command_and_is_not_fixable() {
        let finding = Finding::RelayImageOld {
            account: "dev".to_string(),
            days: 120,
        };
        assert!(finding.describe().contains("gtunnel relay up --recreate"));
        assert!(!finding.fixable());
    }

    async fn aged_relay_server(days: u64) -> wiremock::MockServer {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, ResponseTemplate};
        let server = wiremock::MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r".*/instances/.*"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "name": "gt-dev-relay",
                "status": "RUNNING",
                "creationTimestamp": days_ago(days),
                "metadata": {"items": [{
                    "key": "startup-script",
                    "value": crate::gcp::compute::RELAY_STARTUP_SCRIPT
                }]}
            })))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn a_relay_built_long_ago_is_reported_and_a_fresh_one_is_not() {
        let old = aged_relay_server(120).await;
        let findings = relay_drift(&drift_client(&old), &account(), &expose_config()).await;
        assert!(
            findings
                .iter()
                .any(|f| matches!(f, Finding::RelayImageOld { days: 120, .. })),
            "{findings:?}"
        );

        let fresh = aged_relay_server(3).await;
        let findings = relay_drift(&drift_client(&fresh), &account(), &expose_config()).await;
        assert!(findings.is_empty(), "{findings:?}");
    }

    #[tokio::test]
    async fn a_relay_that_is_current_has_no_drift_finding() {
        let server = drift_server(crate::gcp::compute::RELAY_STARTUP_SCRIPT, 5).await;

        let findings = relay_drift(&drift_client(&server), &account(), &expose_config()).await;

        assert!(findings.is_empty(), "{findings:?}");
    }

    /// A relay whose URL map and instance group are `map` and `ports`, and
    /// that accepts every change it is asked for.
    async fn relay_fix_server(
        map: serde_json::Value,
        ports: serde_json::Value,
    ) -> wiremock::MockServer {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, ResponseTemplate};
        let server = wiremock::MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r".*/urlMaps/[^/]+$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(map))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r".*/instanceGroups/[^/]+$"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"namedPorts": ports, "fingerprint": "fp"})),
            )
            .mount(&server)
            .await;
        for verb in ["DELETE", "PUT", "POST"] {
            Mock::given(method(verb))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"name": "op-1", "status": "DONE"})),
                )
                .mount(&server)
                .await;
        }
        server
    }

    /// `doctor --fix` for one finding of the `dev` account, against `server`,
    /// with no tunnel or run to claim anything. The changes it sent, by verb
    /// and path.
    async fn fix_against(server: &wiremock::MockServer, finding: Finding) -> Vec<String> {
        let _dir = crate::config::testing::TempConfigDir::new();
        let mut config = Config::default();
        config
            .add_account(Account {
                expose: Some(expose_config()),
                ..account()
            })
            .expect("add account");
        apply_fix(&config, &TunnelState::default(), "dev", &finding, &|_| {
            drift_client(server)
        })
        .await
        .expect("fixed");
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|r| r.method != wiremock::http::Method::GET)
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .collect()
    }

    // The reservation is judged again under the lock, and only the one this
    // account holds for this tunnel, still stale, is released
    #[tokio::test]
    async fn a_stale_reservation_is_released_only_if_it_is_still_this_tunnels_and_stale() {
        let now = now_secs();
        let cases = [
            (("prod", "api", 0), false),
            (("dev", "other", 0), false),
            (("dev", "api", now), false),
            (("dev", "api", 0), true),
        ];
        for ((account, name, reserved_at), released) in cases {
            let _dir = crate::config::testing::TempConfigDir::new();
            let mut state = TunnelState::default();
            state.reservations.push(crate::state::Reservation {
                reserved_at,
                tunnel: saved_expose(account, name, 30001),
            });
            state.save().expect("save");
            let fixed = apply_fix(
                &Config::default(),
                &TunnelState::default(),
                "dev",
                &Finding::StaleReservation {
                    tunnel: "api".to_string(),
                },
                &|_| unreachable!("a reservation is local"),
            )
            .await;
            let left = TunnelState::load().expect("load").reservations.len();
            let case = format!("{account}/{name} at {reserved_at}");
            assert_eq!(fixed.is_ok(), released, "{case}: {fixed:?}");
            assert_eq!(left, usize::from(!released), "{case}");
        }
    }

    // Each relay leftover is removed by the request that removes it, never
    // by nothing at all
    #[tokio::test]
    async fn fixing_an_orphan_record_or_backend_deletes_it() {
        let server = relay_fix_server(serde_json::json!({}), serde_json::json!([])).await;
        let sent = fix_against(
            &server,
            Finding::OrphanDns {
                zone: "example".to_string(),
                fqdn: "gone.dev.example.com.".to_string(),
            },
        )
        .await;
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].starts_with("DELETE "), "{sent:?}");
        assert!(sent[0].contains("/managedZones/example/"), "{sent:?}");

        let server = relay_fix_server(serde_json::json!({}), serde_json::json!([])).await;
        let sent = fix_against(
            &server,
            Finding::OrphanBackend {
                name: "gt-dev-gone".to_string(),
            },
        )
        .await;
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].starts_with("DELETE "), "{sent:?}");
        assert!(
            sent[0].ends_with("/backendServices/gt-dev-gone"),
            "{sent:?}"
        );
    }

    // The URL map is rewritten only when the host is still in it: a second
    // `--fix` after the first worked sends nothing
    #[tokio::test]
    async fn fixing_an_orphan_host_rule_rewrites_the_map_only_while_the_host_is_there() {
        let host = "gone.dev.example.com";
        let with_host = serde_json::json!({
            "name": "gt-dev-urlmap",
            "hostRules": [{"hosts": [host], "pathMatcher": "other"}]
        });
        let server = relay_fix_server(with_host, serde_json::json!([])).await;
        let sent = fix_against(
            &server,
            Finding::OrphanHostRule {
                host: host.to_string(),
            },
        )
        .await;
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].starts_with("PUT "), "{sent:?}");

        let without = serde_json::json!({"name": "gt-dev-urlmap", "hostRules": []});
        let server = relay_fix_server(without, serde_json::json!([])).await;
        let sent = fix_against(
            &server,
            Finding::OrphanHostRule {
                host: host.to_string(),
            },
        )
        .await;
        assert!(sent.is_empty(), "{sent:?}");
    }

    // Likewise the named ports are set again only when the one to drop is there
    #[tokio::test]
    async fn fixing_an_orphan_named_port_sets_the_ports_only_while_it_is_there() {
        let gone = Names::new("dev").named_port("gone");
        let server = relay_fix_server(
            serde_json::json!({}),
            serde_json::json!([{"name": gone, "port": 30001}, {"name": "kept", "port": 30002}]),
        )
        .await;
        let sent = fix_against(&server, Finding::OrphanNamedPort { name: gone.clone() }).await;
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].starts_with("POST "), "{sent:?}");
        assert!(sent[0].ends_with("/setNamedPorts"), "{sent:?}");

        let server = relay_fix_server(
            serde_json::json!({}),
            serde_json::json!([{"name": "kept", "port": 30002}]),
        )
        .await;
        let sent = fix_against(&server, Finding::OrphanNamedPort { name: gone }).await;
        assert!(sent.is_empty(), "{sent:?}");
    }

    // A certificate still provisioning is why HTTPS fails on a fresh domain, so
    // doctor names it; an active one is not news
    #[tokio::test]
    async fn a_certificate_that_is_not_active_is_reported_and_an_active_one_is_not() {
        use wiremock::matchers::{method, path_regex};
        use wiremock::{Mock, ResponseTemplate};
        let server = drift_server(crate::gcp::compute::RELAY_STARTUP_SCRIPT, 5).await;
        let names = Names::new(&account().name);
        for (domain, state) in [
            ("a.example.com", "PROVISIONING"),
            ("b.example.com", "ACTIVE"),
        ] {
            Mock::given(method("GET"))
                .and(path_regex(format!(
                    r".*/certificates/{}$",
                    names.certificate(domain)
                )))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"managed": {"state": state}})),
                )
                .mount(&server)
                .await;
        }
        let mut expose = expose_config();
        expose.domains = ["a.example.com", "b.example.com"]
            .into_iter()
            .map(|d| crate::config::DomainConfig {
                domain: d.to_string(),
                managed_zone: "example".to_string(),
            })
            .collect();

        let findings = relay_findings(&drift_client(&server), &account(), &expose, &[]).await;

        let certs: Vec<String> = findings
            .iter()
            .filter(|f| matches!(f, Finding::CertNotActive { .. }))
            .map(|f| f.describe())
            .collect();
        assert_eq!(certs.len(), 1, "{findings:?}");
        assert!(certs[0].contains("a.example.com"), "{certs:?}");
        assert!(certs[0].contains("PROVISIONING"), "{certs:?}");
    }

    // A rule on page two decides whether the tunnel is reachable, so the check
    // has to be given the whole list or it reports a rule that exists as missing
    #[tokio::test]
    async fn a_two_page_firewall_list_reaches_the_check_whole() {
        let server = wiremock::MockServer::start().await;
        crate::gcp::testing::mount_two_pages(
            &server,
            "/projects/proj-1/global/firewalls",
            serde_json::json!({
                "items": [{"name": "unrelated", "network": "global/networks/default"}]
            }),
            serde_json::json!({
                "items": [{
                    "name": "allow-iap", "network": "global/networks/default",
                    "direction": "INGRESS", "sourceRanges": ["35.235.240.0/20"],
                    "allowed": [{"IPProtocol": "tcp", "ports": ["443"]}]
                }]
            }),
        )
        .await;
        let acct = account();

        let rules = read_firewalls(&wiremock_client(&server), &acct).await;
        assert_eq!(rules.as_ref().map(Vec::len), Ok(2));
        let judged = firewall_finding(&acct, "k8s", &rules, "default", &[], 443);
        assert_eq!(judged, None, "the rule on page two admits IAP");
    }
}
