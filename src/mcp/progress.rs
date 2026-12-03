//! Progress for the two tools that take seconds.
//!
//! A client opts in by putting a `progressToken` on the call, so a call without
//! one costs nothing and writes exactly the one response line it always did.
//! Every step is sent before the tool returns and the handler writes the
//! response after, into the same channel, so no notification can follow the
//! response it belongs to (the spec forbids that).

use std::sync::atomic::{AtomicU32, Ordering};

use serde_json::{json, Value};

use super::protocol::modern_version;
use super::session::Session;

/// First revision whose `ProgressNotification` has `message`. 2025-03-26 is
/// not negotiated here, but a date compares correctly against it anyway.
const MESSAGE_SINCE: &str = "2025-03-26";

pub struct Progress {
    session: Session,
    token: Option<Value>,
    sent: AtomicU32,
    total: u32,
    with_message: bool,
}

/// `ProgressToken` is `string | number`, and only a whole number is a number
/// a client can match back: a float, `null` or an object is ignored rather
/// than echoed into a notification the client cannot correlate.
fn usable(token: &Value) -> bool {
    match token {
        Value::String(_) => true,
        Value::Number(n) => n.is_i64() || n.is_u64(),
        _ => false,
    }
}

impl Progress {
    /// `call` is the whole `tools/call` params. `message` is left out unless
    /// the version is known to define it: a 2024-11-05 client may reject an
    /// unknown field, and a session that never initialised has told us nothing,
    /// so doubt costs one string and not a protocol error.
    pub fn from_request(session: &Session, call: Option<&Value>, total: u32) -> Progress {
        let token = call
            .and_then(|c| c.pointer("/_meta/progressToken"))
            .filter(|t| usable(t))
            .cloned();
        let with_message = match modern_version(call) {
            Ok(Some(_)) => true,
            _ => session
                .negotiated()
                .is_some_and(|n| n.version.as_str() >= MESSAGE_SINCE),
        };
        Progress {
            session: session.clone(),
            token,
            sent: AtomicU32::new(0),
            total,
            with_message,
        }
    }

    /// One more step done. Past `total` it is silent: a client sizing a bar
    /// from `total` must never see it overrun.
    pub fn step(&self, message: &str) {
        let Some(token) = &self.token else {
            return;
        };
        let total = self.total;
        // A claim, not a load then a store: two steps racing must not both
        // take the last slot. `fetch_update` is deprecated for `try_update`,
        // which is newer than this crate's MSRV
        let mut before = self.sent.load(Ordering::SeqCst);
        loop {
            if before >= total {
                return;
            }
            match self
                .sent
                .compare_exchange(before, before + 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => break,
                Err(now) => before = now,
            }
        }
        let mut params = json!({"progressToken": token, "progress": before + 1, "total": total});
        if self.with_message {
            params["message"] = json!(message);
        }
        self.session.notify("notifications/progress", params);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::session::{Negotiated, Session};
    use serde_json::{json, Value};
    use tokio::sync::mpsc;

    fn session(version: Option<&str>) -> (Session, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let s = Session::new(tx);
        if let Some(version) = version {
            s.set_negotiated(Negotiated {
                version: version.to_string(),
                modern: false,
                client: json!({}),
            });
        }
        (s, rx)
    }

    fn call(token: Value) -> Value {
        json!({"name": "gtunnel_run_tunnel", "_meta": {"progressToken": token}})
    }

    fn drain(rx: &mut mpsc::UnboundedReceiver<String>) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(line) = rx.try_recv() {
            out.push(serde_json::from_str(&line).expect("a JSON line"));
        }
        out
    }

    #[test]
    fn only_string_and_integer_tokens_are_used() {
        for token in [json!("a"), json!(7)] {
            let (s, mut rx) = session(Some("2025-11-25"));
            let p = Progress::from_request(&s, Some(&call(token.clone())), 2);
            p.step("one");
            let sent = drain(&mut rx);
            assert_eq!(sent.len(), 1, "{token}");
            assert_eq!(sent[0]["params"]["progressToken"], token);
        }
        for token in [json!(null), json!({}), json!(1.5), json!(true), json!([1])] {
            let (s, mut rx) = session(Some("2025-11-25"));
            let p = Progress::from_request(&s, Some(&call(token.clone())), 2);
            p.step("one");
            assert!(drain(&mut rx).is_empty(), "{token} must not be echoed");
        }
        let (s, mut rx) = session(Some("2025-11-25"));
        Progress::from_request(&s, None, 2).step("one");
        Progress::from_request(&s, Some(&json!({"name": "x"})), 2).step("one");
        assert!(drain(&mut rx).is_empty());
    }

    #[test]
    fn a_negative_or_very_large_whole_number_is_a_token_too() {
        // Whole numbers outside the range both integer types share
        for token in [json!(-5), json!(u64::MAX)] {
            let (s, mut rx) = session(Some("2025-11-25"));
            Progress::from_request(&s, Some(&call(token.clone())), 2).step("one");
            let sent = drain(&mut rx);
            assert_eq!(sent.len(), 1, "{token}");
            assert_eq!(sent[0]["params"]["progressToken"], token);
        }
    }

    #[test]
    fn progress_climbs_and_stops_at_total() {
        let (s, mut rx) = session(Some("2025-11-25"));
        let p = Progress::from_request(&s, Some(&call(json!("p"))), 2);
        for m in ["a", "b", "c"] {
            p.step(m);
        }
        let sent = drain(&mut rx);
        let climb: Vec<_> = sent
            .iter()
            .map(|f| f["params"]["progress"].clone())
            .collect();
        assert_eq!(climb, vec![json!(1), json!(2)]);
        assert!(sent.iter().all(|f| f["params"]["total"] == 2));
        assert_eq!(sent[0]["method"], "notifications/progress");
        assert!(sent[0].get("id").is_none());
    }

    #[test]
    fn a_2024_session_gets_no_message_field() {
        let (s, mut rx) = session(Some("2024-11-05"));
        Progress::from_request(&s, Some(&call(json!("p"))), 2).step("one");
        let sent = drain(&mut rx);
        assert!(sent[0]["params"].get("message").is_none(), "{}", sent[0]);
    }

    #[test]
    fn a_session_that_never_initialised_gets_no_message_field() {
        let (s, mut rx) = session(None);
        Progress::from_request(&s, Some(&call(json!("p"))), 2).step("one");
        let sent = drain(&mut rx);
        assert_eq!(sent.len(), 1);
        assert!(sent[0]["params"].get("message").is_none());
    }

    #[test]
    fn a_newer_session_carries_the_message() {
        let (s, mut rx) = session(Some("2025-06-18"));
        Progress::from_request(&s, Some(&call(json!("p"))), 2).step("one");
        assert_eq!(drain(&mut rx)[0]["params"]["message"], "one");
    }

    #[test]
    fn a_stateless_request_carries_the_message_whatever_the_handshake_said() {
        let (s, mut rx) = session(Some("2024-11-05"));
        let params = json!({"_meta": {
            "progressToken": "p",
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
        }});
        Progress::from_request(&s, Some(&params), 2).step("one");
        assert_eq!(drain(&mut rx)[0]["params"]["message"], "one");
    }
}
