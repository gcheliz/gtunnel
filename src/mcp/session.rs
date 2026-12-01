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

use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use super::protocol::{modern_version, META_CLIENT_CAPABILITIES};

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

/// No answer will come: the client went away, or answered with an error. A
/// caller treats both the same, since neither is a yes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Closed;

type Outcome = Result<Value, Value>;

#[derive(Default)]
struct Pending {
    waiting: HashMap<String, oneshot::Sender<Outcome>>,
    // Kept under the same lock as `waiting`, so a request cannot register
    // between `close` draining the map and the flag being set, and wait forever
    closed: bool,
}

struct Inner {
    out: mpsc::UnboundedSender<String>,
    next_id: AtomicU64,
    pending: Mutex<Pending>,
    negotiated: Mutex<Option<Negotiated>>,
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
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, Closed> {
        let id = format!("s-{}", self.inner.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = locked(&self.inner.pending);
            if pending.closed {
                return Err(Closed);
            }
            pending.waiting.insert(id.clone(), tx);
        }
        self.send_line(
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string(),
        );
        match rx.await {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(_)) | Err(_) => Err(Closed),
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
        assert_eq!(asker.await.unwrap(), Err(Closed));
        // A request made after the close must not wait for an answer either
        assert_eq!(s.request("y", json!({})).await, Err(Closed));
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
        assert_eq!(asker.await.unwrap(), Err(Closed));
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
