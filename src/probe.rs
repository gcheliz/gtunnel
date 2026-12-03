use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::config::Config;
use crate::daemon;
use crate::gcp::monitoring::LbStats;
use crate::gcp::{monitoring, GcpClient};
use crate::state::{PersistentTunnel, TunnelSpec, TunnelStatus};

const HTTP_TIMEOUT: Duration = Duration::from_secs(5);
pub const TCP_TIMEOUT: Duration = Duration::from_secs(2);
// How many minutes of load balancer traffic one metrics read covers
pub const LB_WINDOW_MINUTES: u32 = 10;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HealthStatus {
    #[default]
    Unknown,
    Healthy,
    Unhealthy,
    Checking,
    /// The probe failed and the log says gcloud's credentials expired. Naming
    /// it matters because the fix is one command the user runs, and a generic
    /// failure sends them to the log to find that out.
    AuthExpired,
    /// The probe failed, or the supervisor stopped the job, and the log names a
    /// credential failure a login does not mend: a denied impersonation, a bad
    /// key, a missing gcloud configuration. The fix is not one command, so the
    /// action is the log, which names it.
    CredentialsRefused,
    /// The service keeps restarting. Each restart can look healthy for a
    /// moment, so this outranks a passing probe: the loop is the finding.
    CrashLooping,
}

impl HealthStatus {
    pub fn symbol(&self) -> &'static str {
        match self {
            HealthStatus::Unknown => "?",
            HealthStatus::Healthy => "\u{2713}",
            HealthStatus::Unhealthy => "\u{2717}",
            HealthStatus::Checking => "\u{2026}",
            HealthStatus::AuthExpired => "\u{2297}",
            HealthStatus::CredentialsRefused => "\u{2298}",
            HealthStatus::CrashLooping => "\u{21bb}",
        }
    }

    /// What the reader does next, for the states that have one.
    pub fn action(&self) -> Option<&'static str> {
        match self {
            HealthStatus::AuthExpired => Some("gcloud auth login"),
            HealthStatus::CredentialsRefused | HealthStatus::CrashLooping => Some("check the log"),
            _ => None,
        }
    }

    /// Whether this is a verdict that something is wrong, as opposed to one
    /// that is good or not yet known.
    pub fn is_failing(&self) -> bool {
        matches!(
            self,
            HealthStatus::Unhealthy
                | HealthStatus::AuthExpired
                | HealthStatus::CredentialsRefused
                | HealthStatus::CrashLooping
        )
    }

    /// How a stop-class failure reads on a row. Only a lapsed login is
    /// `AuthExpired`, whose one action is the login command; the others need
    /// the user to read what was refused.
    pub fn of_stopped(failure: crate::failure::Failure) -> Self {
        if failure == crate::failure::Failure::LoginExpired {
            HealthStatus::AuthExpired
        } else {
            HealthStatus::CredentialsRefused
        }
    }
}

/// A line that says gcloud's credentials are no use and a restart will not
/// mend them: an expired login, a denied impersonation, a bad key, a missing
/// configuration. Not `[4033:`: that is IAP refusing an identity that logged
/// in fine, and logging in again changes nothing, so it stays a plain failure.
pub fn is_credential_failure(line: &str) -> bool {
    crate::failure::Failure::from_line(line).is_some_and(crate::failure::Failure::is_stopping)
}

/// How recently the log must have been written for a credential line in it to
/// speak for now. Re-authenticating does not rewrite the log, so without a
/// bound an old line would keep naming a problem the user already fixed.
pub const CREDENTIAL_WINDOW: Duration = Duration::from_secs(120);
const CREDENTIAL_TAIL_BYTES: u64 = 8 * 1024;

pub fn log_is_recent(modified: SystemTime, now: SystemTime) -> bool {
    now.duration_since(modified)
        .map_or(true, |age| age <= CREDENTIAL_WINDOW)
}

/// What a probe that got no answer is called, given the tunnel's log. Only a
/// failure is classified: a tunnel that answers is healthy whatever the log
/// remembers.
///
/// `marker` is what a supervisor leaves when it stopped the job for a failure
/// a restart cannot fix (its text names which one): the log is quiet after that and the window closes, so the
/// marker alone keeps the answer until a start clears it.
pub fn failed_health(log_path: &Path, marker: Option<&Path>) -> HealthStatus {
    if let Some(failure) = marker.and_then(daemon::read_auth_marker) {
        return HealthStatus::of_stopped(failure);
    }
    let recent = std::fs::metadata(log_path)
        .and_then(|m| m.modified())
        .is_ok_and(|m| log_is_recent(m, SystemTime::now()));
    // The newest stop-class line is the reason, as the supervisor reads it
    let named = recent
        .then(|| {
            daemon::read_tail(log_path, CREDENTIAL_TAIL_BYTES)
                .lines()
                .filter_map(crate::failure::Failure::from_line)
                .rfind(|f| f.is_stopping())
        })
        .flatten();
    named.map_or(HealthStatus::Unhealthy, HealthStatus::of_stopped)
}

/// What a probe is judged by: how long it waits for an answer, and the
/// tunnel's log and credential marker that a failed one is read against. One
/// value so the metrics probe and the health probe cannot be given different
/// parts of it.
pub struct Trail {
    pub log: std::path::PathBuf,
    pub marker: Option<std::path::PathBuf>,
    pub timeout: Duration,
}

impl Trail {
    /// No log to read means a silent close is taken as an answer.
    pub fn of(t: &PersistentTunnel) -> Self {
        let label = daemon::platform_label(&t.account_name, &t.name);
        Self {
            log: t.log_path().unwrap_or_default(),
            marker: daemon::auth_marker_path(&label).ok(),
            timeout: TCP_TIMEOUT,
        }
    }
}

/// The verdict on one TCP probe: an answer is healthy, and no answer is
/// whatever the log says it was. Both the metrics probe and the health probe
/// end here, because a probe costs an IAP connection to the instance and the TUI
/// takes health from the metrics probe where one ran; two classifiers would
/// let the row's verdict depend on which of them happened to run.
pub fn classify_probe(
    answer: Option<Duration>,
    log_path: &Path,
    marker: Option<&Path>,
) -> HealthStatus {
    match answer {
        Some(_) => HealthStatus::Healthy,
        None => failed_health(log_path, marker),
    }
}

/// Restarts within `CRASH_WINDOW` that make a service a crash loop.
pub const CRASH_RESTARTS: u32 = 3;
pub const CRASH_WINDOW: Duration = Duration::from_secs(120);

/// Restart counts seen between metrics rounds. The count only ever grows, so a
/// loop is the growth across the window, not the total: a tunnel that
/// restarted forty times last week is not looping now. Memory only, and `now`
/// is a parameter, as in `breaker`, so a test does not wait out two minutes.
#[derive(Debug, Clone, Default)]
pub struct RestartWatch {
    samples: VecDeque<(SystemTime, u32)>,
}

impl RestartWatch {
    pub fn observe(&mut self, now: SystemTime, restarts: u32) -> bool {
        // A sample stamped after `now` means the wall clock stepped back. Its
        // age cannot be measured, so pruning would skip it and the pre-jump
        // baseline would stay pinned until the clock caught up; like a lower
        // count, it belongs to a timeline that no longer exists
        self.samples.retain(|(at, _)| *at <= now);
        // A lower count means the service was reinstalled: the old samples
        // belong to a run that no longer exists
        if self
            .samples
            .back()
            .is_some_and(|(_, last)| restarts < *last)
        {
            self.samples.clear();
        }
        self.samples.push_back((now, restarts));
        // Keep one sample from before the window as the baseline it grew from
        while self.samples.len() > 1
            && self
                .samples
                .get(1)
                .is_some_and(|(at, _)| now.duration_since(*at).is_ok_and(|d| d > CRASH_WINDOW))
        {
            self.samples.pop_front();
        }
        let base = self.samples.front().map_or(restarts, |(_, n)| *n);
        restarts - base >= CRASH_RESTARTS
    }
}

/// How long the far end takes to answer, or None when it does not. The local
/// accept is no measurement: gcloud's listener accepts whether or not IAP, the
/// bastion or the network are reachable, so the probe asks the far end for
/// something and times the round trip it costs.
///
/// A bare close is ambiguous. IAP refusing the websocket and a server that
/// speaks last (Postgres, Redis, HTTP) both end in EOF with no bytes, so only
/// the tunnel's own log can tell them apart: a close counts as an answer unless
/// the log gained a refusal line while the probe was open. A log that is
/// missing or unreadable reads as empty, which is the old behaviour (a silent
/// close is an answer) and the best a caller without a tunnel can do.
pub async fn probe_tunnel(addr: &str, timeout: Duration, log_path: &Path) -> Option<Duration> {
    let before = std::fs::metadata(log_path).map_or(0, |m| m.len());
    match probe_connection(addr, timeout).await {
        Close::Answered(rtt) => Some(rtt),
        Close::NoAnswer => None,
        Close::ClosedSilently(rtt) => {
            // gcloud and ssh can write the refusal just after closing the
            // socket, and the supervisor relays it to the log through a pipe
            tokio::time::sleep(REFUSAL_SETTLE).await;
            let appended = daemon::read_from(log_path, before);
            if appended.lines().any(is_refusal) {
                None
            } else {
                Some(rtt)
            }
        }
    }
}

/// The probe for a SOCKS tunnel's port: the SOCKS5 greeting offering no
/// authentication, then a CONNECT to `127.0.0.1:22` as the instance sees it,
/// which is its own sshd. ssh answers the CONNECT only once the instance has
/// opened that connection, so the round trip covers IAP and the instance, over
/// the session already up: no new IAP connection. The greeting alone was
/// answered on this machine, and timed nothing remote.
///
/// Each probe is a pre-auth connection on the instance's sshd, so SOCKS tunnels
/// share the direct tunnels' cadence (`tui::ops::probe_due`). The source port is
/// registered like any probe's, so the supervisor writes no line for it.
pub async fn probe_socks(addr: &str, timeout: Duration) -> Option<Duration> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let began = std::time::Instant::now();
    let exchange = async {
        let mut stream = tokio::net::TcpStream::connect(addr).await.ok()?;
        if let Ok(local) = stream.local_addr() {
            register_probe(addr, local.port());
        }
        stream.write_all(&[5, 1, 0]).await.ok()?;
        let mut reply = [0u8; 2];
        stream.read_exact(&mut reply).await.ok()?;
        if reply != [5, 0] {
            return None;
        }
        // CONNECT, IPv4 127.0.0.1, port 22
        stream
            .write_all(&[5, 1, 0, 1, 127, 0, 0, 1, 0, 22])
            .await
            .ok()?;
        let mut granted = [0u8; 10];
        stream.read_exact(&mut granted).await.ok()?;
        (granted[0] == 5 && granted[1] == 0).then(|| began.elapsed())
    };
    tokio::time::timeout(timeout, exchange).await.ok().flatten()
}

/// The probe an access tunnel's local port answers: the SOCKS greeting for a
/// SOCKS tunnel, the end-to-end probe for every other kind.
pub async fn probe_access_port(
    socks: bool,
    addr: &str,
    timeout: Duration,
    log_path: &Path,
) -> Option<Duration> {
    if socks {
        probe_socks(addr, timeout).await
    } else {
        probe_tunnel(addr, timeout, log_path).await
    }
}

