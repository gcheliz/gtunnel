//! The server's line to its client.
//!
//! The server used to be strictly request then response, so one loop could own
//! stdout. Pushing (a progress notification, a confirmation the client must
//! answer) needs a second writer, and two writers on one pipe interleave bytes
//! mid-line. So the session is the only door to stdout: everything is a whole
//! line sent into one channel, and one task drains it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, watch};

use super::protocol::{modern_version, INVALID_PARAMS, META_CLIENT_CAPABILITIES};
use super::tools::read_resource;

/// What `initialize` settled. Legacy only: a stateless request carries its own
/// version and capabilities, read per request by [`Session::supports_for`].
#[derive(Debug, Clone, PartialEq)]
pub struct Negotiated {
    pub version: String,
    pub modern: bool,
    pub client: Value,
}

/// A client feature the server may only use once the client has declared it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    ElicitationForm,
    /// Progress needs no client capability: the opt-in is a `progressToken` on
    /// the request, so this holds whenever the version is known.
    Progress,
}

/// No answer will come. The two causes stay apart because a person reading
/// "the client went away" and "the client answered with an error" fix
/// different things, even though neither is a yes.
#[derive(Debug, Clone, PartialEq)]
pub enum Unanswered {
    /// End of input: nobody is left to answer.
    Closed,
    /// The client replied with a JSON-RPC error object.
    Error(Value),
}

type Outcome = Result<Value, Value>;

#[derive(Default)]
struct Pending {
    waiting: HashMap<String, oneshot::Sender<Outcome>>,
    // Kept under the same lock as `waiting`, so a request cannot register
    // between `close` draining the map and the flag being set, and wait forever
    closed: bool,
}

#[derive(Default)]
struct Subscriptions {
    /// Each subscribed URI with what it last read as, so a change is a
    /// difference and the first read is never one.
    watching: HashMap<String, String>,
    // Under the same lock as `watching`, so a subscribe cannot slip in after
    // the watcher decided to stop and be left with nobody reading
    running: bool,
}

struct Inner {
    out: mpsc::UnboundedSender<String>,
    next_id: AtomicU64,
    pending: Mutex<Pending>,
    negotiated: Mutex<Option<Negotiated>>,
    subs: Mutex<Subscriptions>,
    // The watcher holds a clone of the session, and so a sender into the
    // writer: unless it stops on this, a subscription keeps the process alive
    // after the client has gone
    closed: watch::Sender<bool>,
}

const DEFAULT_POLL: Duration = Duration::from_secs(5);

/// How often subscribed resources are re-read. Each read of a running
/// tunnel's health opens one probe connection to its local port, so this is a
/// floor on how often that happens, not a hint.
///
/// A debug build lets `GTUNNEL_TEST_MCP_POLL_MS` shorten it, because a test of
/// the real binary cannot wait five seconds per assertion. A release build has
/// no such name in it, for the reason `backoff::draw` gives.
fn poll_interval(env: &dyn Fn(&str) -> Option<String>) -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = env("GTUNNEL_TEST_MCP_POLL_MS")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
    {
        return Duration::from_millis(ms);
    }
    #[cfg(not(debug_assertions))]
    let _ = env;
    DEFAULT_POLL
}

/// What a change is measured on. The probe latency is a measurement that moves
/// on every read of a running tunnel, so keeping it in would push a
/// notification per interval for a tunnel whose state never changed.
fn fingerprint(text: &str) -> String {
    match serde_json::from_str::<Value>(text) {
        Ok(mut v) => {
            if let Some(o) = v.as_object_mut() {
                o.remove("probe_latency_ms");
            }
            v.to_string()
        }
        Err(_) => text.to_string(),
    }
}

async fn closed(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|c| *c).await;
}

#[derive(Clone)]
pub struct Session {
    inner: Arc<Inner>,
}

