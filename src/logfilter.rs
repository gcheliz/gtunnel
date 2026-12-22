//! Line classifier and filtering pump for supervised tunnel child processes.
//!
//! - OpenSSH invoked with `-o LogLevel=DEBUG` emits the lines required to verify
//!   port forwards and track active connections, but also thousands of internal
//!   channel bookkeeping lines (`debug1: channel free`, `debug1: kex`, etc.).
//! - `gcloud compute start-iap-tunnel` emits routine per-connection notices (`INFO: [N]`)
//!   and a known teardown traceback (`AttributeError: 'NoneType' object has no attribute 'close'`)
//!   when a probe or client disconnects, and an `ERROR` with a traceback when a
//!   local client resets its socket; the latter becomes the close line.
//!
//! This module classifies and filters those lines, timestamping the kept lines.

use crate::loglevel::LogLevel;
use std::collections::HashMap;
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

/// What one line from a child process is.
///
/// A predicate could say keep or drop; it could not pair an open with its
/// close, nor rewrite a line, which is what a connection log needs.
#[derive(Debug, PartialEq, Eq)]
pub enum Line {
    Drop,
    /// Logged as it is, minus ssh's `debug1: ` prefix.
    Keep(String),
    /// The local listener is up, on this port.
    Ready {
        port: u16,
    },
    Conn(ConnEvent),
}

#[derive(Debug, PartialEq, Eq)]
pub struct ConnEvent {
    pub id: String,
    pub source: Option<SocketAddr>,
    pub phase: Phase,
    /// A SOCKS client's channel, which goes wherever the client asks
    pub dynamic: bool,
    /// Where the channel went, as `free:` names it
    pub dest: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Phase {
    Open,
    /// The local client reset its socket: it crashed or aborted, while the
    /// tunnel itself stayed up. The close that follows says so.
    Reset,
    Close,
}

/// `127.0.0.1 port 59453` or `::1 port 5000`, starting at `text`.
fn parse_host_port(text: &str) -> Option<SocketAddr> {
    let mut words = text.split_whitespace();
    let host: IpAddr = words.next()?.parse().ok()?;
    if words.next()? != "port" {
        return None;
    }
    let digits: String = words
        .next()?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    Some(SocketAddr::new(host, digits.parse().ok()?))
}

/// The port in `... port 8443.`, the way ssh ends its listening line.
fn trailing_port(text: &str) -> Option<u16> {
    let digits = text.trim_end().trim_end_matches('.').rsplit(' ').next()?;
    digits.parse().ok()
}

/// `[('127.0.0.1', 54321)]` and the IPv6 form `[('::1', 5001, 0, 0)]`, which
/// is what Python prints for the address of an accepted socket.
fn parse_python_addr(text: &str) -> Option<SocketAddr> {
    let rest = text.split_once("('")?.1;
    let (host, rest) = rest.split_once('\'')?;
    let port: String = rest
        .trim_start_matches(", ")
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    Some(SocketAddr::new(host.parse().ok()?, port.parse().ok()?))
}

fn ssh_channel(body: &str) -> Option<(&str, &str)> {
    let rest = body.strip_prefix("channel ")?;
    let (id, tail) = rest.split_once(": ")?;
    id.chars().all(|c| c.is_ascii_digit()).then_some((id, tail))
}

/// Classify one line of a child's output. Pure: pairing and counting belong
/// to [`Correlator`].
///
/// - `debug2:` and `debug3:` are dropped, as is every `debug1:` line except
///   the listener and the `direct-tcpip` channel `new`/`free` pair.
/// - gcloud's per-connection `INFO: [N]` lines become `Conn` events; its other
///   routine notices and the known WebSocket teardown lines are dropped.
/// - Everything else (errors, warnings, real tracebacks) is kept.
pub fn classify(line: &str) -> Line {
    let trimmed = line.trim();
    // A blank line is what a traceback leaves behind; it says nothing alone
    if trimmed.is_empty() {
        return Line::Drop;
    }
    if trimmed.starts_with("debug2:") || trimmed.starts_with("debug3:") {
        return Line::Drop;
    }
    if let Some(body) = trimmed.strip_prefix("debug1: ") {
        return classify_ssh(body);
    }
    if trimmed.starts_with("debug1:") {
        return Line::Drop;
    }
    if let Some(port) = trimmed
        .strip_prefix("Listening on port [")
        .and_then(|r| r.split_once(']'))
        .and_then(|(p, _)| p.parse().ok())
    {
        return Line::Ready { port };
    }
    if let Some(rest) = trimmed.strip_prefix("INFO: [")
        && let Some((id, tail)) = rest.split_once("] ")
    {
        return classify_iap(id, tail);
    }
    if let Some(reset) = classify_iap_reset(trimmed) {
        return reset;
    }
    if trimmed == "client_loop: send disconnect: Broken pipe" {
        return Line::Drop;
    }
    if trimmed.contains("iap_tunnel_lightweight_websocket")
        || trimmed.contains("iap_tunnel_websocket_helper")
        || trimmed.contains("AttributeError: 'NoneType' object has no attribute 'close'")
        || trimmed.contains("OSError: [Errno 9] Bad file descriptor")
        || trimmed.contains("self._wait_for_socket_to_ready")
        || trimmed.contains("self._websocket.run_forever")
        || trimmed.contains("self.sock.close()")
        || trimmed.contains("select.select([self.sock]")
        || trimmed.contains("During handling of the above exception, another exception occurred:")
    {
        return Line::Drop;
    }
    Line::Keep(trimmed.to_string())
}

fn classify_ssh(body: &str) -> Line {
    if body.contains("Local forwarding listening on")
        && let Some(port) = trailing_port(body)
    {
        return Line::Ready { port };
    }
    let Some((id, tail)) = ssh_channel(body) else {
        return Line::Drop;
    };
    // The source rides in the channel's name, which `free:` certainly prints
    // and `new` may not, so take it from whichever line has it.
    let source = tail
        .split_once("connect from ")
        .and_then(|(_, r)| parse_host_port(r));
    // `new direct-tcpip [...]` from OpenSSH 9, `new [direct-tcpip]` from 8.9;
    // a SOCKS client's channel opens as `dynamic-tcpip` and closes as the rest
    let dynamic = tail.starts_with("new [dynamic-tcpip]") || tail.starts_with("new dynamic-tcpip");
    let phase = if dynamic
        || tail.starts_with("new direct-tcpip")
        || tail.starts_with("new [direct-tcpip]")
    {
        Phase::Open
    } else if tail.starts_with("free: direct-tcpip") || tail.starts_with("free: dynamic-tcpip") {
        // `dynamic-tcpip` is a SOCKS client that never asked for a
        // destination, the health probe's greeting among them
        Phase::Close
    } else {
        return Line::Drop;
    };
    // `listening port 1080 for db.internal port 27017, connect from ...`
    let dest = tail
        .split_once(" for ")
        .and_then(|(_, r)| r.split_once(", connect from"))
        .and_then(|(d, _)| d.rsplit_once(" port "))
        .map(|(host, port)| format!("{host}:{port}"));
    Line::Conn(ConnEvent {
        id: format!("ssh-{id}"),
        source,
        phase,
        dynamic,
        dest,
    })
}

fn classify_iap(id: &str, tail: &str) -> Line {
    // -1 is gcloud testing the tunnel before it listens: not a client
    let numbered = id.parse::<i64>().ok().filter(|n| *n >= 0);
    if tail.starts_with("Connecting with URL") {
        return match numbered {
            Some(n) => Line::Conn(ConnEvent {
                id: format!("iap-{n}"),
                source: None,
                phase: Phase::Open,
                dynamic: false,
                dest: None,
            }),
            None => Line::Drop,
        };
    }
    if tail.starts_with("Client closed connection") {
        return match numbered {
            Some(n) => Line::Conn(ConnEvent {
                id: format!("iap-{n}"),
                source: parse_python_addr(tail),
                phase: Phase::Close,
                dynamic: false,
                dest: None,
            }),
            None => Line::Drop,
        };
    }
    // An ordinary close is `[9: 9]` and floods the log. IAP's own close codes
    // are 4xxx and say why a session was cut (4004 is a reauthentication), so
    // they stay: they are the only trace of a reconnect.
    if tail.contains("Received WebSocket Close message [4") {
        return Line::Keep(format!("INFO: [{id}] {tail}"));
    }
    // What gcloud prints as a closed session's WebSocket winds down: the
    // close itself is kept above, and these add nothing to it
    if tail.contains("Received WebSocket Close")
        || tail.contains("Error while receiving from WebSocket")
        || tail.contains("Error while processing Data message")
        || tail.contains("while sending to client")
        || tail.contains("Bad file descriptor")
    {
        return Line::Drop;
    }
    Line::Keep(format!("INFO: [{id}] {tail}"))
}

/// gcloud's `ERROR: [N] Error during local connection to [...]: [Errno 104]
/// Connection reset by peer`: the client on the local port went away abruptly.
/// Read as a connection event, not an error, because the tunnel is unharmed.
fn classify_iap_reset(line: &str) -> Option<Line> {
    let (id, tail) = line.strip_prefix("ERROR: [")?.split_once("] ")?;
    if !tail.starts_with("Error during local connection to ")
        || !tail.contains("Connection reset by peer")
    {
        return None;
    }
    let n = id.parse::<i64>().ok().filter(|n| *n >= 0)?;
    Some(Line::Conn(ConnEvent {
        id: format!("iap-{n}"),
        source: parse_python_addr(tail),
        phase: Phase::Reset,
        dynamic: false,
        dest: None,
    }))
}

/// The connection a `[N] Received WebSocket Close message [4010: ...]` line
/// names, as the correlator keys it.
fn target_closed(line: &str) -> Option<String> {
    let (id, tail) = line.trim().strip_prefix("INFO: [")?.split_once("] ")?;
    tail.contains("Received WebSocket Close message [4010:")
        .then(|| format!("iap-{id}"))
}

/// The last line of a Python traceback: an exception's name, dotted or not,
/// and its message. `websocket._exceptions.WebSocketConnectionClosedException`
/// matched none of the names listed once, so it ended the traceback and was
/// kept as a line of its own.
fn is_exception_line(line: &str) -> bool {
    let name = line.split_once(':').map_or(line, |(n, _)| n);
    let last = name.rsplit('.').next().unwrap_or(name);
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        && (last.ends_with("Error") || last.ends_with("Exception"))
}

/// Whether a line is logged verbatim. What a traceback's own lines are held
/// to; connection events never occur inside one.
pub fn keep(line: &str) -> bool {
    matches!(classify(line), Line::Keep(_) | Line::Ready { .. })
}

/// How long an open waits for its close before it is believed. A health probe
/// connects and closes in well under this, and its source port is only known
/// at the close, so an open written at once would put every probe in the log.
const HOLD: Duration = Duration::from_secs(2);

/// Which transport carries a tunnel's clients. A jump tunnel runs ssh over
/// gcloud's IAP transport, so its stderr holds an IAP connection that is the
/// tunnel itself and never closes; only the ssh channels are clients there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Backend {
    Ssh,
    Iap,
}