/// Where every IAP tunnel ends up: gcloud opens a websocket here, so a host
/// that cannot reach it cannot run any tunnel.
pub const IAP_ENDPOINT: &str = "tunnel.cloudproxy.app:443";

/// How long the network gate waits for IAP before calling the network down.
/// Short, because a watchdog pass runs every thirty seconds and an offline
/// machine would otherwise spend the whole interval waiting on it; the
/// supervisor's outage wait asks the same gate with the same bound.
pub const GATE_TIMEOUT: Duration = Duration::from_secs(3);

/// Whether this machine can reach IAP at all, asked once per watchdog pass
/// before any tunnel is judged.
///
/// Offline, every tunnel's probe fails on the same pass and the breaker reads
/// that as a hundred wedged tunnels. One bounded connect tells the two apart:
/// the cost is a TCP handshake, and it answers the only question that matters
/// before a restart, which is whether a restart could possibly help. A captive
/// portal or a failing TLS handshake still connects, so the gate calls that
/// reachable and the tunnels are judged as usual.
///
/// A debug build lets `GTUNNEL_TEST_IAP_ENDPOINT` name the address instead,
/// because a test that drives the real binary cannot hand the pass a listener,
/// and its verdict must not depend on the network of the machine running it.
/// A release build has no such name in it, as for `backoff::draw`.
pub async fn network_reachable(timeout: Duration) -> bool {
    #[cfg(debug_assertions)]
    if let Some(addr) = gate_endpoint(&|name| std::env::var(name).ok()) {
        return reachable(&addr, timeout).await;
    }
    reachable(IAP_ENDPOINT, timeout).await
}

#[cfg(debug_assertions)]
fn gate_endpoint(env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    env("GTUNNEL_TEST_IAP_ENDPOINT")
}

/// `network_reachable` with the address a parameter, so a test dials a
/// listener of its own and never the real network.
async fn reachable(addr: &str, timeout: Duration) -> bool {
    matches!(
        tokio::time::timeout(timeout, tokio::net::TcpStream::connect(addr)).await,
        Ok(Ok(_))
    )
}

/// How long a silent close waits for the log before it is read. Long enough
/// for the supervisor's pipe to flush a line written as the socket closed,
/// short enough that a health pass over many tunnels does not feel it.
const REFUSAL_SETTLE: Duration = Duration::from_millis(250);

/// A log line that says the far end refused the connection a probe just made:
/// IAP or credentials (the entries of `diagnose_log_line` that name a refusal,
/// not a local fault like a busy port), gcloud's own connect error, or ssh
/// failing to open the channel of a jump tunnel.
pub fn is_refusal(line: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "Error while connecting",
        "[4003:",
        "[4033:",
        "open failed",
        "connect failed",
    ];
    is_credential_failure(line) || NEEDLES.iter().any(|n| line.contains(n))
}

/// What one probe connection saw before the log is consulted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Close {
    Answered(Duration),
    ClosedSilently(Duration),
    NoAnswer,
}

async fn probe_connection(addr: &str, timeout: Duration) -> Close {
    let connect = tokio::net::TcpStream::connect(addr);
    let mut stream = match tokio::time::timeout(timeout, connect).await {
        Ok(Ok(stream)) => stream,
        _ => return Close::NoAnswer,
    };
    if let Ok(local) = stream.local_addr() {
        register_probe(addr, local.port());
    }
    close_politely(&mut stream, timeout).await
}

/// How long a probe's source port stays in the ledger. A probe is over in
/// seconds; a minute covers a slow close without letting a recycled port
/// excuse a real client for long.
const PROBE_TTL_SECS: u64 = 60;

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Where probes of local ports announce themselves: one file per target port,
/// next to the supervisors' ready files.
pub fn probes_dir() -> Option<std::path::PathBuf> {
    Some(crate::config::config_dir().ok()?.join("run").join("probes"))
}

/// The supervisor opens its port's ledger for business. A probe registers only
/// where this exists, so a probe of a port no supervisor watches (every test,
/// a tunnel gtunnel does not run) writes nothing anywhere.
pub fn watch_probes(dir: &std::path::Path, target_port: u16) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join(target_port.to_string()), "")
}

pub fn unwatch_probes(dir: &std::path::Path, target_port: u16) {
    let _ = std::fs::remove_file(dir.join(target_port.to_string()));
}

// The connection's source port is only in the tunnel's log at the close, after
// the probe is long gone, so the probe leaves its own port where the
// supervisor can find it. Written before the half-close, so the entry exists
// before any close line can.
fn register_probe(addr: &str, src_port: u16) {
    let Ok(sock) = addr.parse::<std::net::SocketAddr>() else {
        return;
    };
    if sock.ip() != std::net::Ipv4Addr::LOCALHOST {
        return;
    }
    if let Some(dir) = probes_dir() {
        register_probe_in(&dir, sock.port(), src_port);
    }
}

/// Append `src_port` to the ledger of `target_port`, dropping entries past
/// their time to live. Read-modify-write without a lock: two probes landing in
/// the same instant can lose one entry, which costs one extra `conn` line and
/// nothing else.
pub fn register_probe_in(dir: &std::path::Path, target_port: u16, src_port: u16) {
    let file = dir.join(target_port.to_string());
    let Ok(text) = std::fs::read_to_string(&file) else {
        return;
    };
    let now = unix_now();
    let mut kept: Vec<&str> = text
        .lines()
        .filter(|l| {
            l.split_once(' ')
                .and_then(|(_, t)| t.parse::<u64>().ok())
                .is_some_and(|t| t + PROBE_TTL_SECS >= now)
        })
        .collect();
    let entry = format!("{src_port} {now}");
    kept.push(&entry);
    let _ = crate::fsutil::write_atomic(&file, &(kept.join("\n") + "\n"));
}

/// Whether `src_port` is a recent probe of `target_port`.
pub fn is_probe_in(dir: &std::path::Path, target_port: u16, src_port: u16) -> bool {
    let Ok(text) = std::fs::read_to_string(dir.join(target_port.to_string())) else {
        return false;
    };
    let now = unix_now();
    text.lines().any(|l| {
        l.split_once(' ').is_some_and(|(p, t)| {
            p.parse::<u16>().ok() == Some(src_port)
                && t.parse::<u64>().is_ok_and(|t| t + PROBE_TTL_SECS >= now)
        })
    })
}

// A socket dropped while the peer's greeting is still unread closes with RST,
// and so does one closed just before a greeting still in flight arrives. Either
// way the peer reports a client error: gcloud logs a traceback for every probe
// and the tunnel's log fills with them. Half-close so the peer sees a FIN, then
// read until its own close arrives. Returns how long the far end took to say
// anything back, which is the round trip the probe reports.
async fn close_politely(stream: &mut tokio::net::TcpStream, budget: Duration) -> Close {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    if stream.shutdown().await.is_err() {
        return Close::NoAnswer;
    }
    let started = std::time::Instant::now();
    let mut first_byte = None;
    let mut closed = None;
    let drain = async {
        // Read on to EOF so nothing is left unread. Bytes are the far end's
        // answer; an EOF alone is its close relayed back, which says only that
        // something closed, so the caller weighs it against the log.
        let mut scratch = [0u8; 1024];
        while let Ok(read) = stream.read(&mut scratch).await {
            if read == 0 {
                closed = Some(started.elapsed());
                break;
            }
            first_byte.get_or_insert_with(|| started.elapsed());
        }
    };
    let _ = tokio::time::timeout(budget, drain).await;
    match (first_byte, closed) {
        (Some(rtt), _) => Close::Answered(rtt),
        (None, Some(rtt)) => Close::ClosedSilently(rtt),
        (None, None) => Close::NoAnswer,
    }
}

// A 4xx still proves the request reached the service; only 5xx and a failure
// to connect mean the tunnel is not carrying traffic
pub async fn http_probe(url: &str) -> HealthStatus {
    let client = match crate::http::client_builder().timeout(HTTP_TIMEOUT).build() {
        Ok(client) => client,
        Err(_) => return HealthStatus::Unknown,
    };
    match client.get(url).send().await {
        Ok(response) if response.status().is_server_error() => HealthStatus::Unhealthy,
        Ok(_) => HealthStatus::Healthy,
        Err(_) => HealthStatus::Unhealthy,
    }
}

/// How many clients an established-connection listing shows. Both ends of a
/// loopback connection carry the tunnel's port — the listener's accepted socket
/// and the client's own — and `lsof -iTCP:<port>` returns a row for each, so
/// counting rows reported one client as two. Only the row whose *local* side is
/// the port is the tunnel's end of it.
pub fn parse_lsof_established(text: &str, port: u16) -> u64 {
    let suffix = format!(":{port}");
    text.lines()
        .filter(|line| line.contains("ESTABLISHED"))
        .filter(|line| {
            line.split_whitespace()
                .find(|field| field.contains("->"))
                .and_then(|name| name.split("->").next())
                .is_some_and(|local| local.ends_with(&suffix))
        })
        .count() as u64
}

/// The same count as `parse_lsof_established`, for every port at once. The TUI
/// samples far more often than it renders, so one listing without a port
/// filter costs one process for the whole list rather than one per tunnel.
///
/// Keyed by the *local* port for the reason `parse_lsof_established` filters on
/// it: both ends of a loopback connection are in the listing, and only the row
/// whose local side is the tunnel's port is the tunnel's end of it. The client
/// ends land under their own ephemeral ports, which nobody looks up.
///
/// `exclude` leaves one process's sockets out, and the caller passes its own:
/// `tcp_probe` opens a connection to the very port being measured, and the
/// tunnel's end of that connection is ESTABLISHED on the tunnel's port.
/// `measure` keeps the probe out of its own count by reading before the probe
/// opens; a sampler on a clock of its own cannot, so it drops every row whose
/// peer is a socket of the excluded process instead.
pub fn parse_lsof_by_port(text: &str, exclude: Option<u32>) -> HashMap<u16, u64> {
    let rows: Vec<(&str, u32, &str, &str)> = established_rows(text).collect();
    let ours: std::collections::HashSet<&str> = match exclude {
        Some(pid) => rows
            .iter()
            .filter(|(_, owner, ..)| *owner == pid)
            .map(|(_, _, local, _)| *local)
            .collect(),
        None => std::collections::HashSet::new(),
    };
    let mut counts = HashMap::new();
    for (_, owner, local, peer) in rows {
        if exclude == Some(owner) || ours.contains(peer) {
            continue;
        }
        if let Some(port) = endpoint_port(local) {
            *counts.entry(port).or_insert(0) += 1;
        }
    }
    counts
}

// Who owns each established connection, and its two ends. The pid is the first
// numeric field: a command with a space in its name is escaped (`Slack\x20`),
// so no field but COMMAND can precede it - which is also why COMMAND is simply
// the first field.
fn established_rows(text: &str) -> impl Iterator<Item = (&str, u32, &str, &str)> {
    text.lines()
        .filter(|line| line.contains("ESTABLISHED"))
        .filter_map(|line| {
            let command = line.split_whitespace().next()?;
            let pid = line
                .split_whitespace()
                .find_map(|f| f.parse::<u32>().ok())?;
            let (local, peer) = line
                .split_whitespace()
                .find(|field| field.contains("->"))?
                .split_once("->")?;
            Some((command, pid, local, peer))
        })
}