/// A poisoned lock still holds consistent data here (every critical section is
/// one map or option operation), so a panic elsewhere must not take the
/// protocol down with it.
fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Session {
    pub fn new(out: mpsc::UnboundedSender<String>) -> Session {
        Session {
            inner: Arc::new(Inner {
                out,
                next_id: AtomicU64::new(1),
                pending: Mutex::new(Pending::default()),
                negotiated: Mutex::new(None),
                subs: Mutex::new(Subscriptions::default()),
                closed: watch::channel(false).0,
            }),
        }
    }

    pub fn negotiated(&self) -> Option<Negotiated> {
        locked(&self.inner.negotiated).clone()
    }

    pub fn set_negotiated(&self, n: Negotiated) {
        *locked(&self.inner.negotiated) = Some(n);
    }

    /// Queue one line for stdout. A send fails only when the writer has ended,
    /// which means the client is gone and there is nobody to tell.
    pub fn send_line(&self, line: String) {
        let _ = self.inner.out.send(line);
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.send_line(json!({"jsonrpc": "2.0", "method": method, "params": params}).to_string());
    }

    /// Ask the client something and wait. The id is a string so it can never
    /// collide with the integer ids clients usually pick for their own requests.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, Unanswered> {
        let id = format!("s-{}", self.inner.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = locked(&self.inner.pending);
            if pending.closed {
                return Err(Unanswered::Closed);
            }
            pending.waiting.insert(id.clone(), tx);
        }
        self.send_line(
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string(),
        );
        match rx.await {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(error)) => Err(Unanswered::Error(error)),
            Err(_) => Err(Unanswered::Closed),
        }
    }

    /// Hand a client's response to the request that asked. False for an id
    /// nobody is waiting on (late, forged, or already answered): the caller
    /// drops it without a reply, since a response is never answered.
    pub fn resolve(&self, id: &Value, outcome: Outcome) -> bool {
        let Some(id) = id.as_str() else {
            return false;
        };
        let sender = locked(&self.inner.pending).waiting.remove(id);
        match sender {
            Some(tx) => {
                let _ = tx.send(outcome);
                true
            }
            None => false,
        }
    }

    /// End of input: every waiting request gives up, so a tool call blocked on
    /// a confirmation resolves instead of holding the process open.
    pub fn close(&self) {
        let mut pending = locked(&self.inner.pending);
        pending.closed = true;
        pending.waiting.clear();
        drop(pending);
        self.inner.closed.send_replace(true);
    }

    /// Start telling the client when `uri` reads differently. `snapshot` is its
    /// content now, taken by the caller when it validated the URI, so a change
    /// after the call is detected and nothing is sent for the first read.
    pub fn subscribe(&self, uri: String, snapshot: &str) {
        let spawn = {
            let mut subs = locked(&self.inner.subs);
            subs.watching
                .entry(uri)
                .or_insert_with(|| fingerprint(snapshot));
            let spawn = !subs.running && !*self.inner.closed.borrow();
            subs.running |= spawn;
            spawn
        };
        if spawn {
            let session = self.clone();
            let every = poll_interval(&|name| std::env::var(name).ok());
            tokio::spawn(session.watch(every));
        }
    }

    pub fn unsubscribe(&self, uri: &str) {
        locked(&self.inner.subs).watching.remove(uri);
    }

    /// One task reads every subscribed URI once per interval. It ends when the
    /// session closes or the last subscription goes, and either way drops its
    /// clone, which is what lets `run` finish.
    async fn watch(self, every: Duration) {
        let mut gone = self.inner.closed.subscribe();
        loop {
            tokio::select! {
                () = tokio::time::sleep(every) => {}
                () = closed(&mut gone) => return,
            }
            let uris: Vec<String> = {
                let mut subs = locked(&self.inner.subs);
                if subs.watching.is_empty() {
                    subs.running = false;
                    return;
                }
                subs.watching.keys().cloned().collect()
            };
            for uri in uris {
                let read = tokio::select! {
                    r = read_resource(&uri) => r,
                    () = closed(&mut gone) => return,
                };
                self.observe(&uri, read);
            }
        }
    }

    fn observe(
        &self,
        uri: &str,
        read: Result<super::protocol::ResourceReadResult, super::protocol::JsonRpcError>,
    ) {
        let mut subs = locked(&self.inner.subs);
        // Unsubscribed while the read was in flight: say nothing
        let Some(last) = subs.watching.get_mut(uri) else {
            return;
        };
        let changed = match read {
            Ok(res) => {
                let now = fingerprint(res.contents.first().map_or("", |c| c.text.as_str()));
                (now != *last).then(|| *last = now).is_some()
            }
            // The resource is gone: the client hears it once and stops
            // watching. Any other failure (a tunnels file mid-write) is not
            // news about the resource, so the last read stands
            Err(e) if e.code == INVALID_PARAMS => {
                subs.watching.remove(uri);
                true
            }
            Err(_) => false,
        };
        drop(subs);
        if changed {
            self.notify("notifications/resources/updated", json!({"uri": uri}));
        }
    }

    pub fn supports(&self, cap: Capability) -> bool {
        self.negotiated()
            .is_some_and(|n| holds(cap, &n.version, &n.client))
    }

    /// The same question for a request that may be stateless. Such a request
    /// declares its version and capabilities in `_meta` and there was no
    /// handshake, so `params` decides; without that `_meta` the handshake does.
    pub fn supports_for(&self, cap: Capability, params: Option<&Value>) -> bool {
        match modern_version(params) {
            Ok(Some(version)) => {
                let caps = params
                    .and_then(|p| p.get("_meta"))
                    .and_then(|m| m.get(META_CLIENT_CAPABILITIES))
                    .unwrap_or(&Value::Null);
                holds(cap, version, caps)
            }
            _ => self.supports(cap),
        }
    }
}