impl Backend {
    fn prefix(self) -> &'static str {
        match self {
            Backend::Ssh => "ssh-",
            Backend::Iap => "iap-",
        }
    }
}

/// At most `limit` connection lines per window; the rest are counted and
/// reported once when the window ends. A port scan or a client that reconnects
/// in a loop must not bury the lines that explain a failure.
struct RateCap {
    limit: u32,
    window: Duration,
    start: Option<Instant>,
    used: u32,
    dropped: u32,
}

impl RateCap {
    fn new(limit: u32, window: Duration) -> Self {
        Self {
            limit,
            window,
            start: None,
            used: 0,
            dropped: 0,
        }
    }

    /// Ends the window if it is over; the number it swallowed, if any.
    fn roll(&mut self, now: Instant) -> Option<u32> {
        let start = self.start?;
        if now.saturating_duration_since(start) < self.window {
            return None;
        }
        let dropped = self.dropped;
        *self = Self::new(self.limit, self.window);
        (dropped > 0).then_some(dropped)
    }

    fn admit(&mut self, now: Instant) -> bool {
        self.start.get_or_insert(now);
        if self.used < self.limit {
            self.used += 1;
            true
        } else {
            self.dropped += 1;
            false
        }
    }
}

struct OpenConn {
    at: Instant,
    source: Option<SocketAddr>,
    /// gtunnel's number for the client, given when its first line is written.
    /// None while the open is held back, so a probe never takes a number.
    n: Option<u64>,
    probe: bool,
    dynamic: bool,
    reset: bool,
    /// IAP closed the session with 4010: the target hung up, not the client
    by_target: bool,
}

/// Pairs each connection's open with its close and writes the one normalised
/// line shape both backends share. One per supervisor, shared by its stdout and
/// stderr pumps, because ssh's output reaches the supervisor on gcloud's
/// stderr but gcloud's own lines may arrive on either.
pub struct Correlator {
    level: LogLevel,
    open: HashMap<String, OpenConn>,
    probes: Option<(PathBuf, u16)>,
    cap: RateCap,
    ready: Option<(PathBuf, Option<u16>)>,
    backend: Option<Backend>,
    last_stopping: Option<(Instant, crate::failure::Failure)>,
    last_busy: Option<Instant>,
    /// The newest line of any class, so a supervisor can tell an exit the
    /// network caused from one that merely printed a network line earlier
    last_classified: Option<(Instant, crate::failure::Failure)>,
    auth_exit_window: Duration,
    /// Clients numbered so far. The tools' own ids are no use to a reader:
    /// gcloud's count the probes the log hides, and ssh reuses its channels.
    clients: u64,
    /// When IAP first refused to take over the old session (close code 4077)
    takeover_at: Option<Instant>,
    /// Whether gcloud said it was listening on this tunnel's port
    listened: bool,
}

pub type SharedCorrelator = Arc<Mutex<Correlator>>;

impl Correlator {
    pub fn new(level: LogLevel) -> Self {
        Self {
            level,
            open: HashMap::new(),
            probes: None,
            cap: RateCap::new(
                crate::settings::LOGS_LINES_PER_MINUTE as u32,
                Duration::from_secs(60),
            ),
            ready: None,
            backend: None,
            last_stopping: None,
            last_busy: None,
            last_classified: None,
            auth_exit_window: crate::settings::LOGS_AUTH_EXIT_WINDOW,
            clients: 0,
            takeover_at: None,
            listened: false,
        }
    }

    /// Whether IAP refused to resume the session `grace` ago or longer. A
    /// correlator belongs to one run of gcloud, so a restart starts clean.
    pub fn takeover_stalled(&self, now: Instant, grace: Duration) -> bool {
        self.takeover_at
            .is_some_and(|at| now.saturating_duration_since(at) >= grace)
    }

    /// The rate cap and the credential window the user configured. Separate
    /// from `new` so the many tests that build a bare correlator keep the
    /// defaults, and only the supervisor, which owns the process, reads config.
    pub fn with_settings(mut self, settings: &crate::settings::Settings) -> Self {
        self.cap = RateCap::new(settings.logs_lines_per_minute, Duration::from_secs(60));
        self.auth_exit_window = settings.logs_auth_exit_window;
        self
    }

    /// Count only this transport's connections. Unset, as for a unit written
    /// before the flag existed, both are kept.
    pub fn with_backend(mut self, backend: Backend) -> Self {
        self.backend = Some(backend);
        self
    }

    pub fn share(self) -> SharedCorrelator {
        Arc::new(Mutex::new(self))
    }

    /// Where probes of this tunnel's port register themselves.
    pub fn with_probes(mut self, dir: PathBuf, port: u16) -> Self {
        self.probes = Some((dir, port));
        self
    }

    #[cfg(test)]
    pub fn with_cap(mut self, limit: u32, window: Duration) -> Self {
        self.cap = RateCap::new(limit, window);
        self
    }

    /// Write `file` when the listener for `port` (any port when `None`) is up.
    pub fn with_ready(mut self, file: PathBuf, port: Option<u16>) -> Self {
        self.ready = Some((file, port));
        self
    }

    fn is_probe(&self, source: Option<SocketAddr>) -> bool {
        match (&self.probes, source) {
            (Some((dir, port)), Some(src)) => crate::probe::is_probe_in(dir, *port, src.port()),
            _ => false,
        }
    }

    fn say(&mut self, out: &mut Vec<String>, text: String, now: Instant) {
        if let Some(n) = self.cap.roll(now) {
            out.push(format_line(&format!(
                "gtunnel: conn ... {n} more in the last minute"
            )));
        }
        if self.cap.admit(now) {
            out.push(format_line(&text));
        }
    }

    /// The last failure a restart cannot fix (an expired login, a denied
    /// impersonation, a bad key, a missing configuration) that a line within
    /// `logs.auth_exit_window` of `now` named. Read by the supervisor when
    /// gcloud exits: this sees both streams, so the answer does not depend on
    /// which one gcloud chose to complain on. A line from hours ago is not the
    /// reason for this exit: the user may have logged in again since and the
    /// tunnel died of the network. Only stop-class lines are kept, so a network
    /// line printed after the login one does not hide it.
    /// The newest line this run logged that stops the tunnel, however long
    /// ago. For a supervisor that ends gcloud itself on such a line, where the
    /// distance to gcloud's own exit, which the window measures, means nothing.
    pub fn stopping_seen(&self) -> Option<crate::failure::Failure> {
        self.last_stopping.map(|(_, failure)| failure)
    }

    pub fn stopping_failure(&self, now: Instant) -> Option<crate::failure::Failure> {
        self.last_stopping
            .filter(|(at, _)| now.saturating_duration_since(*at) <= self.auth_exit_window)
            .map(|(_, failure)| failure)
    }

    /// Whether the relay's port was reported taken within the window before
    /// `now`. Separate from `stopping_failure`: a restart is the cure here, so
    /// the supervisor retries instead of stopping.
    pub fn listener_busy(&self, now: Instant) -> bool {
        self.last_busy
            .is_some_and(|at| now.saturating_duration_since(at) <= self.auth_exit_window)
    }

    /// `Network` or `Timeout` when the newest classified line, within the same
    /// window as `stopping_failure`, was one of them. A restart can mend either,
    /// so the supervisor waits and retries instead of spending its budget.
    ///
    /// The newest line decides, not any line: a quota or API error printed after
    /// a lookup failure means this exit was the quota, which a retry does not
    /// fix. A stop-class line is the caller's to check first; this does not hide
    /// it.
    pub fn outage_failure(&self, now: Instant) -> Option<crate::failure::Failure> {
        use crate::failure::Failure;
        self.last_classified
            .filter(|(at, _)| now.saturating_duration_since(*at) <= self.auth_exit_window)
            .map(|(_, failure)| failure)
            .filter(|f| matches!(f, Failure::Network | Failure::Timeout))
    }