/// A process holding connections to one local port, and how many.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub pid: u32,
    pub command: String,
    pub count: u64,
}

/// Who is holding a tunnel's connections open, worst offender first.
///
/// The holder is read off the *client* row, not the server row: every server
/// row belongs to the one ssh or gcloud the tunnel runs, so attributing by
/// local port would only ever name the tunnel itself. A client's row has the
/// tunnel's port as its *peer*.
///
/// Empty when nothing can be attributed - no `lsof`, an unparseable listing,
/// or a client on another machine, whose row exists only on that machine.
/// Naming nobody is correct there; naming a guess would not be.
pub fn parse_lsof_holders(text: &str, port: u16, exclude: Option<u32>) -> Vec<Holder> {
    let mut by_pid: HashMap<u32, (String, u64)> = HashMap::new();
    for (command, pid, _, peer) in established_rows(text) {
        if exclude == Some(pid) || endpoint_port(peer) != Some(port) {
            continue;
        }
        let entry = by_pid
            .entry(pid)
            .or_insert_with(|| (command.to_string(), 0));
        entry.1 += 1;
    }
    let mut holders: Vec<Holder> = by_pid
        .into_iter()
        .map(|(pid, (command, count))| Holder {
            pid,
            command,
            count,
        })
        .collect();
    // Ties broken by pid so the order is the same on every run; a message
    // that names a different process each time is not evidence of anything
    holders.sort_by(|a, b| b.count.cmp(&a.count).then(a.pid.cmp(&b.pid)));
    holders
}

/// [`parse_lsof_holders`] against the machine, excluding this process.
pub fn holders_for_port(port: u16) -> Vec<Holder> {
    lsof_listing()
        .map(|text| parse_lsof_holders(&text, port, Some(std::process::id())))
        .unwrap_or_default()
}

// `127.0.0.1:8443` and `[::1]:8443` both end in the port, so what follows the
// last colon is it either way
fn endpoint_port(endpoint: &str) -> Option<u16> {
    endpoint.rsplit(':').next()?.parse().ok()
}

/// Established connections per local port, for every tunnel in one process.
///
/// Empty when `lsof` is not there to ask, which is the Linux case: the caller
/// falls back to `active_connections`, whose own `ss` branch still answers per
/// port.
pub fn established_by_port() -> HashMap<u16, u64> {
    lsof_listing()
        .map(|text| parse_lsof_by_port(&text, Some(std::process::id())))
        .unwrap_or_default()
}

// Every established TCP connection on the machine, with no port filter: the
// filter saves lsof no work, and one listing is one process for the whole list.
//
// `+c 0` prints COMMAND whole. Without it lsof cuts the name to nine
// characters, so the process holding a tunnel's connections reads as
// `mcp-serve` - a name that matches nothing a person could then grep or kill.
// Widening the column does not disturb the counting parsers: a command with a
// space in it is escaped, so COMMAND is still one whitespace-separated field.
const LSOF_LISTING_ARGS: [&str; 5] = ["-nP", "+c", "0", "-iTCP", "-sTCP:ESTABLISHED"];

// A local tool that is missing, fails to start or outlasts its bound reads the
// same to every caller here: no answer, which each already treats as zero
// or `None`. The distinction is not worth a variant.
fn local_tool(cmd: std::process::Command, what: &str) -> Option<std::process::Output> {
    crate::proc::output_within_blocking(cmd, crate::proc::LOCAL_TOOL_BOUND, what).ok()
}

fn lsof_listing() -> Option<String> {
    let mut cmd = std::process::Command::new("lsof");
    cmd.args(LSOF_LISTING_ARGS);
    listing(&local_tool(cmd, "lsof")?)
}

// What a listing said, whatever it exited with. `lsof` exits 1 when nothing
// matched, and non-zero again when it merely warns about something it could
// not stat while still printing the rows it found: gating on the status
// discarded a real count.
fn listing(out: &std::process::Output) -> Option<String> {
    (!out.stdout.is_empty()).then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn parse_ss_established(text: &str) -> u64 {
    text.lines()
        .filter(|line| {
            let first = line.split_whitespace().next().unwrap_or_default();
            first == "ESTAB" || first == "ESTABLISHED"
        })
        .count() as u64
}

// How many clients are using the tunnel right now
pub fn active_connections(port: u16) -> u64 {
    let mut lsof = std::process::Command::new("lsof");
    lsof.args(["-nP", &format!("-iTCP:{port}"), "-sTCP:ESTABLISHED"]);
    if let Some(out) = local_tool(lsof, "lsof")
        && let Some(text) = listing(&out)
    {
        return parse_lsof_established(&text, port);
    }
    let mut ss = std::process::Command::new("ss");
    ss.args(["-tnH", "state", "established", &format!("sport = :{port}")]);
    if let Some(out) = local_tool(ss, "ss")
        && let Some(text) = listing(&out)
    {
        // `ss -H` drops the header, so every row counts
        let rows = text.lines().filter(|l| !l.trim().is_empty()).count() as u64;
        return rows.max(parse_ss_established(&text));
    }
    0
}

// What the pane reports as `active`: the most clients the sampler saw since
// the last tick, because a reading taken once every five seconds lands between
// two short requests and reports nothing of a busy tunnel. A port the sampler
// has no figure for is read directly, so the first tick, and a machine with no
// `lsof`, are no worse than before there was a sampler.
fn connections_for(peaks: Option<&HashMap<u16, u64>>, port: u16) -> u64 {
    peaks
        .and_then(|p| p.get(&port).copied())
        .unwrap_or_else(|| active_connections(port))
}

// `lsof` and `ps` are processes that can hang on a wedged filesystem, and a
// metrics round awaits them: run on the blocking pool, so a stuck one holds a
// pool thread rather than a worker that every other poller shares.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(f).await.ok()
}

// `ps -o etime=` prints MM:SS, HH:MM:SS or D-HH:MM:SS
pub fn parse_etime(text: &str) -> Option<Duration> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let (days, clock) = match text.split_once('-') {
        Some((days, clock)) => (days.parse::<u64>().ok()?, clock),
        None => (0, text),
    };
    let parts: Vec<&str> = clock.split(':').collect();
    let (hours, minutes, seconds) = match parts.as_slice() {
        [m, s] => (0, m.parse::<u64>().ok()?, s.parse::<u64>().ok()?),
        [h, m, s] => (
            h.parse::<u64>().ok()?,
            m.parse::<u64>().ok()?,
            s.parse::<u64>().ok()?,
        ),
        _ => return None,
    };
    Some(Duration::from_secs(
        days * 86_400 + hours * 3_600 + minutes * 60 + seconds,
    ))
}

pub fn process_uptime(pid: u32) -> Option<Duration> {
    let mut cmd = std::process::Command::new("ps");
    cmd.args(["-o", "etime=", "-p", &pid.to_string()]);
    let out = local_tool(cmd, "ps")?;
    if !out.status.success() {
        return None;
    }
    parse_etime(&String::from_utf8_lossy(&out.stdout))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TunnelMetrics {
    // How long the far end took to answer, not how long the local accept took
    pub latency: Option<Duration>,
    pub active_connections: u64,
    pub uptime: Option<Duration>,
    pub restarts: u32,
    pub lb: Option<LbStats>,
    pub available: bool,
    // What the probe that took `latency` says about the tunnel, so the health
    // round need not open a second IAP connection to ask again. None when no
    // probe ran.
    pub health: Option<HealthStatus>,
}

pub async fn collect_metrics(
    cfg: &Config,
    t: &PersistentTunnel,
    include_lb: bool,
    peaks: Option<&HashMap<u16, u64>>,
    probe: bool,
) -> TunnelMetrics {
    let label = daemon::platform_label(&t.account_name, &t.name);
    let status = daemon::status(&label).await;
    let runtime = daemon::runtime_info(&label).await;
    let trail = Trail::of(t);
    measure(cfg, t, include_lb, status, runtime, peaks, &trail, probe).await
}

// An unmanaged tunnel has no service to ask: discovery saw the process, and
// `ps` already gave the pid its uptime is read from. Nothing restarts it, so a
// restart count would be a number gtunnel invented.
pub async fn collect_unmanaged(
    cfg: &Config,
    t: &PersistentTunnel,
    pid: u32,
    peaks: Option<&HashMap<u16, u64>>,
    probe: bool,
) -> TunnelMetrics {
    collect_unmanaged_at(cfg, t, pid, peaks, &Trail::of(t), probe).await
}

// The trail is a parameter so a test can hand it a log and a marker of its own
// rather than reading whatever the user's config directory holds
pub(crate) async fn collect_unmanaged_at(
    cfg: &Config,
    t: &PersistentTunnel,
    pid: u32,
    peaks: Option<&HashMap<u16, u64>>,
    trail: &Trail,
    probe: bool,
) -> TunnelMetrics {
    let runtime = daemon::RuntimeInfo {
        pid: Some(pid),
        restarts: 0,
    };
    measure(
        cfg,
        t,
        false,
        TunnelStatus::Running,
        runtime,
        peaks,
        trail,
        probe,
    )
    .await
}

// One tunnel's load balancer traffic. The client is a parameter so a round can
// hand every tunnel of an account the same one.
async fn lb_stats(
    client: &GcpClient,
    acct: &crate::config::Account,
    tunnel: &str,
) -> Option<LbStats> {
    let backend = crate::expose::naming::Names::new(&acct.name).backend(tunnel);
    monitoring::lb_request_stats(client, &acct.project, &backend, LB_WINDOW_MINUTES)
        .await
        .ok()
}

// `probe` false reads what costs nothing (uptime, restarts, clients) and
// leaves the latency and the verdict to the last round that probed
#[allow(clippy::too_many_arguments)]
async fn measure(
    cfg: &Config,
    t: &PersistentTunnel,
    include_lb: bool,
    status: TunnelStatus,
    runtime: daemon::RuntimeInfo,
    peaks: Option<&HashMap<u16, u64>>,
    trail: &Trail,
    probe: bool,
) -> TunnelMetrics {
    let mut metrics = TunnelMetrics {
        restarts: runtime.restarts,
        uptime: match runtime.pid {
            Some(pid) => blocking(move || process_uptime(pid)).await.flatten(),
            None => None,
        },
        available: status == TunnelStatus::Running,
        ..TunnelMetrics::default()
    };

    match &t.spec {
        TunnelSpec::Access { local_port, .. } => {
            // Read before the probe opens its own socket, so the probe is
            // never one of the clients it reports
            let port = *local_port;
            let peaks = peaks.cloned();
            metrics.active_connections = blocking(move || connections_for(peaks.as_ref(), port))
                .await
                .unwrap_or(0);
            if !probe {
                return metrics;
            }
            let addr = format!("127.0.0.1:{local_port}");
            let answer = probe_access_port(t.is_socks(), &addr, trail.timeout, &trail.log).await;
            metrics.health = Some(classify_probe(answer, &trail.log, trail.marker.as_deref()));
            if let Some(rtt) = answer {
                metrics.latency = Some(rtt);
            } else {
                metrics.available = false;
            }
        }
        TunnelSpec::Expose { hostname, .. } => {
            if include_lb && let Ok(acct) = cfg.get_account(Some(&t.account_name)) {
                // The account's one client: a round over several public
                // tunnels asks Google for one token, not one each
                let client = crate::gcp::client::session_client(acct);
                metrics.lb = lb_stats(&client, acct, &t.name).await;
            }
            let probe = http_probe(&format!("https://{hostname}")).await;
            metrics.available = metrics.available && probe == HealthStatus::Healthy;
            metrics.health = Some(probe);
        }
    }

    metrics
}

// A fixed-length window of samples, for the TUI's sparkline
#[derive(Debug, Clone, Default)]
pub struct MetricsHistory {
    capacity: usize,
    samples: VecDeque<u64>,
}

impl MetricsHistory {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            samples: VecDeque::new(),
        }
    }

    pub fn record(&mut self, value: u64) {
        if self.samples.len() == self.capacity {
            self.samples.pop_front();
        }
        self.samples.push_back(value);
    }

    pub fn samples(&self) -> Vec<u64> {
        self.samples.iter().copied().collect()
    }

    pub fn peak(&self) -> u64 {
        self.samples.iter().copied().max().unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }
}