/// Versions are ISO dates, so string order is date order. 2026-07-28 therefore
/// counts as newer than 2025-06-18 without a table.
fn holds(cap: Capability, version: &str, client: &Value) -> bool {
    match cap {
        Capability::Progress => true,
        Capability::ElicitationForm => {
            version >= "2025-06-18"
                && client.get("elicitation").is_some_and(|e| {
                    // `{}` is the 2025-06-18 spelling of form support; from
                    // 2025-11-25 a client names the modes it takes
                    e.as_object()
                        .is_some_and(|o| o.is_empty() || o.contains_key("form"))
                })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::protocol::{JsonRpcError, INTERNAL_ERROR};
    use serde_json::json;

    fn session() -> (Session, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Session::new(tx), rx)
    }

    #[tokio::test]
    async fn a_response_reaches_the_request_that_asked() {
        let (s, mut out) = session();
        let asker = {
            let s = s.clone();
            tokio::spawn(async move { s.request("x", json!({"k": 1})).await })
        };
        let line = out.recv().await.expect("the request line");
        let sent: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(sent["id"], "s-1");
        assert_eq!(sent["method"], "x");
        assert_eq!(sent["params"], json!({"k": 1}));
        assert_eq!(sent["jsonrpc"], "2.0");

        assert!(s.resolve(&json!("s-1"), Ok(json!({"a": 1}))));
        assert_eq!(asker.await.unwrap().unwrap(), json!({"a": 1}));
    }

    #[tokio::test]
    async fn an_unknown_response_id_is_dropped() {
        let (s, mut out) = session();
        assert!(!s.resolve(&json!(99), Ok(json!({}))));
        assert!(!s.resolve(&json!("s-99"), Ok(json!({}))));
        assert!(out.try_recv().is_err(), "nothing may be written");
    }

    #[tokio::test]
    async fn closing_cancels_every_waiting_request() {
        let (s, mut out) = session();
        let asker = {
            let s = s.clone();
            tokio::spawn(async move { s.request("x", json!({})).await })
        };
        out.recv().await.expect("the request line");
        s.close();
        assert_eq!(asker.await.unwrap(), Err(Unanswered::Closed));
        // A request made after the close must not wait for an answer either
        assert_eq!(s.request("y", json!({})).await, Err(Unanswered::Closed));
    }

    #[tokio::test]
    async fn an_error_response_is_no_answer() {
        let (s, mut out) = session();
        let asker = {
            let s = s.clone();
            tokio::spawn(async move { s.request("x", json!({})).await })
        };
        out.recv().await.expect("the request line");
        assert!(s.resolve(&json!("s-1"), Err(json!({"code": -32601}))));
        assert_eq!(
            asker.await.unwrap(),
            Err(Unanswered::Error(json!({"code": -32601})))
        );
    }

    #[cfg(debug_assertions)]
    #[test]
    fn a_debug_build_takes_the_poll_interval_from_the_environment_and_ignores_junk() {
        let with = |v: &'static str| move |_: &str| Some(v.to_string());
        assert_eq!(poll_interval(&with("50")), Duration::from_millis(50));
        assert_eq!(poll_interval(&with(" 50 ")), Duration::from_millis(50));
        for junk in ["soon", "0", "-5", ""] {
            assert_eq!(poll_interval(&with(junk)), DEFAULT_POLL, "{junk:?}");
        }
        assert_eq!(poll_interval(&|_| None), DEFAULT_POLL);
    }

    #[test]
    fn a_probe_latency_that_moves_is_not_a_change() {
        let a = r#"{"status":"running","health":"healthy","probe_latency_ms":3}"#;
        let b = r#"{"probe_latency_ms":9,"health":"healthy","status":"running"}"#;
        let c = r#"{"status":"running","health":"degraded","probe_latency_ms":3}"#;
        assert_eq!(fingerprint(a), fingerprint(b));
        assert_ne!(fingerprint(a), fingerprint(c));
        assert_eq!(fingerprint("[1, 2]"), fingerprint("[1,2]"));
        assert_eq!(fingerprint("not json"), "not json");
    }

    #[tokio::test]
    async fn closing_stops_the_watcher_and_releases_its_session() {
        let (s, mut out) = session();
        s.subscribe("gtunnel://tunnels/demo/db/health".into(), "{}");
        s.close();
        s.unsubscribe("gtunnel://tunnels/demo/db/health");
        drop(s);
        // Every sender gone means `recv` ends instead of waiting: the watcher
        // let go of its clone, which is what lets `run` finish
        let ended = tokio::time::timeout(Duration::from_secs(2), out.recv()).await;
        assert_eq!(ended, Ok(None));
    }

    #[tokio::test]
    async fn one_watcher_serves_every_subscription_and_none_starts_after_the_close() {
        let (s, _out) = session();
        assert_eq!(Arc::strong_count(&s.inner), 1);
        s.subscribe("gtunnel://tunnels/a/db/health".into(), "{}");
        // The watcher holds a clone of the session, so it is counted
        assert_eq!(Arc::strong_count(&s.inner), 2, "the first subscription");
        s.subscribe("gtunnel://tunnels/b/db/health".into(), "{}");
        assert_eq!(Arc::strong_count(&s.inner), 2, "a second watcher started");

        let (closed, _out) = session();
        closed.close();
        closed.subscribe("gtunnel://tunnels/a/db/health".into(), "{}");
        assert_eq!(
            Arc::strong_count(&closed.inner),
            1,
            "watching a closed session"
        );
    }

    fn watching(uri: &str) -> (Session, mpsc::UnboundedReceiver<String>) {
        let (s, out) = session();
        locked(&s.inner.subs)
            .watching
            .insert(uri.to_string(), fingerprint("{}"));
        (s, out)
    }

    #[test]
    fn a_resource_that_is_gone_is_told_once_and_a_failed_read_is_not_news() {
        let uri = "gtunnel://tunnels/demo/db/health";
        let (s, mut out) = watching(uri);
        s.observe(uri, Err(JsonRpcError::new(INTERNAL_ERROR, "mid-write")));
        assert!(out.try_recv().is_err(), "a failed read says nothing");
        assert!(locked(&s.inner.subs).watching.contains_key(uri));

        s.observe(
            uri,
            Err(JsonRpcError::new(INVALID_PARAMS, "no such tunnel")),
        );
        let sent: serde_json::Value = serde_json::from_str(&out.try_recv().unwrap()).unwrap();
        assert_eq!(sent["method"], "notifications/resources/updated");
        assert_eq!(sent["params"]["uri"], uri);
        assert!(
            !locked(&s.inner.subs).watching.contains_key(uri),
            "still watching"
        );
    }

    #[test]
    fn a_notification_carries_no_id() {
        let (s, mut out) = session();
        s.notify("notifications/progress", json!({"progress": 1}));
        let sent: serde_json::Value = serde_json::from_str(&out.try_recv().unwrap()).unwrap();
        assert_eq!(sent["method"], "notifications/progress");
        assert!(sent.get("id").is_none(), "{sent}");
    }

    #[test]
    fn form_elicitation_needs_the_version_and_the_capability() {
        let cases = [
            ("2025-06-18", json!({"elicitation": {}}), true),
            ("2025-11-25", json!({"elicitation": {"form": {}}}), true),
            ("2025-11-25", json!({"elicitation": {"url": {}}}), false),
            (
                "2025-11-25",
                json!({"elicitation": {"form": {}, "url": {}}}),
                true,
            ),
            ("2024-11-05", json!({"elicitation": {}}), false),
            ("2025-11-25", json!({}), false),
            ("2026-07-28", json!({"elicitation": {"form": {}}}), true),
        ];
        for (version, caps, want) in cases {
            let (s, _out) = session();
            s.set_negotiated(Negotiated {
                version: version.into(),
                modern: false,
                client: caps.clone(),
            });
            assert_eq!(
                s.supports(Capability::ElicitationForm),
                want,
                "{version} {caps}"
            );
        }
    }

    #[test]
    fn nothing_is_supported_before_initialize() {
        let (s, _out) = session();
        assert!(!s.supports(Capability::ElicitationForm));
        assert!(!s.supports(Capability::Progress));
    }

    #[test]
    fn a_modern_request_declares_its_capabilities_per_request() {
        let (s, _out) = session();
        let params = |caps: serde_json::Value| {
            json!({"_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": caps,
            }})
        };
        let form = params(json!({"elicitation": {"form": {}}}));
        let url_only = params(json!({"elicitation": {"url": {}}}));
        assert!(s.supports_for(Capability::ElicitationForm, Some(&form)));
        assert!(!s.supports_for(Capability::ElicitationForm, Some(&url_only)));
        assert!(s.supports_for(Capability::Progress, Some(&form)));
        // No `_meta` falls back to the handshake, which never happened here
        assert!(!s.supports_for(Capability::ElicitationForm, None));
    }
}