    /// One line in, the formatted lines it produces out.
    pub fn feed(&mut self, raw: &str, now: Instant) -> Vec<String> {
        let mut out = self.tick(now);
        // The first one counts: gcloud goes on retrying, and the wait is for
        // the whole stall, not for the latest attempt
        if self.takeover_at.is_none() && raw.contains("[4077:") {
            self.takeover_at = Some(now);
        }
        if let Some(failure) = crate::failure::Failure::from_line(raw) {
            self.last_classified = Some((now, failure));
            if failure.is_stopping() {
                self.last_stopping = Some((now, failure));
            }
        }
        if crate::failure::Failure::from_line(raw) == Some(crate::failure::Failure::ListenerBusy) {
            self.last_busy = Some(now);
        }
        match classify(raw) {
            Line::Drop => {}
            Line::Keep(text) => {
                if let Some(id) = target_closed(raw)
                    && let Some(h) = self.open.get_mut(&id)
                {
                    h.by_target = true;
                }
                out.push(format_line(&text));
            }
            Line::Ready { port } => {
                self.mark_ready(port);
                out.push(format_line(raw.trim()));
            }
            Line::Conn(ev) => {
                if ev.phase == Phase::Reset && self.level == LogLevel::Debug {
                    out.push(format_line(raw.trim()));
                }
                if self.level != LogLevel::Quiet {
                    self.conn(ev, now, &mut out);
                }
            }
        }
        out
    }

    fn mark_ready(&mut self, port: u16) {
        let want = self.ready.as_ref().and_then(|(_, want)| *want);
        if want.is_some_and(|w| w != port) {
            return;
        }
        self.listened = true;
        if let Some((file, _)) = &self.ready {
            let _ = crate::fsutil::write_atomic(file, &format!("{port}\n"));
        }
    }

    /// Whether gcloud reached `Listening on port` for this tunnel's port, so
    /// the next start of a run that ends unasked may skip its connection check.
    pub fn has_listened(&self) -> bool {
        self.listened
    }

    fn conn(&mut self, ev: ConnEvent, now: Instant, out: &mut Vec<String>) {
        if self.backend.is_some_and(|b| !ev.id.starts_with(b.prefix())) {
            return;
        }
        match ev.phase {
            Phase::Open => {
                let probe = self.is_probe(ev.source);
                self.open.insert(
                    ev.id,
                    OpenConn {
                        at: now,
                        source: ev.source,
                        n: None,
                        probe,
                        dynamic: ev.dynamic,
                        reset: false,
                        by_target: false,
                    },
                );
            }
            Phase::Reset => {
                if let Some(h) = self.open.get_mut(&ev.id) {
                    h.reset = true;
                }
            }
            Phase::Close => {
                let held = self.open.remove(&ev.id);
                // A SOCKS greeting that asked for nowhere before its open was
                // written reached nothing: the health probe, or a client that
                // gave up at once. Once the open is on the page it gets its close
                if held
                    .as_ref()
                    .is_some_and(|h| h.dynamic && h.n.is_none() && ev.dest.is_none())
                {
                    return;
                }
                let source = ev.source.or(held.as_ref().and_then(|h| h.source));
                if held.as_ref().is_some_and(|h| h.probe) || self.is_probe(source) {
                    return;
                }
                let mut from = source.map(|s| format!(" from {s}")).unwrap_or_default();
                // A SOCKS client went where it asked; a jump tunnel's channel
                // only ever goes where the tunnel does, so that is not repeated
                if held.as_ref().is_some_and(|h| h.dynamic)
                    && let Some(dest) = &ev.dest
                {
                    from.push_str(&format!(" to {dest}"));
                }
                let n = match held.as_ref().map(|h| (h.n, h.source)) {
                    Some((Some(n), _)) => n,
                    Some((None, opened_from)) => {
                        let n = self.number();
                        let text = open_text(&self.label(n, &ev.id), opened_from);
                        self.say(out, text, now);
                        n
                    }
                    None => self.number(),
                };
                // A reset is said outright: gcloud prints it as an ERROR with a
                // traceback, which read as the tunnel failing
                let (how, still_up) = match &held {
                    Some(h) if h.reset => ("reset by the client", ", the tunnel is still up"),
                    Some(h) if h.by_target => ("closed by the target", ""),
                    _ => ("closed", ""),
                };
                let after = held
                    .map(|h| {
                        format!(
                            " after {:.1}s",
                            now.saturating_duration_since(h.at).as_secs_f64()
                        )
                    })
                    .unwrap_or_default();
                self.say(
                    out,
                    format!(
                        "gtunnel: conn {}{from} {how}{after}{still_up}",
                        self.label(n, &ev.id)
                    ),
                    now,
                );
            }
        }
    }

    /// Time passing: opens that outlived the hold are real, and a cap window
    /// that ended owes its summary.
    pub fn tick(&mut self, now: Instant) -> Vec<String> {
        let mut out = Vec::new();
        let mut due: Vec<(Instant, String, Option<SocketAddr>)> = self
            .open
            .iter()
            .filter(|(_, h)| {
                h.n.is_none() && !h.probe && now.saturating_duration_since(h.at) >= HOLD
            })
            .map(|(id, h)| (h.at, id.clone(), h.source))
            .collect();
        // Numbered in the order they opened
        due.sort();
        for (_, id, source) in due {
            let n = self.number();
            if let Some(h) = self.open.get_mut(&id) {
                h.n = Some(n);
            }
            let text = open_text(&self.label(n, &id), source);
            self.say(&mut out, text, now);
        }
        if let Some(n) = self.cap.roll(now) {
            out.push(format_line(&format!(
                "gtunnel: conn ... {n} more in the last minute"
            )));
        }
        out
    }

    fn number(&mut self) -> u64 {
        self.clients += 1;
        self.clients
    }

    /// How a line names a client: gtunnel's number, and at debug the tool's own
    /// id beside it, to find gcloud's or ssh's raw lines for it.
    fn label(&self, n: u64, id: &str) -> String {
        if self.level == LogLevel::Debug {
            format!("{n} ({id})")
        } else {
            n.to_string()
        }
    }

    /// The child is gone: say what is still open, and settle the cap.
    pub fn finish(&mut self) -> Vec<String> {
        self.tick(Instant::now() + HOLD + self.cap.window)
    }
}

fn open_text(label: &str, source: Option<SocketAddr>) -> String {
    match source {
        Some(s) => format!("gtunnel: conn {label} open from {s}"),
        None => format!("gtunnel: conn {label} open"),
    }
}

/// Format a kept log line by sanitizing control characters and prefixing an RFC 3339 timestamp.
pub fn format_line(line: &str) -> String {
    let clean = line
        .trim_start()
        .strip_prefix("debug1: ")
        .unwrap_or(line.trim_start());
    let sanitized: String = clean
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let stamp = crate::timefmt::format_rfc3339_seconds(std::time::SystemTime::now());
    format!("{stamp} {sanitized}\n")
}

/// A stateful filter that buffers Python tracebacks and discards known IAP teardown errors
/// while preserving genuine unhandled application tracebacks.
#[derive(Default)]
pub struct Filter {
    traceback_buf: Vec<String>,
    in_traceback: bool,
}

impl Filter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the buffered traceback is one gcloud prints for something that
    /// is not a failure: its WebSocket teardown, or a local client resetting
    /// its socket. The reset's traceback stays at debug; the close line
    /// already says what happened.
    fn swallowed(&self, level: LogLevel) -> bool {
        let buf = &self.traceback_buf;
        let teardown = buf.iter().any(|l| {
            l.contains("iap_tunnel_lightweight_websocket")
                || l.contains("iap_tunnel_websocket_helper")
        });
        let client_reset = buf.iter().any(|l| l.contains("in RunReceiveLocalData"))
            && buf.iter().any(|l| l.starts_with("ConnectionResetError:"));
        teardown || (client_reset && level != LogLevel::Debug)
    }

    pub fn process_line(&mut self, line: &str, conn: &mut Correlator) -> Vec<String> {
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if self.in_traceback {
            if trimmed.starts_with("  File ")
                || trimmed.starts_with("    ")
                || trimmed.starts_with("Traceback ")
                || trimmed.starts_with("During handling of ")
                || trimmed.is_empty()
                // `OSError: ...`, `ConnectionResetError: ...` and any other
                // exception line, dotted names included
                || is_exception_line(trimmed)
            {
                self.traceback_buf.push(trimmed.to_string());
                return Vec::new();
            }

            // End of traceback encountered
            self.in_traceback = false;
            let mut out = Vec::new();
            if !self.swallowed(conn.level) {
                for tb_line in self.traceback_buf.drain(..) {
                    if keep(&tb_line) {
                        out.push(format_line(&tb_line));
                    }
                }
            } else {
                self.traceback_buf.clear();
            }
            out.extend(conn.feed(trimmed, Instant::now()));
            return out;
        }

        if trimmed == "Traceback (most recent call last):" {
            self.in_traceback = true;
            self.traceback_buf.clear();
            self.traceback_buf.push(trimmed.to_string());
            return Vec::new();
        }

        conn.feed(trimmed, Instant::now())
    }

    pub fn flush_eof(&mut self, level: LogLevel) -> Vec<String> {
        if self.in_traceback {
            self.in_traceback = false;
            if !self.swallowed(level) {
                return self
                    .traceback_buf
                    .drain(..)
                    .filter(|l| keep(l))
                    .map(|l| format_line(&l))
                    .collect();
            }
            self.traceback_buf.clear();
        }
        Vec::new()
    }
}