/// Loopback peers shared by the probe and the TUI tests, each standing for a
/// real thing on the far side of a tunnel.
#[cfg(test)]
pub(crate) mod testing {
    use std::net::SocketAddr;

    /// A listener nothing has accepted from yet: the local end of a tunnel that
    /// gcloud has opened, for a test that decides for itself what happens next.
    pub(crate) async fn bound() -> (tokio::net::TcpListener, SocketAddr) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        (listener, addr)
    }

    /// A peer that accepts every connection and holds it, saying nothing and
    /// never closing: a wedged tunnel, or a foreign process holding the port.
    /// It loops because a caller may probe it more than once, and a second
    /// connection left in the backlog would pass for the wrong reason.
    pub(crate) async fn stalled_peer() -> SocketAddr {
        let (listener, addr) = bound().await;
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });
        addr
    }

    /// A peer that accepts every connection and drops it at once: a service
    /// that speaks last, so its close is the only answer it ever gives.
    pub(crate) async fn closing_peer() -> SocketAddr {
        let (listener, addr) = bound().await;
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                drop(sock);
            }
        });
        addr
    }

    /// An address with nothing listening: what a connect meets when gcloud's
    /// local listener is gone. The port is free to be taken again between the
    /// drop and the connect; that race is accepted, as it was at each copy.
    pub(crate) fn refused_addr() -> SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.local_addr().expect("addr")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn dev_account() -> crate::config::Account {
        crate::config::Account {
            name: "dev".into(),
            gcloud_configuration: "dev".into(),
            project: "example-dev-1a2b".into(),
            default_zone: "europe-west1-b".into(),
            impersonate_service_account: None,
            credential_file: None,
            expose: None,
        }
    }

    // One `gcloud auth print-access-token` is a Python start that reads the
    // credential store; three public tunnels must not start three per round
    #[tokio::test]
    async fn a_load_balancer_round_over_three_public_tunnels_fetches_one_token() {
        use crate::gcp::client::ClientPool;
        use crate::gcp::client::IssuedToken;
        use crate::gcp::{Endpoints, TokenSource};
        use std::sync::Arc;

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/projects/example-dev-1a2b/timeSeries"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        let acct = dev_account();
        // Three tokens queued; a client that went back for more would use them
        let issued = |t: &str| IssuedToken {
            token: t.into(),
            valid_for: None,
        };
        let queue = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
            issued("one"),
            issued("two"),
            issued("three"),
        ])));
        let pool = ClientPool::default();
        let make = |_: &crate::config::Account| {
            GcpClient::new(
                TokenSource::Sequence(queue.clone()),
                Endpoints::single(&server.uri()),
            )
        };

        let (a, b, c) = (
            pool.client(&acct, make),
            pool.client(&acct, make),
            pool.client(&acct, make),
        );
        let round = tokio::join!(
            lb_stats(&a, &acct, "web"),
            lb_stats(&b, &acct, "api"),
            lb_stats(&c, &acct, "docs"),
        );

        assert!(round.0.is_some() && round.1.is_some() && round.2.is_some());
        assert_eq!(queue.lock().unwrap().len(), 2, "one token for the round");
        assert!(Arc::ptr_eq(&a, &b) && Arc::ptr_eq(&b, &c), "one client");
    }

    // Sharing the client must not share a token that is about to die: the
    // pooled client keeps #374's expiry margin
    #[tokio::test]
    async fn a_pooled_clients_token_near_expiry_is_fetched_again() {
        use crate::gcp::client::{ClientPool, IssuedToken};
        use crate::gcp::{Endpoints, TokenSource};
        use std::sync::Arc;

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/projects/example-dev-1a2b/timeSeries"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        let acct = dev_account();
        // 200 s left is inside the five-minute margin, so it is never reusable
        let queue = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
            IssuedToken {
                token: "dying".into(),
                valid_for: Some(Duration::from_secs(200)),
            },
            IssuedToken {
                token: "fresh".into(),
                valid_for: None,
            },
        ])));
        let pool = ClientPool::default();
        let make = |_: &crate::config::Account| {
            GcpClient::new(
                TokenSource::Sequence(queue.clone()),
                Endpoints::single(&server.uri()),
            )
        };
        for name in ["web", "api", "docs"] {
            let client = pool.client(&acct, make);
            assert!(lb_stats(&client, &acct, name).await.is_some());
        }
        assert!(
            queue.lock().unwrap().is_empty(),
            "the second call refetched"
        );
    }

    #[tokio::test]
    async fn an_edited_account_gets_a_new_client_not_the_old_ones_token() {
        use crate::gcp::client::ClientPool;
        use crate::gcp::{Endpoints, TokenSource};
        let acct = dev_account();
        let moved = crate::config::Account {
            project: "example-dev-9z9z".into(),
            ..acct.clone()
        };
        let pool = ClientPool::default();
        let make = |_: &crate::config::Account| {
            GcpClient::new(
                TokenSource::Static("tok".into()),
                Endpoints::single("http://127.0.0.1:9"),
            )
        };
        let before = pool.client(&acct, make);
        assert!(std::sync::Arc::ptr_eq(&before, &pool.client(&acct, make)));
        assert!(!std::sync::Arc::ptr_eq(&before, &pool.client(&moved, make)));
    }

    // A probe with no tunnel behind it: no log, so a silent close is an answer
    async fn bare_probe(addr: &str, timeout: Duration) -> Option<Duration> {
        probe_tunnel(addr, timeout, Path::new("")).await
    }

    // A peer that accepts, waits `after`, runs `then`, and closes without
    // writing a byte: what gcloud's listener does when IAP refuses, and what a
    // server that speaks last does once the half-close reaches it
    async fn silent_peer(after: Duration, then: impl FnOnce() + Send + 'static) -> String {
        let (listener, addr) = testing::bound().await;
        let addr = addr.to_string();
        tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept");
            tokio::time::sleep(after).await;
            then();
            drop(sock);
        });
        addr
    }

    fn log_with(initial: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "gtunnel-probe-{}-{}.log",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, initial).expect("write log");
        path
    }

    fn append(path: &Path, line: &str) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .expect("open log");
        writeln!(f, "{line}").expect("append");
    }

    const IAP_REFUSAL: &str =
        "ERROR: (gcloud.compute.start-iap-tunnel) Error while connecting [4033: 'not authorized'].";

    #[tokio::test]
    async fn a_peer_with_a_banner_is_answered_whatever_the_log_says() {
        use tokio::io::AsyncWriteExt;
        let log = log_with("");
        let (listener, addr) = testing::bound().await;
        let addr = addr.to_string();
        let writer = log.clone();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            append(&writer, IAP_REFUSAL);
            let _ = sock.write_all(b"SSH-2.0-OpenSSH_10.0p2\r\n").await;
        });
        assert!(probe_tunnel(&addr, TCP_TIMEOUT, &log).await.is_some());
    }

    // The case that reported a refused tunnel as healthy: gcloud accepted, IAP
    // said no, gcloud logged it and closed, and the probe saw only an EOF
    #[tokio::test]
    async fn a_silent_close_after_a_logged_refusal_is_not_healthy() {
        let log = log_with("old line\n");
        let writer = log.clone();
        let addr = silent_peer(Duration::ZERO, move || append(&writer, IAP_REFUSAL)).await;
        assert_eq!(probe_tunnel(&addr, TCP_TIMEOUT, &log).await, None);
    }

    // The refusal can land just after the socket closes, through the log pipe
    #[tokio::test]
    async fn a_refusal_logged_just_after_the_close_is_still_seen() {
        let log = log_with("");
        let writer = log.clone();
        let addr = silent_peer(Duration::ZERO, move || {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(60));
                append(&writer, IAP_REFUSAL);
            });
        })
        .await;
        assert_eq!(probe_tunnel(&addr, TCP_TIMEOUT, &log).await, None);
    }

    // Postgres, Redis and HTTP wait for the client, so a probe that sends
    // nothing gets an EOF and no bytes from a perfectly healthy service
    #[tokio::test]
    async fn a_silent_close_with_a_quiet_log_is_a_server_that_speaks_last() {
        let log = log_with("");
        let addr = silent_peer(Duration::ZERO, || {}).await;
        assert!(probe_tunnel(&addr, TCP_TIMEOUT, &log).await.is_some());

        let log = log_with("");
        let writer = log.clone();
        let addr = silent_peer(Duration::ZERO, move || {
            append(&writer, "conn 127.0.0.1:50000 closed");
        })
        .await;
        assert!(
            probe_tunnel(&addr, TCP_TIMEOUT, &log).await.is_some(),
            "an unrelated line was read as a refusal"
        );
    }

    // Only what the log gained during the probe counts: yesterday's refusal
    // belongs to yesterday's tunnel
    #[tokio::test]
    async fn a_refusal_already_in_the_log_before_the_probe_is_not_this_probe() {
        let log = log_with(&format!("{IAP_REFUSAL}\n"));
        let addr = silent_peer(Duration::ZERO, || {}).await;
        assert!(probe_tunnel(&addr, TCP_TIMEOUT, &log).await.is_some());
    }

    #[tokio::test]
    async fn a_jump_tunnel_whose_channel_failed_to_open_is_not_healthy() {
        let log = log_with("");
        let writer = log.clone();
        let addr = silent_peer(Duration::ZERO, move || {
            append(
                &writer,
                "channel 3: open failed: connect failed: Connection refused",
            );
        })
        .await;
        assert_eq!(probe_tunnel(&addr, TCP_TIMEOUT, &log).await, None);
    }

    #[test]
    fn what_counts_as_a_refusal_line() {
        let table: &[(&str, bool)] = &[
            (IAP_REFUSAL, true),
            (
                "Error while connecting [4003: 'failed to connect to backend']",
                true,
            ),
            ("ERROR: Reauthentication required.", true),
            ("Please run: gcloud auth login", true),
            (
                "channel 3: open failed: connect failed: Connection refused",
                true,
            ),
            ("bind [127.0.0.1]:3379: Address already in use", false),
            ("Too many open files", false),
            ("Install NumPy for gcloud", false),
            ("conn 127.0.0.1:50000 closed", false),
            ("conn 127.0.0.1:4033 closed", false),
            ("Testing if tunnel connection works.", false),
            ("", false),
        ];
        for (line, expected) in table {
            assert_eq!(is_refusal(line), *expected, "line: {line:?}");
        }
    }

    // The IAP and auth entries of `diagnose_log_line` are what a refusal is,
    // so a hint added there for one of them must not silently stop counting
    #[test]
    fn every_iap_and_auth_hint_of_the_diagnosis_table_is_a_refusal() {
        for line in [
            "[4003: x]",
            "[4033: x]",
            "Reauthentication required",
            "gcloud auth login",
        ] {
            assert!(
                crate::tunnel::diagnose_log_line(line, false).is_some(),
                "{line}"
            );
            assert!(is_refusal(line), "{line}");
        }
    }

    // A tunnel's own health check must not look like a client crash to the
    // process on the other end: a socket dropped with the peer's greeting
    // still unread closes with RST, and gcloud logs a traceback per probe
    #[tokio::test]
    async fn tcp_probe_leaves_the_peer_with_a_clean_eof() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (listener, addr) = testing::bound().await;
        let addr = addr.to_string();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            // Every SSH server greets before the client says anything
            sock.write_all(b"SSH-2.0-OpenSSH_10.0p2 Debian-7\r\n")
                .await
                .expect("banner");
            let mut buf = [0u8; 64];
            sock.read(&mut buf).await
        });

        assert!(
            bare_probe(&addr, TCP_TIMEOUT).await.is_some(),
            "the probe did not connect"
        );

        let observed = server.await.expect("server task");
        match observed {
            Ok(0) => {}
            other => panic!("peer saw {other:?} instead of a clean EOF"),
        }
    }

    // Accepting a connection on the loopback port proves nothing: gcloud's
    // listener accepts whether or not IAP, the bastion or the network are
    // reachable. What the probe reports has to be the far end's own answer,
    // which costs a round trip through the tunnel
    #[tokio::test]
    async fn the_latency_reported_is_the_far_end_answering() {
        let measured = bare_probe(&slow_greeter().await.to_string(), TCP_TIMEOUT)
            .await
            .expect("the peer greeted, so the probe has a measurement");
        assert!(
            measured >= Duration::from_millis(300),
            "reported {measured:?}, which is the local accept rather than the round trip"
        );
    }

    // A listener with nothing behind it accepts and then says nothing at all:
    // the case that reported `Health: OK Latency: 2 ms` for a port held by a
    // foreign process
    #[tokio::test]
    async fn a_peer_that_never_answers_is_not_a_working_tunnel() {
        let addr = testing::stalled_peer().await.to_string();

        assert_eq!(
            bare_probe(&addr, Duration::from_millis(300)).await,
            None,
            "a port that answers nothing was reported as a live tunnel"
        );
    }

    // A silent service is still reachable: its close crossed the tunnel, so the
    // round trip is measurable even though no greeting ever came
    #[tokio::test]
    async fn a_peer_that_only_closes_still_answers() {
        let addr = testing::closing_peer().await.to_string();

        assert!(
            bare_probe(&addr, TCP_TIMEOUT).await.is_some(),
            "a reachable service that does not greet was reported as down"
        );
    }

    // A peer that greets a round trip after the probe half-closes, the way a
    // bastion behind an IAP tunnel does
    async fn slow_greeter() -> std::net::SocketAddr {
        use tokio::io::AsyncWriteExt;

        let (listener, addr) = testing::bound().await;
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            // What an IAP tunnel to a bastion measures: ~260 ms to first byte
            tokio::time::sleep(Duration::from_millis(300)).await;
            let _ = sock.write_all(b"SSH-2.0-OpenSSH_10.0p2 Debian-7\r\n").await;
        });
        addr
    }

    // Closing cleanly costs a round trip of its own, and the probe that can
    // afford to wait that long is the one that said how long it would wait: a
    // close that gives up first leaves the greeting arriving at a closed
    // socket, which answers with RST — the client error gcloud logs per probe
    #[tokio::test]
    async fn closing_waits_as_long_as_the_probe_was_given() {
        let mut patient = tokio::net::TcpStream::connect(slow_greeter().await)
            .await
            .expect("the probe did not connect");
        assert!(
            matches!(
                close_politely(&mut patient, TCP_TIMEOUT).await,
                Close::Answered(_)
            ),
            "closed before the peer's greeting and its own close arrived"
        );

        let mut hasty = tokio::net::TcpStream::connect(slow_greeter().await)
            .await
            .expect("the probe did not connect");
        assert!(
            close_politely(&mut hasty, Duration::from_millis(50)).await == Close::NoAnswer,
            "a close given 50 ms reported an answer 300 ms away, so the budget is not the caller's"
        );
    }

    #[test]
    fn etime_parses_every_ps_format() {
        assert_eq!(parse_etime("05:06"), Some(Duration::from_secs(306)));
        assert_eq!(parse_etime("01:05:06"), Some(Duration::from_secs(3906)));
        assert_eq!(parse_etime("1-02:03:04"), Some(Duration::from_secs(93_784)));
        assert_eq!(parse_etime("  05:06  "), Some(Duration::from_secs(306)));
    }

    #[test]
    fn etime_rejects_what_it_cannot_read() {
        assert_eq!(parse_etime(""), None);
        assert_eq!(parse_etime("not-a-time"), None);
    }

    #[test]
    fn lsof_counts_only_established_rows() {
        let fixture = "\
gcloud 123 me 7u IPv4 0x1 0t0 TCP 127.0.0.1:15432->127.0.0.1:52001 (ESTABLISHED)
gcloud 123 me 8u IPv4 0x2 0t0 TCP 127.0.0.1:15432->127.0.0.1:52002 (ESTABLISHED)
gcloud 123 me 9u IPv4 0x3 0t0 TCP 127.0.0.1:15432->127.0.0.1:52003 (ESTABLISHED)
gcloud 123 me 6u IPv4 0x4 0t0 TCP 127.0.0.1:15432 (LISTEN)
";
        assert_eq!(parse_lsof_established(fixture, 15432), 3);
    }

    // Both ends of a loopback connection carry the same port, so `lsof -iTCP:8443`
    // returns two rows for one client and the count read double
    #[test]
    fn one_loopback_client_counts_once() {
        let real = "\
COMMAND   PID    USER   FD   TYPE             DEVICE SIZE/OFF NODE NAME
ssh      2146     you    8u  IPv4 0x3a6c8252f144aa71      0t0  TCP 127.0.0.1:8443->127.0.0.1:64306 (ESTABLISHED)
Python  12253     you    3u  IPv4 0xc78928f83ee41eb7      0t0  TCP 127.0.0.1:64306->127.0.0.1:8443 (ESTABLISHED)
";
        assert_eq!(parse_lsof_established(real, 8443), 1);
    }

    // A client on another machine reaching a tunnel bound to all interfaces has
    // only one row, and it is still one connection
    #[test]
    fn a_remote_client_counts_once() {
        let text = "ssh 2146 you 8u IPv4 0x1 0t0 TCP 10.0.0.2:8443->10.0.0.9:51234 (ESTABLISHED)\n";
        assert_eq!(parse_lsof_established(text, 8443), 1);
    }

    // One listing covers every tunnel on the machine, so the parser tells the
    // ports apart itself. Both loopback ends of a connection are in it, and
    // only the row whose *local* side is the tunnel's port is the tunnel's end
    #[test]
    fn one_listing_counts_every_port_by_its_local_side() {
        let counts = parse_lsof_by_port(TWO_TUNNELS, None);
        assert_eq!(
            counts.get(&8443).copied(),
            Some(2),
            "one IPv4 client and one IPv6 client reach the same tunnel"
        );
        assert_eq!(counts.get(&15432).copied(), Some(1));
        assert_eq!(
            counts.get(&5432).copied(),
            None,
            "a port that only listens carries no client"
        );
    }

    // gtunnel's own probe opens a connection to the tunnel it is measuring, and
    // the tunnel's end of that connection is ESTABLISHED on the tunnel's port.
    // `measure` reads the count before the probe opens so it never counts
    // itself; a sampler on its own clock cannot, so it drops whatever answers a
    // socket of this process instead
    #[test]
    fn a_sample_does_not_count_gtunnels_own_probe() {
        let probed = format!(
            "{TWO_TUNNELS}\
gtunnel  9100     you    9u  IPv4 0x7              0t0  TCP 127.0.0.1:52999->127.0.0.1:8443 (ESTABLISHED)
ssh      2146     you   11u  IPv4 0x8              0t0  TCP 127.0.0.1:8443->127.0.0.1:52999 (ESTABLISHED)
"
        );
        assert_eq!(
            parse_lsof_by_port(&probed, None).get(&8443).copied(),
            Some(3),
            "the listing has both ends of the probe's connection in it"
        );
        let counts = parse_lsof_by_port(&probed, Some(9100));
        assert_eq!(
            counts.get(&8443).copied(),
            Some(2),
            "the probe counted itself as a third client"
        );
        assert_eq!(
            counts.get(&52999).copied(),
            None,
            "the probe's own end of it is gone too"
        );
    }

    // What the sampler reads: two tunnels, each with a client of its own, plus
    // a port that only listens
    // One client holding many connections is the shape that exhausts a
    // tunnel's descriptors, so the answer has to name it, not just count it.
    // The holder is on the *client* row: every server row belongs to ssh.
    const ONE_HOG: &str = "\
COMMAND            PID    USER   FD   TYPE             DEVICE SIZE/OFF NODE NAME
ssh               2146     you    8u  IPv4 0x1              0t0  TCP 127.0.0.1:8443->127.0.0.1:64301 (ESTABLISHED)
connection-hog   19191     you   23u  IPv4 0x2              0t0  TCP 127.0.0.1:64301->127.0.0.1:8443 (ESTABLISHED)
ssh               2146     you    9u  IPv4 0x3              0t0  TCP 127.0.0.1:8443->127.0.0.1:64302 (ESTABLISHED)
connection-hog   19191     you   24u  IPv4 0x4              0t0  TCP 127.0.0.1:64302->127.0.0.1:8443 (ESTABLISHED)
ssh               2146     you   10u  IPv4 0x5              0t0  TCP 127.0.0.1:8443->127.0.0.1:64303 (ESTABLISHED)
connection-hog   19191     you   25u  IPv4 0x6              0t0  TCP 127.0.0.1:64303->127.0.0.1:8443 (ESTABLISHED)
ssh               2146     you   11u  IPv4 0x7              0t0  TCP 127.0.0.1:8443->127.0.0.1:64304 (ESTABLISHED)
kubectl           2200     you    3u  IPv4 0x8              0t0  TCP 127.0.0.1:64304->127.0.0.1:8443 (ESTABLISHED)
ssh               2148     you   12u  IPv4 0x9              0t0  TCP 127.0.0.1:15432->127.0.0.1:64305 (ESTABLISHED)
psql              2400     you    4u  IPv4 0xa              0t0  TCP 127.0.0.1:64305->127.0.0.1:15432 (ESTABLISHED)
";

    #[test]
    fn the_holder_of_a_ports_connections_is_named_with_its_count() {
        let holders = parse_lsof_holders(ONE_HOG, 8443, None);
        assert_eq!(holders[0].command, "connection-hog");
        assert_eq!(holders[0].pid, 19191);
        assert_eq!(holders[0].count, 3);
    }

    // `lsof` truncates COMMAND to nine characters without `+c 0`, so the
    // culprit reads `connecti` and a `pgrep` for it finds nothing. The
    // listing asks for the full name; the parser must not re-truncate it.
    #[test]
    fn a_command_longer_than_lsofs_default_column_is_kept_whole() {
        assert!(
            parse_lsof_holders(ONE_HOG, 8443, None)[0].command.len() > 9,
            "the name is what someone types into pgrep"
        );
    }

    // The fixture above cannot catch a truncated name, because a fixture is
    // whatever it was written to be. Only the flag we hand lsof can
    #[test]
    fn the_listing_asks_lsof_for_whole_command_names() {
        let args = super::LSOF_LISTING_ARGS;
        let width = args
            .iter()
            .position(|arg| *arg == "+c")
            .expect("lsof truncates COMMAND to nine characters unless asked otherwise");
        assert_eq!(
            args.get(width + 1),
            Some(&"0"),
            "+c takes the column width, and 0 is the whole name"
        );
    }

    // The message names one process, so the worst offender has to be the one
    // it names
    #[test]
    fn holders_are_ordered_so_the_worst_offender_is_first() {
        let holders = parse_lsof_holders(ONE_HOG, 8443, None);
        assert_eq!(holders.len(), 2, "{holders:?}");
        assert_eq!(holders[0].command, "connection-hog");
        assert_eq!(holders[1].command, "kubectl");
        assert_eq!(holders[1].count, 1);
    }

    // Only the port asked about: a second tunnel's clients are not holding
    // this one's descriptors
    #[test]
    fn a_holder_of_another_port_is_not_a_holder_of_this_one() {
        let holders = parse_lsof_holders(ONE_HOG, 15432, None);
        assert_eq!(holders.len(), 1, "{holders:?}");
        assert_eq!(holders[0].command, "psql");
    }

    // The probe connects to the very port it is attributing, so gtunnel would
    // otherwise appear in its own accusation
    #[test]
    fn gtunnels_own_probe_is_never_named_as_a_holder() {
        let probed = format!(
            "{ONE_HOG}\
gtunnel           9100     you    9u  IPv4 0xb              0t0  TCP 127.0.0.1:52999->127.0.0.1:8443 (ESTABLISHED)
ssh               2146     you   13u  IPv4 0xc              0t0  TCP 127.0.0.1:8443->127.0.0.1:52999 (ESTABLISHED)
"
        );
        assert!(
            parse_lsof_holders(&probed, 8443, None)
                .iter()
                .any(|h| h.pid == 9100),
            "without the exclusion the probe is in the listing"
        );
        let holders = parse_lsof_holders(&probed, 8443, Some(9100));
        assert!(holders.iter().all(|h| h.pid != 9100), "{holders:?}");
    }

    // A machine without lsof must degrade, not invent a culprit
    #[test]
    fn nothing_parseable_names_nobody() {
        assert!(parse_lsof_holders("", 8443, None).is_empty());
        assert!(parse_lsof_holders("lsof: command not found", 8443, None).is_empty());
    }

    const TWO_TUNNELS: &str = "\
COMMAND   PID    USER   FD   TYPE             DEVICE SIZE/OFF NODE NAME
ssh      2146     you    8u  IPv4 0x1              0t0  TCP 127.0.0.1:8443->127.0.0.1:64306 (ESTABLISHED)
kubectl  2200     you    3u  IPv4 0x2              0t0  TCP 127.0.0.1:64306->127.0.0.1:8443 (ESTABLISHED)
ssh      2146     you    9u  IPv6 0x3              0t0  TCP [::1]:8443->[::1]:64813 (ESTABLISHED)
mongosh  2300     you    5u  IPv6 0x4              0t0  TCP [::1]:64813->[::1]:8443 (ESTABLISHED)
ssh      2148     you   10u  IPv4 0x5              0t0  TCP 127.0.0.1:15432->127.0.0.1:51234 (ESTABLISHED)
ssh      2150     you    7u  IPv4 0x6              0t0  TCP 127.0.0.1:5432 (LISTEN)
";

    // ---- the credential tail, the restart watch, the probe ledger ----

    fn log_with_a_credential_line_followed_by(
        filler_bytes: usize,
    ) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("tunnel.log");
        let mut text = String::from("ERROR: Reauthentication required.\n");
        // Lines of a hundred bytes, none of which is a failure
        for _ in 0..filler_bytes / 100 {
            text.push_str(&format!("{}\n", "x".repeat(99)));
        }
        std::fs::write(&log, text).expect("write log");
        (dir, log)
    }

    #[test]
    fn a_credential_line_two_kib_from_the_end_of_the_log_is_still_read() {
        let (_dir, log) = log_with_a_credential_line_followed_by(2_000);
        assert_eq!(failed_health(&log, None), HealthStatus::AuthExpired);
    }

    #[test]
    fn a_credential_line_beyond_the_eight_kib_tail_is_not_read() {
        let (_dir, log) = log_with_a_credential_line_followed_by(9_000);
        assert_eq!(failed_health(&log, None), HealthStatus::Unhealthy);
    }

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 + secs)
    }

    #[test]
    fn a_count_that_stays_where_it_was_is_not_a_reinstall() {
        let mut w = RestartWatch::default();
        assert!(!w.observe(at(0), 0));
        assert!(!w.observe(at(10), 2));
        // The same count again: the old samples are still the baseline
        assert!(!w.observe(at(20), 2));
        assert!(
            w.observe(at(30), 3),
            "three restarts since the first sample"
        );
    }

    #[test]
    fn a_sample_exactly_one_window_old_is_still_the_baseline() {
        let mut w = RestartWatch::default();
        assert!(!w.observe(at(0), 0));
        assert!(!w.observe(at(10), 1));
        // The second sample is now exactly CRASH_WINDOW old, and a sample is
        // dropped only once it is older than that
        let edge = 10 + CRASH_WINDOW.as_secs();
        assert!(w.observe(at(edge), 3));
        // A second later it is older, and the baseline moves up to it
        let mut w = RestartWatch::default();
        assert!(!w.observe(at(0), 0));
        assert!(!w.observe(at(10), 1));
        assert!(!w.observe(at(edge + 1), 3));
    }

    #[test]
    fn probes_register_under_the_run_directory_of_the_config() {
        let cfg = crate::config::testing::TempConfigDir::new();
        assert_eq!(probes_dir(), Some(cfg.path().join("run").join("probes")));
    }

    #[test]
    fn a_probe_of_a_watched_local_port_leaves_its_source_port_for_the_supervisor() {
        let _cfg = crate::config::testing::TempConfigDir::new();
        let dir = probes_dir().expect("dir");
        watch_probes(&dir, 18443).expect("watch");
        register_probe("127.0.0.1:18443", 51234);
        assert!(is_probe_in(&dir, 18443, 51234));
        // An address that is not this machine's is nobody's ledger
        watch_probes(&dir, 18444).expect("watch");
        register_probe("10.0.0.10:18444", 51235);
        assert!(!is_probe_in(&dir, 18444, 51235));
        // And a port no supervisor watches writes nothing anywhere
        register_probe("127.0.0.1:18445", 51236);
        assert!(!dir.join("18445").exists());
    }

    #[test]
    fn the_ledger_keeps_a_fresh_entry_and_drops_one_past_its_time_to_live() {
        let dir = tempfile::tempdir().expect("tempdir");
        watch_probes(dir.path(), 9000).expect("watch");
        let now = unix_now();
        std::fs::write(
            dir.path().join("9000"),
            format!("1111 {now}\n2222 {}\n", now - 100),
        )
        .expect("write");
        register_probe_in(dir.path(), 9000, 3333);
        let text = std::fs::read_to_string(dir.path().join("9000")).expect("read");
        let ports: Vec<&str> = text
            .lines()
            .filter_map(|l| l.split_once(' ').map(|x| x.0))
            .collect();
        assert_eq!(ports, ["1111", "3333"], "{text}");
    }

    #[test]
    fn a_local_tool_that_runs_answers_with_its_output_and_one_that_cannot_start_does_not() {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "printf hello"]);
        let out = local_tool(cmd, "sh").expect("answered");
        assert_eq!(out.stdout, b"hello");
        assert!(local_tool(std::process::Command::new("/nonexistent/tool"), "x").is_none());
    }

    #[tokio::test]
    async fn blocking_work_comes_back_to_the_caller() {
        assert_eq!(blocking(|| 7).await, Some(7));
    }

    // ---- measure ----

    fn access_tunnel(local_port: u16) -> PersistentTunnel {
        PersistentTunnel {
            name: "demo".to_string(),
            account_name: "dev".to_string(),
            auto_start: false,
            spec: TunnelSpec::Access {
                target: crate::state::AccessTarget::Instance {
                    instance: "bastion".to_string(),
                    zone: "europe-west1-b".to_string(),
                },
                remote_port: 22,
                local_port,
            },
        }
    }

    fn silent_trail() -> Trail {
        Trail {
            log: std::path::PathBuf::new(),
            marker: None,
            timeout: Duration::from_millis(200),
        }
    }

    #[tokio::test]
    async fn a_round_reports_the_restarts_the_availability_and_the_clients_it_was_given() {
        let t = access_tunnel(18080);
        let peaks = HashMap::from([(18080u16, 4u64)]);
        let running = measure(
            &Config::default(),
            &t,
            false,
            TunnelStatus::Running,
            daemon::RuntimeInfo {
                pid: None,
                restarts: 3,
            },
            Some(&peaks),
            &silent_trail(),
            false,
        )
        .await;
        assert_eq!(running.restarts, 3);
        assert_eq!(running.active_connections, 4);
        assert!(running.available);
        assert_eq!(running.uptime, None);
        assert_eq!(running.health, None, "no probe ran");

        let stopped = measure(
            &Config::default(),
            &t,
            false,
            TunnelStatus::Stopped,
            daemon::RuntimeInfo::default(),
            Some(&peaks),
            &silent_trail(),
            false,
        )
        .await;
        assert!(!stopped.available);
    }

    #[tokio::test]
    async fn an_exposed_tunnel_whose_public_address_fails_is_not_available_though_its_service_runs()
    {
        // Nothing listens there, so the request fails whatever the service says
        let port = testing::refused_addr().port();
        let t = PersistentTunnel {
            name: "site".to_string(),
            account_name: "dev".to_string(),
            auto_start: false,
            spec: TunnelSpec::Expose {
                local_target: "127.0.0.1:3000".to_string(),
                domain: "example.com".to_string(),
                hostname: format!("127.0.0.1:{port}"),
                relay_port: 30123,
                private: false,
            },
        };
        let m = measure(
            &Config::default(),
            &t,
            false,
            TunnelStatus::Running,
            daemon::RuntimeInfo::default(),
            None,
            &silent_trail(),
            false,
        )
        .await;
        assert_eq!(m.health, Some(HealthStatus::Unhealthy));
        assert!(!m.available);
    }

    // ---- the tools probe asks by name ----
    //
    // `ps`, `lsof`, `ss` and the service manager are found on PATH, which is
    // process-wide, so each case runs in a copy of this test binary whose PATH
    // starts with a directory of stand-ins. Nothing here reaches the machine's
    // own tools or service manager, and no other test sees the stand-ins.
    const SCENARIO: &str = "GTUNNEL_TEST_PROBE_TOOLS_SCENARIO";
    const THIS_SCENARIO_TEST: &str = "probe::tests::the_tool_scenarios_run_in_a_child";

    fn in_a_child_with(scenario: &str, tools: &[(&str, String)]) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        for (name, body) in tools {
            let script = dir.path().join(name);
            std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).expect("write stub");
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod stub");
        }
        let mut path = vec![dir.path().to_path_buf()];
        path.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", THIS_SCENARIO_TEST, "--test-threads=1"])
            .env(SCENARIO, scenario)
            .env("PATH", std::env::join_paths(path).expect("join PATH"))
            .output()
            .expect("run the scenario alone");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stdout}{stderr}");
        // A filter that matched nothing would pass with nothing proved
        assert!(stdout.contains("1 passed"), "{stdout}");
    }

    /// A stand-in that prints `text` whatever it is asked
    fn printing(text: &str) -> String {
        format!("cat <<'END_OF_STUB'\n{text}END_OF_STUB")
    }

    /// `ps -o etime= -p 4242` as procps and macOS print it; any other pid is
    /// one that is gone
    const PS: &str =
        "case \"$*\" in\n  \"-o etime= -p 4242\") echo '  01:02:03' ;;\n  *) exit 1 ;;\nesac";
    const UPTIME: Duration = Duration::from_secs(3_723);

    /// What the service manager of this platform says about a running job
    /// with pid 4242 and two restarts
    fn service_manager() -> Vec<(&'static str, String)> {
        vec![
            (
                "systemctl",
                "echo ActiveState=active; echo MainPID=4242; echo NRestarts=2".to_string(),
            ),
            (
                "launchctl",
                "printf '\\tstate = running\\n\\tpid = 4242\\n\\truns = 3\\n'".to_string(),
            ),
        ]
    }

    #[test]
    fn a_whole_listing_is_what_lsof_printed_and_its_holders_and_counts_come_from_it() {
        in_a_child_with("listing", &[("lsof", printing(ONE_HOG))]);
    }

    #[test]
    fn the_clients_of_a_port_are_the_rows_lsof_lists_for_it() {
        in_a_child_with("clients-from-lsof", &[("lsof", printing(ONE_HOG))]);
    }

    #[test]
    fn without_lsof_the_clients_of_a_port_are_the_rows_ss_lists_and_a_blank_line_is_none() {
        in_a_child_with(
            "clients-from-ss",
            &[
                ("lsof", "exit 1".to_string()),
                (
                    "ss",
                    printing("0 0 127.0.0.1:8443 127.0.0.1:50000\n\n0 0 127.0.0.1:8443 127.0.0.1:50001\n"),
                ),
            ],
        );
    }

    #[test]
    fn a_process_uptime_is_what_ps_printed_for_it_and_none_when_ps_failed() {
        in_a_child_with("uptime", &[("ps", PS.to_string())]);
    }

    #[test]
    fn a_managed_tunnels_metrics_come_from_its_service_manager_and_ps() {
        let mut tools = service_manager();
        tools.push(("ps", PS.to_string()));
        in_a_child_with("managed-metrics", &tools);
    }

    #[test]
    fn an_unmanaged_tunnels_metrics_come_from_its_pid_and_ps() {
        in_a_child_with("unmanaged-metrics", &[("ps", PS.to_string())]);
    }

    // Does nothing unless a parent test set SCENARIO for it
    #[tokio::test]
    async fn the_tool_scenarios_run_in_a_child() {
        let Some(scenario) = std::env::var_os(SCENARIO) else {
            return;
        };
        let pid = std::process::id();
        let peaks = HashMap::from([(18080u16, 5u64)]);
        match scenario.to_str() {
            Some("listing") => {
                assert_eq!(lsof_listing().as_deref(), Some(ONE_HOG));
                let by_port = established_by_port();
                assert!(!by_port.is_empty());
                assert_eq!(by_port, parse_lsof_by_port(ONE_HOG, Some(pid)));
                let holders = holders_for_port(8443);
                assert!(!holders.is_empty());
                assert_eq!(holders, parse_lsof_holders(ONE_HOG, 8443, Some(pid)));
            }
            Some("clients-from-lsof") => {
                assert_eq!(active_connections(8443), 4);
            }
            Some("clients-from-ss") => {
                assert_eq!(active_connections(8443), 2);
            }
            Some("uptime") => {
                assert_eq!(process_uptime(4242), Some(UPTIME));
                assert_eq!(process_uptime(4243), None);
            }
            Some("managed-metrics") => {
                let m = collect_metrics(
                    &Config::default(),
                    &access_tunnel(18080),
                    false,
                    Some(&peaks),
                    false,
                )
                .await;
                assert_eq!(m.restarts, 2);
                assert_eq!(m.uptime, Some(UPTIME));
                assert_eq!(m.active_connections, 5);
                assert!(m.available);
            }
            Some("unmanaged-metrics") => {
                let m = collect_unmanaged(
                    &Config::default(),
                    &access_tunnel(18080),
                    4242,
                    Some(&peaks),
                    false,
                )
                .await;
                assert_eq!(m.restarts, 0, "nothing restarts an unmanaged tunnel");
                assert_eq!(m.uptime, Some(UPTIME));
                assert_eq!(m.active_connections, 5);
                assert!(m.available);
            }
            other => panic!("no scenario {other:?}"),
        }
    }

    // The sampler against a real listing, where nothing is a fixture: it
    // proves the arguments still match, that the parse reads what `lsof`
    // prints on this machine, and that a connection this process opened is
    // left out — which is how a sample keeps `tcp_probe` from counting itself.
    // macOS only, because the Linux path has no `lsof` to ask and falls back
    // to `active_connections` and its `ss` branch
    #[cfg(target_os = "macos")]
    #[test]
    fn a_real_listing_leaves_out_this_processs_own_connections() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let client = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        let (accepted, _) = listener.accept().expect("accept");

        let text = lsof_listing().expect("lsof answered");
        assert_eq!(
            parse_lsof_by_port(&text, None).get(&port).copied(),
            Some(1),
            "the listing has the listener's end of a live connection in it"
        );
        assert_eq!(
            parse_lsof_by_port(&text, Some(std::process::id()))
                .get(&port)
                .copied(),
            None,
            "a sample counted a socket of this process as a client of the port it measures"
        );
        drop(accepted);
        drop(client);
    }

    // lsof exits 1 when nothing matched, and non-zero again when it merely
    // warns about something it could not stat while still printing the rows it
    // found. Gating on the status threw a real count away
    #[test]
    fn a_probe_registers_its_source_port_only_where_a_supervisor_is_watching() {
        let dir = tempfile::tempdir().expect("tempdir");
        register_probe_in(dir.path(), 8443, 50001);
        assert!(!dir.path().join("8443").exists(), "nobody was watching");

        watch_probes(dir.path(), 8443).expect("watch");
        register_probe_in(dir.path(), 8443, 50002);
        assert!(is_probe_in(dir.path(), 8443, 50002));
        assert!(!is_probe_in(dir.path(), 8443, 50003));
        assert!(!is_probe_in(dir.path(), 9000, 50002));

        unwatch_probes(dir.path(), 8443);
        assert!(!is_probe_in(dir.path(), 8443, 50002));
    }

    #[test]
    fn a_ledger_entry_expires_and_is_pruned_on_the_next_write() {
        let dir = tempfile::tempdir().expect("tempdir");
        watch_probes(dir.path(), 8443).expect("watch");
        let stale = unix_now() - PROBE_TTL_SECS - 5;
        std::fs::write(dir.path().join("8443"), format!("40000 {stale}\n")).expect("seed");
        assert!(!is_probe_in(dir.path(), 8443, 40000), "past its time");
        register_probe_in(dir.path(), 8443, 40001);
        let text = std::fs::read_to_string(dir.path().join("8443")).expect("read");
        assert!(!text.contains("40000"), "{text}");
        assert!(text.contains("40001"), "{text}");
    }

    #[test]
    fn a_non_local_target_is_not_registered() {
        // Parsing alone: the address is not the loopback the supervisor serves
        register_probe("10.0.0.10:8443", 50000);
        register_probe("localhost:8443", 50000);
    }

    #[test]
    fn a_listing_is_read_whatever_the_exit_status_was() {
        use std::os::unix::process::ExitStatusExt;

        let warned = std::process::Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: TWO_TUNNELS.as_bytes().to_vec(),
            stderr: b"lsof: WARNING: can't stat() nfs file system\n".to_vec(),
        };
        assert_eq!(
            listing(&warned)
                .as_deref()
                .map(|text| parse_lsof_by_port(text, None)),
            Some(parse_lsof_by_port(TWO_TUNNELS, None)),
            "a warning threw away rows lsof had already found"
        );
        let nothing = std::process::Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: Vec::new(),
            stderr: Vec::new(),
        };
        assert_eq!(listing(&nothing), None);
    }

    // The sampler has not run yet on the first metrics tick, and a port with no
    // traffic since the last one has no entry of its own. Neither may read
    // worse than the direct call did before there was a sampler
    #[test]
    fn a_port_the_sampler_has_not_seen_is_measured_directly() {
        let sampled = HashMap::from([(8443u16, 4u64)]);
        assert_eq!(connections_for(Some(&sampled), 8443), 4);
        assert_eq!(
            connections_for(Some(&sampled), 1),
            0,
            "port 1 has no client, and the direct reading says so"
        );
        assert_eq!(connections_for(None, 1), 0);
    }

    #[test]
    fn ss_counts_established_rows() {
        let fixture = "\
State  Recv-Q Send-Q Local Address:Port  Peer Address:Port
ESTAB  0      0      127.0.0.1:15432     127.0.0.1:52001
ESTAB  0      0      127.0.0.1:15432     127.0.0.1:52002
LISTEN 0      128    127.0.0.1:15432     0.0.0.0:*
";
        assert_eq!(parse_ss_established(fixture), 2);
        assert_eq!(parse_ss_established(""), 0);
    }

    // A 404 means the tunnel carried the request: the service answered
    #[tokio::test]
    async fn http_probe_treats_a_404_as_healthy_and_a_502_as_unhealthy() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/missing"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/broken"))
            .respond_with(ResponseTemplate::new(502))
            .mount(&server)
            .await;

        assert_eq!(
            http_probe(&format!("{}/missing", server.uri())).await,
            HealthStatus::Healthy
        );
        assert_eq!(
            http_probe(&format!("{}/broken", server.uri())).await,
            HealthStatus::Unhealthy
        );
    }

    #[tokio::test]
    async fn http_probe_is_unhealthy_when_nothing_answers() {
        assert_eq!(
            http_probe("http://127.0.0.1:1/").await,
            HealthStatus::Unhealthy
        );
    }

    #[tokio::test]
    async fn tcp_probe_reaches_a_listening_port_and_not_a_closed_one() {
        // A port is only reached when something behind it answers, so the
        // listener has to accept rather than leave the connection in its backlog
        let addr = testing::closing_peer().await.to_string();
        assert!(bare_probe(&addr, Duration::from_secs(2)).await.is_some());
        assert!(bare_probe("127.0.0.1:1", Duration::from_millis(200))
            .await
            .is_none());
    }

    #[test]
    fn history_keeps_the_most_recent_samples() {
        let mut history = MetricsHistory::new(3);
        for value in [1u64, 2, 3, 4] {
            history.record(value);
        }
        assert_eq!(history.samples(), &[2, 3, 4]);
        assert_eq!(history.peak(), 4);
    }

    // Only the credential entries of the diagnosis table are auth-expired. A
    // 4033 is a refusal too, but granting a role is the fix, not logging in
    #[test]
    fn what_counts_as_expired_credentials() {
        for (line, expected) in [
            ("ERROR: Reauthentication required.", true),
            ("Please run: gcloud auth login", true),
            (
                "ERROR: (gcloud) There was a problem refreshing your current auth tokens",
                false,
            ),
            (
                "Error: [4033: 'not authorized'] Insufficient Permission",
                false,
            ),
            (
                "Error while connecting [4003: 'failed to connect to backend']",
                false,
            ),
            ("Testing if tunnel connection works.", false),
            ("", false),
        ] {
            assert_eq!(is_credential_failure(line), expected, "{line}");
        }
    }

    #[test]
    fn a_failed_probe_names_expired_credentials_only_for_a_recent_log() {
        let dir = std::env::temp_dir().join(format!("gt-auth-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("t.log");
        std::fs::write(&log, "started\nERROR: Reauthentication required.\n").unwrap();
        assert_eq!(failed_health(&log, None), HealthStatus::AuthExpired);
        std::fs::write(&log, "Error: [4033: 'not authorized']\n").unwrap();
        assert_eq!(failed_health(&log, None), HealthStatus::Unhealthy);
        assert_eq!(
            failed_health(&dir.join("missing.log"), None),
            HealthStatus::Unhealthy
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The job stopped itself and the log went quiet, so the window has long
    // closed; the marker is what keeps the reason on screen
    #[test]
    fn a_marker_keeps_auth_expired_after_the_log_window_has_closed() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("t.log");
        let marker = dir.path().join("t.auth");
        std::fs::write(&log, "ERROR: Reauthentication required.\n").unwrap();
        let old = SystemTime::now() - CREDENTIAL_WINDOW - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&log)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(failed_health(&log, Some(&marker)), HealthStatus::Unhealthy);
        std::fs::write(&marker, "1\n").unwrap();
        assert_eq!(
            failed_health(&log, Some(&marker)),
            HealthStatus::AuthExpired
        );
    }

    #[test]
    fn an_old_credential_line_does_not_outlive_the_window() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        let fresh = now - Duration::from_secs(30);
        let stale = now - CREDENTIAL_WINDOW - Duration::from_secs(1);
        assert!(log_is_recent(fresh, now));
        assert!(!log_is_recent(stale, now));
        // A clock that ran backwards is not a reason to hide the message
        assert!(log_is_recent(now + Duration::from_secs(5), now));
    }

    #[test]
    fn a_marker_names_which_failure_stopped_the_job() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("t.log");
        let marker = dir.path().join("t.auth");
        for (text, want) in [
            ("1\n", HealthStatus::AuthExpired),
            ("login-expired\n", HealthStatus::AuthExpired),
            ("impersonation-denied\n", HealthStatus::CredentialsRefused),
            ("key-invalid\n", HealthStatus::CredentialsRefused),
            ("configuration-missing\n", HealthStatus::CredentialsRefused),
        ] {
            std::fs::write(&marker, text).unwrap();
            assert_eq!(failed_health(&log, Some(&marker)), want, "{text:?}");
        }
    }

    #[test]
    fn a_fresh_denied_impersonation_in_the_log_is_credentials_refused_not_expired() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("t.log");
        std::fs::write(&log, "ERROR: Failed to impersonate [sa@example.invalid].\n").unwrap();
        assert_eq!(failed_health(&log, None), HealthStatus::CredentialsRefused);
        // The newest stop-class line is the reason
        std::fs::write(
            &log,
            "ERROR: Failed to impersonate [x].\nERROR: Reauthentication required.\n",
        )
        .unwrap();
        assert_eq!(failed_health(&log, None), HealthStatus::AuthExpired);
    }

    #[test]
    fn the_new_states_have_one_cell_symbols() {
        for h in [
            HealthStatus::AuthExpired,
            HealthStatus::CredentialsRefused,
            HealthStatus::CrashLooping,
        ] {
            assert_eq!(h.symbol().chars().count(), 1, "{h:?}");
            assert!(h.is_failing(), "{h:?}");
        }
        assert_ne!(
            HealthStatus::AuthExpired.symbol(),
            HealthStatus::CredentialsRefused.symbol()
        );
        assert_eq!(
            HealthStatus::CredentialsRefused.action(),
            Some("check the log")
        );
        assert_eq!(
            HealthStatus::AuthExpired.action(),
            Some("gcloud auth login")
        );
        assert_eq!(HealthStatus::CrashLooping.action(), Some("check the log"));
        assert_eq!(HealthStatus::Healthy.action(), None);
    }

    fn t(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    // (seconds, restarts reported) per round, and whether it loops after it
    #[test]
    fn three_restarts_inside_the_window_is_a_crash_loop() {
        type Round = (u64, u32, bool);
        let cases: &[(&str, &[Round])] = &[
            ("steady", &[(0, 0, false), (5, 0, false), (10, 0, false)]),
            (
                "two is not enough",
                &[(0, 0, false), (5, 1, false), (10, 2, false)],
            ),
            (
                "three in a row",
                &[(0, 0, false), (5, 1, false), (10, 3, true)],
            ),
            (
                "a count older than the window",
                &[(0, 0, false), (60, 2, false), (200, 4, false)],
            ),
            ("a long history alone", &[(0, 40, false), (5, 40, false)]),
            (
                "loop then calm",
                &[(0, 0, false), (5, 3, true), (200, 3, false)],
            ),
            (
                "counter reset by a reinstall",
                &[(0, 9, false), (5, 0, false), (10, 1, false)],
            ),
        ];
        for (name, rounds) in cases {
            let mut watch = RestartWatch::default();
            for (secs, restarts, expected) in *rounds {
                assert_eq!(
                    watch.observe(t(*secs), *restarts),
                    *expected,
                    "{name} at {secs}s"
                );
            }
        }
    }

    #[test]
    fn a_clock_that_stepped_back_does_not_pin_the_baseline() {
        let mut watch = RestartWatch::default();
        assert!(!watch.observe(t(10_000), 0));
        assert!(!watch.observe(t(10_000), 0));
        // The wall clock stepped back an hour: restarts since then are spread
        // over thirty minutes of the new clock, not a loop against the old baseline
        for (secs, restarts) in [(6_400, 1), (7_000, 2), (7_600, 3)] {
            assert!(!watch.observe(t(secs), restarts), "at {secs}s");
        }
    }

    // The gate decides whether a whole pass judges anything, so it is tested
    // against a listener on loopback and never against the real endpoint
    #[tokio::test]
    async fn an_endpoint_that_accepts_is_reachable() {
        let (_listener, addr) = testing::bound().await;
        assert!(reachable(&addr.to_string(), Duration::from_secs(2)).await);
    }

    #[tokio::test]
    async fn an_endpoint_that_refuses_is_not_reachable() {
        let addr = testing::refused_addr().to_string();
        assert!(!reachable(&addr, Duration::from_secs(2)).await);
    }

    #[tokio::test]
    async fn a_name_that_does_not_resolve_is_not_reachable() {
        assert!(!reachable("gate.invalid:443", Duration::from_secs(2)).await);
    }

    #[test]
    fn gate_endpoint_is_read_only_from_its_variable() {
        let set = |name: &str| (name == "GTUNNEL_TEST_IAP_ENDPOINT").then(|| "127.0.0.1:9".into());
        assert_eq!(gate_endpoint(&set).as_deref(), Some("127.0.0.1:9"));
        assert_eq!(gate_endpoint(&|_| None), None);
    }

    #[test]
    fn the_gate_dials_the_iap_endpoint_on_the_tls_port() {
        assert_eq!(IAP_ENDPOINT, "tunnel.cloudproxy.app:443");
    }

    // A SOCKS port says nothing until spoken to, so it is asked the SOCKS5
    // greeting: no authentication offered, no authentication accepted. The
    // question never leaves this machine (#457)
    // A SOCKS peer that answers the greeting with `greeting`, then a CONNECT to
    // the instance's own sshd with `connect` after `delay`, the time the far
    // side takes to open it
    async fn socks_peer(
        greeting: &'static [u8],
        connect: &'static [u8],
        delay: Duration,
    ) -> std::net::SocketAddr {
        let (listener, addr) = testing::bound().await;
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            if let Ok((mut s, _)) = listener.accept().await {
                let mut hello = [0u8; 3];
                if s.read_exact(&mut hello).await.is_ok() && hello == [5, 1, 0] {
                    let _ = s.write_all(greeting).await;
                    let mut request = [0u8; 10];
                    if s.read_exact(&mut request).await.is_ok()
                        && request == [5, 1, 0, 1, 127, 0, 0, 1, 0, 22]
                    {
                        tokio::time::sleep(delay).await;
                        let _ = s.write_all(connect).await;
                    }
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        addr
    }

    const GRANTED: &[u8] = &[5, 0, 0, 1, 127, 0, 0, 1, 0, 22];

    // The round trip covers the far side: ssh answers a CONNECT only once the
    // instance has opened it (#480)
    #[tokio::test]
    async fn a_socks_probe_times_a_connect_through_to_the_instance() {
        let addr = socks_peer(&[5, 0], GRANTED, Duration::from_millis(120)).await;
        let rtt = probe_socks(&addr.to_string(), TCP_TIMEOUT)
            .await
            .expect("an answer");
        assert!(rtt >= Duration::from_millis(120), "{rtt:?}");
    }

    #[tokio::test]
    async fn a_socks_port_that_refuses_or_stays_silent_does_not() {
        let addr = socks_peer(&[5, 0xff], GRANTED, Duration::ZERO).await;
        assert_eq!(probe_socks(&addr.to_string(), TCP_TIMEOUT).await, None);
        // the instance refused the connection: the session is not serving
        let refused: &[u8] = &[5, 5, 0, 1, 0, 0, 0, 0, 0, 0];
        let addr = socks_peer(&[5, 0], refused, Duration::ZERO).await;
        assert_eq!(probe_socks(&addr.to_string(), TCP_TIMEOUT).await, None);
        let addr = socks_peer(&[], GRANTED, Duration::ZERO).await;
        assert_eq!(
            probe_socks(&addr.to_string(), Duration::from_millis(300)).await,
            None
        );
    }
}