/// Read lines from an async reader, filter via [`Filter`], and write formatted lines to `out`.
///
/// `conn` is shared with the other stream of the same child, so a connection
/// opened on one and closed on the other still pairs.
///
/// A failing `out` (a full disk, a closed log) costs the output and nothing
/// else. Returning would drop the reader and close the child's pipe, and the
/// correlator would stop seeing an expired login, the ready line and the
/// probes, with nothing saying why. So the reading goes on, and the first
/// error is said once on stderr, which the service manager logs separately.
#[allow(clippy::print_stderr)]
pub async fn pump<R: AsyncBufRead + Unpin, W: Write>(
    mut reader: R,
    out: &mut W,
    conn: SharedCorrelator,
) -> std::io::Result<()> {
    let mut filter = Filter::new();
    let mut buf = Vec::new();
    let mut broken = false;
    let mut emit = |lines: Vec<String>, out: &mut W| {
        for formatted in lines {
            if broken {
                return;
            }
            let wrote = out
                .write_all(formatted.as_bytes())
                .and_then(|()| out.flush());
            if let Err(e) = wrote {
                broken = true;
                eprintln!("gtunnel: log output failed, dropping it: {e}");
            }
        }
    };
    loop {
        buf.clear();
        let bytes_read = reader.read_until(b'\n', &mut buf).await?;
        if bytes_read == 0 {
            break;
        }
        let line_str = String::from_utf8_lossy(&buf);
        // The guard is dropped before the write: it is a std mutex and must
        // never be held across an await, and the write is blocking enough
        let lines = filter.process_line(&line_str, &mut lock(&conn));
        emit(lines, out);
    }
    let level = lock(&conn).level;
    emit(filter.flush_eof(level), out);
    Ok(())
}

/// A poisoned lock means another pump panicked mid-line; the correlator's
/// maps are still sound, and a log writer must not die of someone else's panic.
pub fn lock(conn: &SharedCorrelator) -> std::sync::MutexGuard<'_, Correlator> {
    conn.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_session_iap_would_not_resume_is_stalled_only_after_the_grace_and_from_the_first_refusal() {
        let mut c = Correlator::new(LogLevel::Info);
        let t0 = Instant::now();
        let grace = Duration::from_secs(30);
        assert!(!c.takeover_stalled(t0, grace), "nothing refused yet");
        c.feed(
            "WARNING: [3] Error while connecting [4077: 'Failed to takeover the existing session'].",
            t0,
        );
        assert!(!c.takeover_stalled(t0 + Duration::from_secs(29), grace));
        assert!(c.takeover_stalled(t0 + Duration::from_secs(30), grace));
        // Another refusal later does not move the clock
        c.feed(
            "WARNING: [3] Error while connecting [4077: 'again'].",
            t0 + Duration::from_secs(20),
        );
        assert!(c.takeover_stalled(t0 + Duration::from_secs(30), grace));
        // A line that only looks like it is not it
        let mut other = Correlator::new(LogLevel::Info);
        other.feed(
            "INFO: [3] Reconnecting with URL ['wss://x/v4/reconnect?sid=4077']",
            t0,
        );
        other.feed("[40770: not it]", t0);
        assert!(!other.takeover_stalled(t0 + Duration::from_secs(300), grace));
    }

    use super::*;
    use crate::failure::Failure;
    use crate::loglevel::LogLevel;
    use std::io::Cursor;
    use std::time::{Duration, Instant};

    #[test]
    fn an_old_credential_line_does_not_explain_a_later_exit() {
        let t0 = Instant::now();
        let mut c = Correlator::new(LogLevel::Info);
        assert_eq!(c.stopping_failure(t0), None);
        c.feed("ERROR: Reauthentication required.", t0);
        assert_eq!(
            c.stopping_failure(t0 + Duration::from_secs(5)),
            Some(Failure::LoginExpired)
        );
        assert_eq!(
            c.stopping_failure(
                t0 + crate::settings::LOGS_AUTH_EXIT_WINDOW + Duration::from_secs(1)
            ),
            None
        );
        // A fresh line renews it
        let later = t0 + Duration::from_secs(3600);
        c.feed("Please run: gcloud auth login", later);
        assert_eq!(
            c.stopping_failure(later + Duration::from_secs(1)),
            Some(Failure::LoginExpired)
        );
    }

    #[test]
    fn the_last_stop_class_line_names_the_failure_and_a_network_line_does_not_hide_it() {
        let t0 = Instant::now();
        let mut c = Correlator::new(LogLevel::Info);
        c.feed("ERROR: Failed to impersonate [x].", t0);
        assert_eq!(c.stopping_failure(t0), Some(Failure::ImpersonationDenied));
        // Not stop-class: a restart may well mend it, so it is not recorded
        c.feed(
            "curl: (6) Could not resolve host: oauth2.googleapis.com",
            t0,
        );
        assert_eq!(c.stopping_failure(t0), Some(Failure::ImpersonationDenied));
        // The newer of two stop-class lines is the reason
        c.feed(
            "ERROR: Reauthentication required.",
            t0 + Duration::from_secs(1),
        );
        assert_eq!(
            c.stopping_failure(t0 + Duration::from_secs(2)),
            Some(Failure::LoginExpired)
        );
    }

    #[test]
    fn a_taken_relay_port_is_remembered_apart_from_the_stop_class() {
        let t0 = Instant::now();
        let mut c = Correlator::new(LogLevel::Info);
        assert!(!c.listener_busy(t0));
        c.feed(
            "Error: remote port forwarding failed for listen port 30123",
            t0,
        );
        assert!(c.listener_busy(t0 + Duration::from_secs(1)));
        assert_eq!(c.stopping_failure(t0), None, "a restart is the cure");
        assert!(
            !c.listener_busy(t0 + crate::settings::LOGS_AUTH_EXIT_WINDOW + Duration::from_secs(1))
        );
    }

    #[test]
    fn drops_noisy_debug_lines() {
        assert!(!keep(
            "debug1: channel 200: free: direct-tcpip: listening port 8443"
        ));
        assert!(!keep("debug1: channel 2: new direct-tcpip"));
        assert!(!keep("debug1: kex: algorithm: curve25519-sha256"));
        assert!(!keep("debug1: Exit status 0"));
        assert!(!keep("debug2: fd 3 setting O_NONBLOCK"));
        assert!(!keep("debug3: send packet: type 1"));
    }

    #[test]
    fn keeps_the_forwarding_line_and_reads_no_connection_from_it() {
        assert!(keep(
            "debug1: Local forwarding listening on 127.0.0.1 port 8443."
        ));
        // OpenSSH prints this on every accept, and it says nothing the
        // `channel N: new` line does not, so it is dropped as a duplicate
        assert_eq!(
            classify("debug1: Connection to port 8443 forwarding to 10.0.0.10 port 443 requested."),
            Line::Drop
        );
    }

    // Lines built from the format strings in OpenSSH 10.3 and the gcloud SDK's
    // iap_tunnel.py, with placeholder hosts. The channel name's
    // `%s: listening port %d for %.100s port %d, connect from %.200s port %d to
    // %.100s port %d` is what `free:` prints; the `new` line prints the channel
    // type and may or may not repeat the name, so both shapes are fixtures.
    const SSH_NEW: &str =
        "debug1: channel 2: new direct-tcpip [direct-tcpip] (inactive timeout: 0)";
    const SSH_FREE: &str = "debug1: channel 2: free: direct-tcpip: listening port 8443 for 10.0.0.10 port 443, connect from 127.0.0.1 port 59453 to 127.0.0.1 port 8443, nchannels 3";
    const IAP_OPEN: &str = "INFO: [7] Connecting with URL ['wss://tunnel.cloudproxy.app/v4/connect?project=example-dev-1a2b&port=22&zone=europe-west1-b&instance=bastion&interface=nic0']";
    const IAP_CLOSE: &str = "INFO: [7] Client closed connection from [('127.0.0.1', 54321)].";

    fn run(c: &mut Correlator, lines: &[&str], at: Instant) -> Vec<String> {
        lines.iter().flat_map(|l| c.feed(l, at)).collect()
    }

    fn bodies(lines: &[String]) -> Vec<String> {
        lines
            .iter()
            .map(|l| {
                l.split_once(' ')
                    .map(|x| x.1)
                    .unwrap_or("")
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn a_real_ssh_forward_yields_one_open_and_one_close_with_the_source_port() {
        let t0 = Instant::now();
        let mut c = Correlator::new(LogLevel::Info);
        let mut out = run(
            &mut c,
            &[
                "debug1: Connection to port 8443 forwarding to 10.0.0.10 port 443 requested.",
                SSH_NEW,
            ],
            t0,
        );
        // The open is held back so a probe's never reaches the log
        assert!(out.is_empty(), "{out:?}");
        out.extend(c.feed(SSH_FREE, t0 + Duration::from_millis(1500)));
        assert_eq!(
            bodies(&out),
            vec![
                "gtunnel: conn 1 open",
                "gtunnel: conn 1 from 127.0.0.1:59453 closed after 1.5s",
            ]
        );
    }

    #[test]
    fn an_ssh_new_line_that_names_the_source_puts_it_on_the_open() {
        let mut c = Correlator::new(LogLevel::Info);
        let t0 = Instant::now();
        let new = "debug1: channel 4: new direct-tcpip [direct-tcpip: listening port 8443 for 10.0.0.10 port 443, connect from 127.0.0.1 port 60001 to 127.0.0.1 port 8443] (inactive timeout: 0)";
        run(&mut c, &[new], t0);
        let out = c.tick(t0 + Duration::from_secs(3));
        assert_eq!(
            bodies(&out),
            vec!["gtunnel: conn 1 open from 127.0.0.1:60001"]
        );
    }

    #[test]
    fn a_jump_tunnel_logs_no_conn_line_for_its_own_iap_transport() {
        let t0 = Instant::now();
        let mut c = Correlator::new(LogLevel::Info).with_backend(Backend::Ssh);
        let mut out = run(&mut c, &[IAP_OPEN, SSH_NEW], t0);
        out.extend(c.feed(SSH_FREE, t0 + Duration::from_millis(1000)));
        out.extend(c.tick(t0 + Duration::from_secs(5)));
        assert_eq!(
            bodies(&out),
            vec![
                "gtunnel: conn 1 open",
                "gtunnel: conn 1 from 127.0.0.1:59453 closed after 1.0s"
            ]
        );
        // The other way round: an IAP tunnel has no ssh channels of its own
        let mut c = Correlator::new(LogLevel::Info).with_backend(Backend::Iap);
        let out = run(&mut c, &[SSH_NEW, SSH_FREE], t0);
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn a_close_with_no_open_still_logs() {
        let mut c = Correlator::new(LogLevel::Info);
        let out = run(&mut c, &[SSH_FREE], Instant::now());
        assert_eq!(
            bodies(&out),
            vec!["gtunnel: conn 1 from 127.0.0.1:59453 closed"]
        );
    }

    #[test]
    fn a_connection_still_open_after_the_hold_is_logged_by_the_tick() {
        let mut c = Correlator::new(LogLevel::Info);
        let t0 = Instant::now();
        run(&mut c, &[IAP_OPEN], t0);
        assert!(c.tick(t0 + Duration::from_millis(500)).is_empty());
        let out = c.tick(t0 + Duration::from_secs(3));
        assert_eq!(bodies(&out), vec!["gtunnel: conn 1 open"]);
        // Once said, it is not said again
        assert!(c.tick(t0 + Duration::from_secs(4)).is_empty());
    }

    #[test]
    fn a_real_gcloud_session_yields_its_close_with_the_client_address() {
        let mut c = Correlator::new(LogLevel::Info);
        let t0 = Instant::now();
        let mut out = run(
            &mut c,
            &[
                "Testing if tunnel connection works.",
                "INFO: [-1] Connecting with URL ['wss://tunnel.cloudproxy.app/v4/connect?project=example-dev-1a2b']",
                "Listening on port [2222].",
                "INFO: [-1] Client closed connection from [('127.0.0.1', 50000)].",
                IAP_OPEN,
            ],
            t0,
        );
        out.extend(c.feed(IAP_CLOSE, t0 + Duration::from_secs(12)));
        let b = bodies(&out);
        assert_eq!(b[0], "Testing if tunnel connection works.");
        assert_eq!(b[1], "Listening on port [2222].");
        // The id -1 pair is gcloud's own start-up self-test, not a client
        assert_eq!(
            &b[2..],
            [
                "gtunnel: conn 1 open",
                "gtunnel: conn 1 from 127.0.0.1:54321 closed after 12.0s"
            ]
        );
    }

    #[test]
    fn the_listening_line_is_readiness() {
        assert_eq!(
            classify("debug1: Local forwarding listening on 127.0.0.1 port 8443."),
            Line::Ready { port: 8443 }
        );
        assert_eq!(
            classify("Listening on port [15432]."),
            Line::Ready { port: 15432 }
        );
    }

    #[test]
    fn a_correlator_knows_its_gcloud_listened() {
        let mut c = Correlator::new(LogLevel::Info);
        assert!(!c.has_listened());
        c.feed("Listening on port [15001].", Instant::now());
        assert!(c.has_listened());
    }

    #[test]
    fn a_listen_on_another_port_is_not_this_tunnel_listening() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("t.ready");
        let mut c = Correlator::new(LogLevel::Info).with_ready(file, Some(8443));
        c.feed("Listening on port [9999].", Instant::now());
        assert!(!c.has_listened());
        c.feed("Listening on port [8443].", Instant::now());
        assert!(c.has_listened());
    }

    // What gcloud prints for a client connection that IAP refused once the check is off
    const REFUSED_TRACE: &str = "googlecloudsdk.api_lib.compute.iap_tunnel_websocket.ConnectionCreationError: Error while connecting [4003: 'failed to connect to backend']. (Failed to connect to port 22)";
    const REAUTH_TRACE: &str = "google.auth.exceptions.RefreshError: Reauthentication failed. cannot prompt during non-interactive execution.";

    #[test]
    fn a_refused_client_connection_stays_in_the_log_and_reads_as_a_refusal() {
        assert!(
            matches!(classify(REFUSED_TRACE), Line::Keep(_)),
            "the watchdog reads the written log"
        );
        assert!(crate::probe::is_refusal(REFUSED_TRACE));
    }

    #[test]
    fn an_expired_login_on_a_client_connection_is_a_stopping_failure() {
        let mut c = Correlator::new(LogLevel::Info);
        c.feed("Listening on port [15001].", Instant::now());
        c.feed(
            "ERROR:root:Error while receiving from client.",
            Instant::now(),
        );
        c.feed(REAUTH_TRACE, Instant::now());
        assert_eq!(
            c.stopping_failure(Instant::now()),
            Some(crate::failure::Failure::LoginExpired)
        );
        assert!(matches!(classify(REAUTH_TRACE), Line::Keep(_)));
    }

    #[test]
    fn readiness_writes_the_ready_file_once_for_the_tunnels_own_port() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("com.gtunnel.dev.db.ready");
        let mut c = Correlator::new(LogLevel::Info).with_ready(file.clone(), Some(8443));
        c.feed("Listening on port [9999].", Instant::now());
        assert!(!file.exists(), "another port is not this tunnel");
        c.feed("Listening on port [8443].", Instant::now());
        assert_eq!(
            std::fs::read_to_string(&file).expect("ready").trim(),
            "8443"
        );
    }

    #[test]
    fn a_probe_connection_writes_no_line() {
        let dir = tempfile::tempdir().expect("tempdir");
        crate::probe::watch_probes(dir.path(), 8443).expect("watch");
        crate::probe::register_probe_in(dir.path(), 8443, 59453);
        let t0 = Instant::now();
        let mut c = Correlator::new(LogLevel::Info).with_probes(dir.path().to_path_buf(), 8443);
        let mut out = run(&mut c, &[SSH_NEW], t0);
        out.extend(c.feed(SSH_FREE, t0 + Duration::from_millis(40)));
        out.extend(c.tick(t0 + Duration::from_secs(5)));
        assert!(out.is_empty(), "{out:?}");

        // A different client on the same port is not a probe
        let mut c = Correlator::new(LogLevel::Info).with_probes(dir.path().to_path_buf(), 8443);
        let other = SSH_FREE.replace("59453", "59999");
        let out = c.feed(&other, t0);
        assert_eq!(out.len(), 1, "{out:?}");
    }

    #[test]
    fn a_burst_past_the_cap_becomes_one_summary_line() {
        let mut c = Correlator::new(LogLevel::Info).with_cap(5, Duration::from_secs(60));
        let t0 = Instant::now();
        let mut out = Vec::new();
        for n in 0..10 {
            out.extend(c.feed(&format!("INFO: [{n}] Connecting with URL ['x']"), t0));
            out.extend(c.feed(
                &format!(
                    "INFO: [{n}] Client closed connection from [('127.0.0.1', {})].",
                    40000 + n
                ),
                t0,
            ));
        }
        assert_eq!(out.len(), 5, "{out:?}");
        let out = c.tick(t0 + Duration::from_secs(61));
        assert_eq!(
            bodies(&out),
            vec!["gtunnel: conn ... 15 more in the last minute"]
        );
        assert!(c.tick(t0 + Duration::from_secs(130)).is_empty());
    }

    #[test]
    fn a_cap_window_ends_when_it_has_run_its_whole_length_and_not_before() {
        let t0 = Instant::now();
        let mut cap = RateCap::new(1, Duration::from_secs(60));
        assert!(cap.admit(t0));
        assert!(!cap.admit(t0));
        assert!(!cap.admit(t0));
        assert_eq!(cap.roll(t0 + Duration::from_millis(59_999)), None);
        assert_eq!(cap.roll(t0 + Duration::from_secs(60)), Some(2));
        // The window starts over: the first line of the next is admitted
        assert!(cap.admit(t0 + Duration::from_secs(60)));
    }

    #[test]
    fn a_window_that_swallowed_nothing_owes_no_summary() {
        let t0 = Instant::now();
        let mut cap = RateCap::new(5, Duration::from_secs(60));
        assert!(cap.admit(t0));
        assert_eq!(cap.roll(t0 + Duration::from_secs(60)), None);
        assert_eq!(cap.roll(t0 + Duration::from_secs(600)), None);
    }

    #[test]
    fn the_end_of_a_run_says_what_is_still_open_and_settles_the_cap() {
        let mut c = Correlator::new(LogLevel::Info).with_cap(1, Duration::from_secs(60));
        let t0 = Instant::now();
        // Two complete clients: four lines against a cap of one, so three are
        // swallowed
        let mut out = Vec::new();
        for n in 0..2 {
            out.extend(c.feed(&format!("INFO: [{n}] Connecting with URL ['x']"), t0));
            out.extend(c.feed(
                &format!(
                    "INFO: [{n}] Client closed connection from [('127.0.0.1', {})].",
                    40000 + n
                ),
                t0,
            ));
        }
        assert_eq!(out.len(), 1, "{out:?}");
        // A third is still open when the child goes
        assert!(c.feed("INFO: [9] Connecting with URL ['x']", t0).is_empty());
        let out = c.finish();
        assert_eq!(
            bodies(&out),
            vec![
                "gtunnel: conn ... 3 more in the last minute".to_string(),
                "gtunnel: conn 3 open".to_string(),
            ],
            "{out:?}"
        );
        // Nothing is owed twice
        assert!(c.finish().is_empty());
    }

    #[test]
    fn every_gcloud_teardown_marker_is_dropped_on_its_own() {
        for marker in [
            "iap_tunnel_lightweight_websocket",
            "iap_tunnel_websocket_helper",
            "AttributeError: 'NoneType' object has no attribute 'close'",
            "OSError: [Errno 9] Bad file descriptor",
            "self._wait_for_socket_to_ready",
            "self._websocket.run_forever",
            "self.sock.close()",
            "select.select([self.sock]",
            "During handling of the above exception, another exception occurred:",
        ] {
            let line = format!("    noise before {marker} noise after");
            assert_eq!(classify(&line), Line::Drop, "{marker}");
        }
    }

    #[test]
    fn a_reset_line_is_read_as_a_reset_only_when_both_halves_are_there() {
        let reset = "ERROR: [5] Error during local connection to [('127.0.0.1', 8443)]: [Errno 104] Connection reset by peer";
        assert!(
            matches!(classify_iap_reset(reset), Some(Line::Conn(ev)) if ev.phase == Phase::Reset)
        );
        // The right start with another reason is a failure to show
        assert!(classify_iap_reset(
            "ERROR: [5] Error during local connection to [('127.0.0.1', 8443)]: [Errno 111] Connection refused"
        )
        .is_none());
        // The right reason after another start is not this event
        assert!(classify_iap_reset(
            "ERROR: [5] Something else entirely: [Errno 104] Connection reset by peer"
        )
        .is_none());
    }

    #[test]
    fn each_kind_of_traceback_line_is_held_with_its_traceback() {
        // Each line is one only one of the tests the filter applies, so a
        // condition that lets one of them through unheld ends the traceback
        // there
        for held in [
            "  File \"/x/y.py\", line 3, in run",
            "    self.sock.send(data)",
            "Traceback (most recent call last):",
            "During handling of the above exception, another exception occurred:",
            "",
            "SomeCustomError: boom",
            "OSError: [Errno 9] Bad file descriptor",
            "AttributeError: 'NoneType' object has no attribute 'close'",
            "ConnectionResetError: [Errno 104] Connection reset by peer",
            "TypeError: an integer is required",
            "ValueError: I/O operation on closed file",
            "websocket._exceptions.WebSocketConnectionClosedException: gone",
        ] {
            let mut f = Filter::new();
            let mut c = Correlator::new(LogLevel::Info);
            assert!(f
                .process_line("Traceback (most recent call last):", &mut c)
                .is_empty());
            assert!(f.process_line(held, &mut c).is_empty(), "{held:?}");
            assert!(f.in_traceback, "{held:?} ended the traceback");
            assert_eq!(f.traceback_buf.last().map(String::as_str), Some(held));
        }
    }

    #[test]
    fn quiet_drops_connection_lines() {
        let mut c = Correlator::new(LogLevel::Quiet);
        let t0 = Instant::now();
        let mut out = run(&mut c, &[SSH_NEW, IAP_OPEN], t0);
        out.extend(c.feed(SSH_FREE, t0));
        out.extend(c.feed(IAP_CLOSE, t0));
        out.extend(c.tick(t0 + Duration::from_secs(9)));
        assert!(out.is_empty(), "{out:?}");
        // Failures still get through
        assert_eq!(c.feed("ERROR: failed to connect", t0).len(), 1);
    }

    // ssh reports a refused jump target at INFO, so quiet has to ask for INFO
    // and the filter has to let that line through while it drops the rest
    #[test]
    fn quiet_keeps_a_refused_channel_and_still_drops_the_debug_lines() {
        let mut c = Correlator::new(LogLevel::Quiet);
        let t0 = Instant::now();
        let refused = "channel 3: open failed: connect failed: Connection refused";
        let out = c.feed(refused, t0);
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0].contains(refused), "{out:?}");
        assert!(c.feed("debug1: channel 3: free: x", t0).is_empty());
    }

    #[test]
    fn an_ipv6_client_is_read_from_both_backends() {
        let ssh = classify("debug1: channel 3: free: direct-tcpip: listening port 8443 for db.internal port 443, connect from ::1 port 5000 to ::1 port 8443, nchannels 2");
        let Line::Conn(ev) = ssh else {
            panic!("{ssh:?}")
        };
        assert_eq!(ev.source, Some("[::1]:5000".parse().unwrap()));
        let iap = classify("INFO: [3] Client closed connection from [('::1', 5001, 0, 0)].");
        let Line::Conn(ev) = iap else {
            panic!("{iap:?}")
        };
        assert_eq!(ev.source, Some("[::1]:5001".parse().unwrap()));
    }

    #[test]
    fn unrelated_ssh_channels_are_not_connections() {
        assert_eq!(
            classify("debug1: channel 0: new session [client-session] (inactive timeout: 0)"),
            Line::Drop
        );
        assert_eq!(
            classify("debug1: channel 0: free: client-session, nchannels 1"),
            Line::Drop
        );
    }

    #[test]
    fn the_connection_line_formats_are_measured_in_cells() {
        let line = format_line("gtunnel: conn 1 open");
        assert_eq!(
            line.chars().count(),
            "2026-10-27T01:50:00Z ".chars().count() + "gtunnel: conn 1 open\n".chars().count()
        );
    }

    #[test]
    fn an_iap_close_code_is_kept_and_an_ordinary_close_is_not() {
        assert!(keep(
            "INFO: [3] Received WebSocket Close message [4004: 'reauthentication required']."
        ));
        assert!(!keep("INFO: [0] Received WebSocket Close message [9: 9]."));
    }

    // Characterization: these are kept today, and the hint rows rely on it
    #[test]
    fn reconnect_lines_are_kept() {
        assert!(keep(
            "INFO: [3] Reconnecting with URL ['wss://tunnel.cloudproxy.app/v4/reconnect?sid=x']"
        ));
        assert!(keep("WARNING: [3] Unable to reconnect within [900000] ms"));
    }

    #[test]
    fn keeps_gcloud_and_general_lines() {
        assert!(keep("Listening on port [15432]."));
        assert!(keep("WARNING: connection retry"));
        assert!(keep("ERROR: failed to connect"));
        assert!(keep("Traceback (most recent call last):"));
    }

    #[test]
    fn drops_routine_iap_info_lines() {
        assert!(!keep(
            "INFO: [0] Connecting with URL ['wss://tunnel.cloudproxy.app/v4/connect...']"
        ));
        assert!(!keep(
            "INFO: [0] Client closed connection from [('127.0.0.1', 59102)]."
        ));
        assert!(!keep("INFO: [0] Received WebSocket Close message [9: 9]."));
        assert!(!keep("INFO: [0] Error while receiving from WebSocket."));
        assert!(!keep(
            "INFO: [31] Error [[Errno 9] Bad file descriptor] while sending to client."
        ));
    }

    #[test]
    fn drops_known_iap_websocket_teardown_lines() {
        assert!(!keep("  File \"/opt/homebrew/share/google-cloud-sdk/lib/googlecloudsdk/api_lib/compute/iap_tunnel_lightweight_websocket.py\", line 240, in run_forever"));
        assert!(!keep(
            "AttributeError: 'NoneType' object has no attribute 'close'"
        ));
        assert!(!keep("OSError: [Errno 9] Bad file descriptor"));
    }

    #[test]
    fn format_line_adds_timestamp_and_sanitizes() {
        let formatted = format_line("hello\tworld\n");
        assert!(formatted.ends_with("hello world \n"));
        // RFC3339 timestamp prefix like "2026-10-25T01:50:00Z "
        assert!(formatted.contains("Z hello"));
    }

    #[tokio::test]
    async fn pump_filters_and_formats_stream() {
        let input = "debug1: noise\ndebug1: Local forwarding listening on 127.0.0.1 port 8443.\ndebug2: more noise\nListening on port [15432].\n";
        let reader = Cursor::new(input.as_bytes());
        let mut out = Vec::new();

        pump(reader, &mut out, Correlator::new(LogLevel::Info).share())
            .await
            .expect("pump");
        let output = String::from_utf8(out).expect("utf8");

        assert!(!output.contains("noise"));
        assert!(output.contains("Local forwarding listening on"));
        assert!(output.contains("Listening on port [15432]."));
    }

    struct FullDisk;
    impl Write for FullDisk {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("no space left on device"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    // The pipe closing under a child is what hid an expired login from the
    // supervisor, so the proof is the last line, read after the first failure
    #[tokio::test]
    async fn a_pump_whose_writer_fails_keeps_reading_and_still_sees_expired_credentials() {
        let conn = Correlator::new(LogLevel::Info).share();
        let input = b"first line\nsecond line\nERROR: Reauthentication required.\n";
        let reader = tokio::io::BufReader::new(&input[..]);
        pump(reader, &mut FullDisk, conn.clone())
            .await
            .expect("a write error is not a read error");
        assert_eq!(
            lock(&conn).stopping_failure(std::time::Instant::now()),
            Some(Failure::LoginExpired)
        );
    }

    #[tokio::test]
    async fn pump_handles_partial_line_at_eof() {
        let input = "partial line without newline";
        let reader = Cursor::new(input.as_bytes());
        let mut out = Vec::new();

        pump(reader, &mut out, Correlator::new(LogLevel::Info).share())
            .await
            .expect("pump");
        let output = String::from_utf8(out).expect("utf8");

        assert!(output.contains("partial line without newline"));
        assert!(output.ends_with('\n'));
    }

    #[tokio::test]
    async fn pump_handles_lossy_utf8() {
        let input = b"invalid \xff\xfe utf8\n";
        let reader = Cursor::new(&input[..]);
        let mut out = Vec::new();

        pump(reader, &mut out, Correlator::new(LogLevel::Info).share())
            .await
            .expect("pump");
        let output = String::from_utf8(out).expect("utf8");

        assert!(output.contains("invalid"));
        assert!(output.contains('\u{FFFD}'));
    }

    #[tokio::test]
    async fn pump_drops_iap_websocket_teardown_tracebacks_and_info_lines() {
        let input = r#"Testing if tunnel connection works.
INFO: [-1] Connecting with URL ['wss://tunnel.cloudproxy.app/v4/connect?project=example-dev-1a2b&port=22&newWebsocket=True&zone=europe-west1-b&instance=bastion&interface=nic0']
Listening on port [2222].
INFO: [-1] Error while receiving from WebSocket.
Traceback (most recent call last):
  File "/opt/homebrew/share/google-cloud-sdk/lib/googlecloudsdk/api_lib/compute/iap_tunnel_lightweight_websocket.py", line 240, in run_forever
    self._wait_for_socket_to_ready(timeout=WEBSOCKET_RETRY_TIMEOUT_SECS)
OSError: [Errno 9] Bad file descriptor

During handling of the above exception, another exception occurred:

Traceback (most recent call last):
  File "/opt/homebrew/share/google-cloud-sdk/lib/googlecloudsdk/api_lib/compute/iap_tunnel_websocket_helper.py", line 269, in _ReceiveFromWebSocket
    self._websocket.run_forever(origin=TUNNEL_CLOUDPROXY_ORIGIN, sslopt=self._sslopt)
  File "/opt/homebrew/share/google-cloud-sdk/lib/googlecloudsdk/api_lib/compute/iap_tunnel_lightweight_websocket.py", line 253, in run_forever
    self.close()
  File "/opt/homebrew/share/google-cloud-sdk/lib/googlecloudsdk/api_lib/compute/iap_tunnel_lightweight_websocket.py", line 194, in close
    self.sock.close()
AttributeError: 'NoneType' object has no attribute 'close'
INFO: [0] Connecting with URL ['wss://tunnel.cloudproxy.app/v4/connect?project=example-dev-1a2b&port=22&newWebsocket=True&zone=europe-west1-b&instance=bastion&interface=nic0']
INFO: [0] Client closed connection from [('127.0.0.1', 59102)].
INFO: [0] Received WebSocket Close message [9: 9].
"#;
        let reader = Cursor::new(input.as_bytes());
        let mut out = Vec::new();
        pump(reader, &mut out, Correlator::new(LogLevel::Info).share())
            .await
            .expect("pump");
        let output = String::from_utf8(out).expect("utf8");

        assert!(output.contains("Listening on port [2222]."));
        assert!(!output.contains("Traceback"));
        assert!(!output.contains("AttributeError"));
        assert!(!output.contains("INFO: ["));
    }

    #[tokio::test]
    async fn pump_preserves_real_exceptions() {
        let input = "Traceback (most recent call last):\n  File \"script.py\", line 10, in <module>\nValueError: invalid literal for int()\n";
        let reader = Cursor::new(input.as_bytes());
        let mut out = Vec::new();
        pump(reader, &mut out, Correlator::new(LogLevel::Info).share())
            .await
            .expect("pump");
        let output = String::from_utf8(out).expect("utf8");

        assert!(output.contains("Traceback"));
        assert!(output.contains("ValueError: invalid literal for int()"));
    }

    // A restart can mend these, so they are the exits a supervisor waits out
    // instead of counting against the budget
    #[test]
    fn the_last_classified_line_decides_whether_an_exit_was_the_network() {
        let t0 = Instant::now();
        let mut c = Correlator::new(LogLevel::Info);
        assert_eq!(c.outage_failure(t0), None);
        c.feed(
            "curl: (6) Could not resolve host: oauth2.googleapis.com",
            t0,
        );
        assert_eq!(c.outage_failure(t0), Some(Failure::Network));
        c.feed("ERROR: connect to host timed out", t0);
        assert_eq!(c.outage_failure(t0), Some(Failure::Timeout));
        // Newer and not a network line: that is what this exit was
        c.feed("ERROR: Quota exceeded for quota metric", t0);
        assert_eq!(c.outage_failure(t0), None);
        // An old line is not this exit
        c.feed("No route to host", t0);
        assert_eq!(
            c.outage_failure(t0 + crate::settings::LOGS_AUTH_EXIT_WINDOW + Duration::from_secs(1)),
            None
        );
    }

    #[test]
    fn a_network_line_after_a_login_line_leaves_the_login_as_the_stopping_reason() {
        let t0 = Instant::now();
        let mut c = Correlator::new(LogLevel::Info);
        c.feed("ERROR: Reauthentication required.", t0);
        c.feed("Could not resolve host: oauth2.googleapis.com", t0);
        assert_eq!(c.outage_failure(t0), Some(Failure::Network));
        assert_eq!(c.stopping_failure(t0), Some(Failure::LoginExpired));
    }

    // What gcloud prints when the local client dies mid-transfer: a crashed
    // MongoDB Compass renderer took its SSH socket down with a reset
    const IAP_RESET: &str = "ERROR: [7] Error during local connection to [('127.0.0.1', 54321)]: [Errno 104] Connection reset by peer";
    const IAP_RESET_TRACEBACK: &str = r#"Traceback (most recent call last):
  File "/usr/lib/google-cloud-sdk/lib/googlecloudsdk/command_lib/compute/iap_tunnel.py", line 814, in RunReceiveLocalData
    data = conn.recv(utils.SUBPROTOCOL_MAX_DATA_FRAME_SIZE)
ConnectionResetError: [Errno 104] Connection reset by peer"#;

    fn reset_session() -> String {
        format!("{IAP_OPEN}\n{IAP_RESET}\n{IAP_RESET_TRACEBACK}\n{IAP_CLOSE}\n")
    }

    async fn pump_at(level: LogLevel, input: &str) -> String {
        let mut out = Vec::new();
        pump(
            Cursor::new(input.as_bytes()),
            &mut out,
            Correlator::new(level).share(),
        )
        .await
        .expect("pump");
        String::from_utf8(out).expect("utf8")
    }

    #[test]
    fn a_client_reset_is_said_on_the_close_line_as_the_clients_doing() {
        let t0 = Instant::now();
        let mut c = Correlator::new(LogLevel::Info);
        let mut out = run(&mut c, &[IAP_OPEN], t0);
        out.extend(c.feed(IAP_RESET, t0 + Duration::from_secs(360)));
        out.extend(c.feed(IAP_CLOSE, t0 + Duration::from_millis(360_200)));
        assert_eq!(
            bodies(&out),
            vec![
                "gtunnel: conn 1 open",
                "gtunnel: conn 1 from 127.0.0.1:54321 reset by the client after 360.2s, \
                 the tunnel is still up",
            ]
        );
    }

    #[tokio::test]
    async fn a_client_reset_leaves_no_error_or_traceback_at_info() {
        let output = pump_at(LogLevel::Info, &reset_session()).await;
        assert!(output.contains("reset by the client"), "{output}");
        assert!(!output.contains("ERROR"), "{output}");
        assert!(!output.contains("Traceback"), "{output}");
        assert!(!output.contains("ConnectionResetError"), "{output}");
        assert!(!output.contains("RunReceiveLocalData"), "{output}");
    }

    #[tokio::test]
    async fn debug_keeps_gclouds_own_lines_for_a_client_reset() {
        let output = pump_at(LogLevel::Debug, &reset_session()).await;
        assert!(output.contains("reset by the client"), "{output}");
        assert!(output.contains("Error during local connection"), "{output}");
        assert!(output.contains("RunReceiveLocalData"), "{output}");
        assert!(output.contains("ConnectionResetError"), "{output}");
    }

    #[tokio::test]
    async fn a_reset_traceback_from_anywhere_else_is_kept() {
        let input = "Traceback (most recent call last):\n  File \"script.py\", line 10, in <module>\nConnectionResetError: [Errno 104] Connection reset by peer\n";
        let output = pump_at(LogLevel::Info, input).await;
        assert!(output.contains("Traceback"), "{output}");
        assert!(output.contains("ConnectionResetError"), "{output}");
    }

    // The tunnel is fine; the watchdog, the breaker and the supervisor's exit
    // reading must not take a client's crash for an outage
    #[test]
    fn a_client_reset_is_no_failure() {
        let t0 = Instant::now();
        assert_eq!(Failure::from_line(IAP_RESET), None);
        let mut c = Correlator::new(LogLevel::Info);
        run(&mut c, &[IAP_OPEN, IAP_RESET, IAP_CLOSE], t0);
        assert_eq!(c.outage_failure(t0), None);
        assert_eq!(c.stopping_failure(t0), None);
    }

    // OpenSSH 8.9 (Ubuntu 22.04) prints a forward's open as `new [direct-tcpip]`;
    // only the newer `new direct-tcpip` was read, so a jump tunnel there logged
    // its closes with no open and no duration
    const SSH_NEW_89: &str = "debug1: channel 1: new [direct-tcpip]";
    const SSH_FREE_89: &str = "debug1: channel 1: free: direct-tcpip: listening port 18999 for 127.0.0.1 port 22, connect from 127.0.0.1 port 37846 to 127.0.0.1 port 18999, nchannels 2";

    #[test]
    fn openssh_8_9s_open_line_is_read_so_a_jump_close_has_its_duration() {
        let t0 = Instant::now();
        let mut c = Correlator::new(LogLevel::Info).with_backend(Backend::Ssh);
        let mut out = run(&mut c, &[SSH_NEW_89], t0);
        out.extend(c.feed(SSH_FREE_89, t0 + Duration::from_millis(1500)));
        assert_eq!(
            bodies(&out),
            vec![
                "gtunnel: conn 1 open",
                "gtunnel: conn 1 from 127.0.0.1:37846 closed after 1.5s",
            ]
        );
    }

    // gcloud's ids count gtunnel's own probes, which the log hides, so they
    // jumped (iap-0, then iap-95); ssh reuses its channel numbers, so one log
    // held `ssh-2` twice. gtunnel numbers the clients it writes about itself,
    // the same way on both backends
    #[test]
    fn clients_are_numbered_in_the_order_they_are_written_on_both_backends() {
        let t0 = Instant::now();
        let mut c = Correlator::new(LogLevel::Info);
        let iap = |n: u32, port: u16| {
            (
                format!(
                    "INFO: [{n}] Connecting with URL ['wss://tunnel.cloudproxy.app/v4/connect']"
                ),
                format!("INFO: [{n}] Client closed connection from [('127.0.0.1', {port})]."),
            )
        };
        let (open0, close0) = iap(0, 40001);
        let (open95, close95) = iap(95, 40002);
        let mut out = run(&mut c, &[&open0, &close0], t0);
        out.extend(run(&mut c, &[&open95, &close95], t0));
        assert_eq!(
            bodies(&out),
            vec![
                "gtunnel: conn 1 open",
                "gtunnel: conn 1 from 127.0.0.1:40001 closed after 0.0s",
                "gtunnel: conn 2 open",
                "gtunnel: conn 2 from 127.0.0.1:40002 closed after 0.0s",
            ]
        );

        let mut c = Correlator::new(LogLevel::Info).with_backend(Backend::Ssh);
        let out = run(&mut c, &[SSH_NEW, SSH_FREE, SSH_NEW, SSH_FREE], t0);
        let b = bodies(&out);
        assert!(b[1].starts_with("gtunnel: conn 1 from"), "{b:?}");
        assert!(b[3].starts_with("gtunnel: conn 2 from"), "{b:?}");
    }

    #[test]
    fn debug_names_the_tools_own_id_beside_the_number() {
        let t0 = Instant::now();
        let mut c = Correlator::new(LogLevel::Debug);
        let mut out = run(&mut c, &[IAP_OPEN], t0);
        out.extend(c.feed(IAP_CLOSE, t0 + Duration::from_secs(12)));
        assert_eq!(
            bodies(&out),
            vec![
                "gtunnel: conn 1 (iap-7) open",
                "gtunnel: conn 1 (iap-7) from 127.0.0.1:54321 closed after 12.0s",
            ]
        );
    }

    // A 4010 is IAP saying the target hung up: on a bastion's port 22, sshd
    // dropping a client that stopped answering its keepalives (#458)
    const IAP_4010: &str =
        "INFO: [7] Received WebSocket Close message [4010: 'destination read failed'].";

    #[test]
    fn a_4010_close_is_kept_and_the_close_line_says_the_target_ended_it() {
        let t0 = Instant::now();
        let mut c = Correlator::new(LogLevel::Info);
        let mut out = run(&mut c, &[IAP_OPEN], t0);
        out.extend(c.feed(IAP_4010, t0 + Duration::from_secs(593)));
        out.extend(c.feed(IAP_CLOSE, t0 + Duration::from_millis(593_300)));
        assert_eq!(
            bodies(&out),
            vec![
                "gtunnel: conn 1 open",
                IAP_4010,
                "gtunnel: conn 1 from 127.0.0.1:54321 closed by the target after 593.3s",
            ]
        );
        // The session was the client's; the tunnel is fine
        assert_eq!(Failure::from_line(IAP_4010), None);
        assert_eq!(c.outage_failure(t0), None);
    }

    // What followed the 4010 in the incident's log: gcloud's follow-ons, a
    // traceback ending in a dotted exception name the filter did not know,
    // and the blank lines after it
    #[tokio::test]
    async fn gclouds_teardown_after_a_closed_session_leaves_nothing_at_info() {
        let input = "INFO: [192] Error [[Errno 32] Broken pipe] while sending to client.
INFO: [224] Error while processing Data message.
Traceback (most recent call last):
  File \"/usr/lib/google-cloud-sdk/lib/googlecloudsdk/api_lib/compute/iap_tunnel_websocket_helper.py\", line 227, in _OnData
    self._on_data(binary_data)
  File \"/usr/lib/google-cloud-sdk/lib/googlecloudsdk/api_lib/compute/iap_tunnel_lightweight_websocket.py\", line 312, in _throw_on_non_retriable_exception
    raise websocket_exceptions.WebSocketConnectionClosedException(
websocket._exceptions.WebSocketConnectionClosedException: Connection closed while waiting for retry.


Listening on port [2222].
";
        let output = pump_at(LogLevel::Info, input).await;
        assert_eq!(
            bodies(&output.lines().map(str::to_string).collect::<Vec<_>>()),
            vec!["Listening on port [2222]."],
            "{output}"
        );
    }

    // A real exception with a dotted name, outside gcloud's teardown, is kept
    #[tokio::test]
    async fn a_dotted_exception_outside_the_teardown_is_kept_whole() {
        let input = "Traceback (most recent call last):\n  File \"script.py\", line 3, in <module>\npkg.errors.CustomError: something broke\n";
        let output = pump_at(LogLevel::Info, input).await;
        assert!(output.contains("Traceback"), "{output}");
        assert!(
            output.contains("pkg.errors.CustomError: something broke"),
            "{output}"
        );
    }

    // OpenSSH 8.9's lines for one SOCKS client: the channel opens as
    // `dynamic-tcpip`, and its close names where the client went (#457)
    const SOCKS_NEW: &str = "debug1: channel 1: new [dynamic-tcpip]";
    const SOCKS_FREE: &str = "debug1: channel 1: free: direct-tcpip: listening port 1080 for db.internal port 27017, connect from 127.0.0.1 port 44878 to 127.0.0.1 port 1080, nchannels 2";

    #[test]
    fn a_socks_client_is_a_connection_and_its_close_says_where_it_went() {
        let t0 = Instant::now();
        let mut c = Correlator::new(LogLevel::Info).with_backend(Backend::Ssh);
        let mut out = run(&mut c, &[SOCKS_NEW], t0);
        out.extend(c.feed(SOCKS_FREE, t0 + Duration::from_secs(12)));
        assert_eq!(
            bodies(&out),
            vec![
                "gtunnel: conn 1 open",
                "gtunnel: conn 1 from 127.0.0.1:44878 to db.internal:27017 closed after 12.0s",
            ]
        );
        // A jump tunnel's destination is the tunnel's own, so it is not repeated
        let mut c = Correlator::new(LogLevel::Info).with_backend(Backend::Ssh);
        let out = run(&mut c, &[SSH_NEW_89, SSH_FREE_89], t0);
        assert!(!bodies(&out)[1].contains(" to "), "{out:?}");
    }

    // A SOCKS client that greets and never asks for a destination, which is
    // all the health probe does, closes as `free: dynamic-tcpip`; its open was
    // left unpaired in the log (#478)
    const SOCKS_GREETED_FREE: &str = "debug1: channel 1: free: dynamic-tcpip, nchannels 2";

    #[test]
    fn a_socks_greeting_that_asks_for_nothing_writes_no_line() {
        let t0 = Instant::now();
        let mut c = Correlator::new(LogLevel::Info).with_backend(Backend::Ssh);
        let mut out = run(&mut c, &[SOCKS_NEW], t0);
        out.extend(c.feed(SOCKS_GREETED_FREE, t0 + Duration::from_millis(20)));
        out.extend(c.tick(t0 + Duration::from_secs(5)));
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn a_socks_client_that_lingered_and_asked_for_nothing_is_still_closed() {
        let t0 = Instant::now();
        let mut c = Correlator::new(LogLevel::Info).with_backend(Backend::Ssh);
        let mut out = run(&mut c, &[SOCKS_NEW], t0);
        out.extend(c.tick(t0 + Duration::from_secs(3)));
        out.extend(c.feed(SOCKS_GREETED_FREE, t0 + Duration::from_secs(4)));
        assert_eq!(
            bodies(&out),
            vec!["gtunnel: conn 1 open", "gtunnel: conn 1 closed after 4.0s"]
        );
    }

    /// No byte slice reads a log line today, so these guard a future
    /// `&line[..n]` that lands inside a multi-byte character and would panic
    /// the supervisor's log reader. They assert only that the call returns.
    mod props {
        use super::*;
        use proptest::prelude::*;

        /// The prefixes the module's own tests feed it, so the third arm gets
        /// past the first `strip_prefix` of each branch, which random text
        /// almost never does.
        const PREFIXES: &[&str] = &[
            "debug1: ",
            "debug1: channel 2: new direct-tcpip ",
            "debug1: channel 2: free: direct-tcpip: listening port 8443 for ",
            "debug1: channel 1: free: dynamic-tcpip",
            "debug1: Local forwarding listening on ",
            "Listening on port [",
            "INFO: [7] Connecting with URL [",
            "INFO: [7] Client closed connection from [('",
            "INFO: [3] Received WebSocket Close message [4",
            "ERROR: [3] Error during local connection to ",
            "WARNING: [3] Error while connecting [4077: '",
        ];

        fn line() -> impl Strategy<Value = String> {
            prop_oneof![
                any::<String>(),
                "[\\PC\r\x1b]{0,200}",
                (proptest::sample::select(PREFIXES), any::<String>())
                    .prop_map(|(prefix, rest)| format!("{prefix}{rest}")),
            ]
        }

        proptest! {
            #[test]
            fn classify_keep_and_format_line_take_any_line(l in line()) {
                let _ = classify(&l);
                let _ = keep(&l);
                let _ = format_line(&l);
            }

            #[test]
            fn a_correlator_fed_any_lines_never_panics(
                ls in proptest::collection::vec(line(), 0..20)
            ) {
                for level in [LogLevel::Quiet, LogLevel::Info, LogLevel::Debug] {
                    let mut c = Correlator::new(level);
                    let mut now = Instant::now();
                    for l in &ls {
                        let _ = c.feed(l, now);
                        now += Duration::from_secs(1);
                    }
                    let _ = c.finish();
                }
            }
        }
    }
}
