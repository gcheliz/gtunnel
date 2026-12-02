use anyhow::{Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use super::protocol::{
    modern_version, stamp_cacheable, stamp_modern, InitializeResult, JsonRpcError, JsonRpcRequest,
    JsonRpcResponse, ResourcesCapability, ServerCapabilities, ServerInfo, ToolsCapability,
    INSTRUCTIONS, INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, MODERN_PROTOCOL_VERSIONS,
    PARSE_ERROR,
};
use super::session::{Negotiated, Session};
use super::tools::{
    all_resource_templates, all_resources, all_tools, execute_tool, read_resource, CallOutcome,
};
use super::validator::ToolValidator;

/// The line-to-request step on its own, so a property can drive it without
/// dispatching a tool. The error carries the id and the error apart, not a
/// whole `JsonRpcResponse`, which is large enough to trip `result_large_err`.
fn decode(trimmed: &str) -> Result<JsonRpcRequest, (Option<serde_json::Value>, JsonRpcError)> {
    // Two steps, because JSON-RPC gives them two codes: text that is not JSON
    // is a parse error, and JSON that is not a request is an invalid one
    let value: serde_json::Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(e) => {
            return Err((
                None,
                JsonRpcError::new(PARSE_ERROR, format!("Parse error: {e}")),
            ));
        }
    };
    let id = value.get("id").cloned();
    match serde_json::from_value(value) {
        Ok(r) => Ok(r),
        Err(e) => Err((
            id,
            JsonRpcError::new(INVALID_REQUEST, format!("Invalid Request: {e}")),
        )),
    }
}

/// Handles a single incoming JSON-RPC 2.0 message line.
/// Returns Some(response) if a response is expected, or None for notifications.
pub async fn handle_message(session: &Session, line: &str) -> Option<JsonRpcResponse> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    let req = match decode(trimmed) {
        Ok(r) => r,
        Err((id, e)) => return Some(JsonRpcResponse::error(id, e)),
    };

    // Notifications get no reply in either era, so they skip the era check
    if req.method.starts_with("notifications/") {
        return None;
    }

    let id = req.id.clone();
    let modern = match modern_version(req.params.as_ref()) {
        Ok(m) => m.is_some(),
        Err(e) => return Some(JsonRpcResponse::error(id, e)),
    };

    if req.method == "server/discover" {
        if !modern {
            return Some(JsonRpcResponse::error(
                id,
                JsonRpcError::new(
                    INVALID_PARAMS,
                    "server/discover needs the protocol version and client capabilities in _meta",
                ),
            ));
        }
        return Some(JsonRpcResponse::success(
            id,
            stamp_modern(stamp_cacheable(
                "server/discover",
                json!({
                    "supportedVersions": MODERN_PROTOCOL_VERSIONS,
                    "capabilities": capabilities(true),
                    "instructions": INSTRUCTIONS,
                }),
            )),
        ));
    }

    // `resources/subscribe` left the protocol in 2026-07-28: its place is
    // `subscriptions/listen`, which this server does not serve yet
    if modern
        && matches!(
            req.method.as_str(),
            "resources/subscribe" | "resources/unsubscribe"
        )
    {
        return Some(JsonRpcResponse::error(
            id,
            JsonRpcError::new(
                METHOD_NOT_FOUND,
                format!("Method '{}' not found", req.method),
            ),
        ));
    }

    let method = req.method.clone();
    let mut resp = dispatch(session, req, id).await?;
    if modern {
        resp.result = resp
            .result
            .map(|r| stamp_modern(stamp_cacheable(&method, r)));
    }
    Some(resp)
}

/// The two eras differ on one thing: `resources/subscribe` exists only before
/// 2026-07-28, so only `initialize` may promise it, and `server/discover` must
/// not advertise a method it would answer with METHOD_NOT_FOUND.
fn capabilities(modern: bool) -> ServerCapabilities {
    ServerCapabilities {
        tools: Some(ToolsCapability {
            list_changed: Some(false),
        }),
        resources: Some(ResourcesCapability {
            subscribe: Some(!modern),
            list_changed: Some(false),
        }),
    }
}

async fn dispatch(
    session: &Session,
    req: JsonRpcRequest,
    id: Option<serde_json::Value>,
) -> Option<JsonRpcResponse> {
    match req.method.as_str() {
        "initialize" => {
            let requested = req
                .params
                .as_ref()
                .and_then(|p| p.get("protocolVersion"))
                .and_then(serde_json::Value::as_str);
            let version = super::protocol::negotiate_version(requested);
            session.set_negotiated(Negotiated {
                version: version.to_string(),
                modern: false,
                client: req
                    .params
                    .as_ref()
                    .and_then(|p| p.get("capabilities"))
                    .filter(|c| c.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({})),
            });
            let result = InitializeResult {
                protocol_version: version.to_string(),
                capabilities: capabilities(false),
                server_info: ServerInfo::for_version(version),
                instructions: INSTRUCTIONS.to_string(),
            };
            Some(JsonRpcResponse::success(id, json!(result)))
        }
        // JSON-RPC forbids a reply to a notification, and clients send
        // cancelled and progress ones the server has no use for
        m if m.starts_with("notifications/") => None,
        "ping" => Some(JsonRpcResponse::success(id, json!({}))),
        "tools/list" => {
            let tools = all_tools();
            Some(JsonRpcResponse::success(id, json!({ "tools": tools })))
        }
        "tools/call" => {
            let params = match req.params.as_ref() {
                Some(p) if p.is_object() => p,
                _ => {
                    return Some(JsonRpcResponse::error(
                        id,
                        JsonRpcError::new(INVALID_PARAMS, "Missing or invalid 'params' object"),
                    ));
                }
            };

            let tool_name = match params.get("name").and_then(serde_json::Value::as_str) {
                Some(n) => n,
                None => {
                    return Some(JsonRpcResponse::error(
                        id,
                        JsonRpcError::new(INVALID_PARAMS, "Missing 'name' in tool call parameters"),
                    ));
                }
            };

            let tools = all_tools();
            let tool_def = match tools.iter().find(|t| t.name == tool_name) {
                Some(t) => t,
                None => {
                    return Some(JsonRpcResponse::error(
                        id,
                        JsonRpcError::new(
                            METHOD_NOT_FOUND,
                            format!("Tool '{tool_name}' not found"),
                        ),
                    ));
                }
            };

            let arguments = params.get("arguments");
            if let Err(val_err) = ToolValidator::validate_call_params(tool_def, arguments) {
                return Some(JsonRpcResponse::error(id, val_err));
            }

            match execute_tool(tool_name, arguments, session, Some(params)).await {
                Ok(CallOutcome::Done(res)) => Some(JsonRpcResponse::success(id, json!(res))),
                Ok(CallOutcome::InputRequired(ask)) => Some(JsonRpcResponse::success(id, ask)),
                Err(err) => Some(JsonRpcResponse::error(id, err)),
            }
        }
        "resources/list" => {
            let resources = all_resources();
            Some(JsonRpcResponse::success(
                id,
                json!({ "resources": resources }),
            ))
        }
        "resources/templates/list" => Some(JsonRpcResponse::success(
            id,
            json!({ "resourceTemplates": all_resource_templates() }),
        )),
        "resources/subscribe" | "resources/unsubscribe" => {
            let uri = match req
                .params
                .as_ref()
                .and_then(|p| p.get("uri"))
                .and_then(Value::as_str)
            {
                Some(u) => u,
                None => {
                    return Some(JsonRpcResponse::error(
                        id,
                        JsonRpcError::new(
                            INVALID_PARAMS,
                            "Missing 'uri' in subscription parameters",
                        ),
                    ));
                }
            };
            if req.method == "resources/unsubscribe" {
                session.unsubscribe(uri);
                return Some(JsonRpcResponse::success(id, json!({})));
            }
            // Reading is the validation: whatever `resources/read` serves can
            // be watched, and the read is the baseline the watcher compares to
            match read_resource(uri).await {
                Ok(res) => {
                    session.subscribe(
                        uri.to_string(),
                        res.contents.first().map_or("", |c| c.text.as_str()),
                    );
                    Some(JsonRpcResponse::success(id, json!({})))
                }
                Err(err) => Some(JsonRpcResponse::error(id, err)),
            }
        }
        "resources/read" => {
            let params = match req.params.as_ref() {
                Some(p) if p.is_object() => p,
                _ => {
                    return Some(JsonRpcResponse::error(
                        id,
                        JsonRpcError::new(INVALID_PARAMS, "Missing or invalid 'params' object"),
                    ));
                }
            };

            let uri = match params.get("uri").and_then(serde_json::Value::as_str) {
                Some(u) => u,
                None => {
                    return Some(JsonRpcResponse::error(
                        id,
                        JsonRpcError::new(
                            INVALID_PARAMS,
                            "Missing 'uri' in resource read parameters",
                        ),
                    ));
                }
            };

            match read_resource(uri).await {
                Ok(res) => Some(JsonRpcResponse::success(id, json!(res))),
                Err(err) => Some(JsonRpcResponse::error(id, err)),
            }
        }
        other => Some(JsonRpcResponse::error(
            id,
            JsonRpcError::new(METHOD_NOT_FOUND, format!("Method '{other}' not found")),
        )),
    }
}

/// Whether this line is a call that will send `elicitation/create` and so must
/// leave the in-order queue to wait for the answer. It asks the same predicate
/// the expose tool does (`asks_first`), so the two cannot disagree: a call that
/// never asks stays inline and keeps today's strict response order, which
/// clients and the pipe tests rely on.
fn may_elicit(session: &Session, line: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
        return false;
    };
    v.get("method").and_then(Value::as_str) == Some("tools/call")
        && v.pointer("/params/name").and_then(Value::as_str) == Some("gtunnel_expose_tunnel")
        && v.pointer("/params/arguments/public") == Some(&Value::Bool(true))
        && super::tools::asks_first(session, v.get("params"))
}

/// A client's answer to a server request: an `id`, a `result` or `error`, and
/// no `method`. Anything else, malformed or not, is the handler's to judge.
fn as_client_response(line: &[u8]) -> Option<(Value, Result<Value, Value>)> {
    let v: Value = serde_json::from_slice(line).ok()?;
    let o = v.as_object()?;
    if o.contains_key("method") {
        return None;
    }
    let id = o.get("id")?.clone();
    if let Some(result) = o.get("result") {
        return Some((id, Ok(result.clone())));
    }
    o.get("error").map(|e| (id, Err(e.clone())))
}

fn reply(session: &Session, resp: Option<JsonRpcResponse>) -> Result<()> {
    if let Some(resp) = resp {
        session.send_line(serde_json::to_string(&resp)?);
    }
    Ok(())
}

/// Runs the Model Context Protocol stdio server.
///
/// Three tasks, because a tool call may now wait on the client: the writer is
/// the only thing that touches stdout, the reader routes the client's answers
/// to whoever asked and queues everything else, and the handler answers the
/// queue in order.
pub async fn run() -> Result<()> {
    let (out_tx, out_rx) = mpsc::unbounded_channel::<String>();
    let session = Session::new(out_tx);
    let writer = tokio::spawn(write_all(out_rx));

    let (queue_tx, queue_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let work = async {
        let reader = read_all(session.clone(), queue_tx);
        let handler = handle_all(session.clone(), queue_rx);
        tokio::try_join!(reader, handler)
    };

    // The writer outlives the work and never ends it: a client that stops
    // reading must not abort a call midway, since an expose cut between its
    // route and its commit leaves a half-built route behind
    work.await?;

    // Every sender is gone once the tasks end, so the writer drains what is
    // queued and finishes; waiting for it is what flushes the last responses
    drop(session);
    writer.await.context("The writer task failed")?
}

/// Bytes, not `lines()`: a line that is not UTF-8 is one client's mistake, and
/// `lines()` reports it as an error that a `while let Ok` took for the end of
/// input, so every request after it went unanswered with exit 0.
async fn read_all(session: Session, queue: mpsc::UnboundedSender<Vec<u8>>) -> Result<()> {
    let mut reader = BufReader::new(tokio::io::stdin());
    let mut raw = Vec::new();
    loop {
        raw.clear();
        let read = reader
            .read_until(b'\n', &mut raw)
            .await
            .context("Failed to read from stdin")?;
        if read == 0 {
            session.close();
            return Ok(());
        }
        match as_client_response(&raw) {
            Some((id, outcome)) => {
                // An answer nobody is waiting for is dropped: a response is
                // never itself answered
                session.resolve(&id, outcome);
            }
            None => {
                if queue.send(raw.clone()).is_err() {
                    return Ok(());
                }
            }
        }
    }
}

async fn handle_all(session: Session, mut queue: mpsc::UnboundedReceiver<Vec<u8>>) -> Result<()> {
    let mut spawned = JoinSet::new();
    while let Some(raw) = queue.recv().await {
        match std::str::from_utf8(&raw) {
            Ok(line) if may_elicit(&session, line) => {
                let session = session.clone();
                let line = line.to_string();
                spawned.spawn(async move {
                    let resp = handle_message(&session, &line).await;
                    reply(&session, resp)
                });
            }
            Ok(line) => reply(&session, handle_message(&session, line).await)?,
            Err(e) => reply(
                &session,
                Some(JsonRpcResponse::error(
                    None,
                    JsonRpcError::new(PARSE_ERROR, format!("Parse error: {e}")),
                )),
            )?,
        }
    }
    // End of input closed the session, so a call waiting on the client has
    // already resolved as unanswered; its response must still be queued
    while let Some(done) = spawned.join_next().await {
        done.context("A tool call task failed")??;
    }
    Ok(())
}

/// Once the client's end of stdout is gone the lines are discarded, not left
/// to fail: the loop must keep draining so the senders never block on a call
/// that is still running, and the call finishes whether or not anyone listens.
async fn write_all(mut lines: mpsc::UnboundedReceiver<String>) -> Result<()> {
    drain_to(&mut tokio::io::stdout(), &mut lines).await
}

async fn drain_to<W: tokio::io::AsyncWrite + Unpin>(
    out: &mut W,
    lines: &mut mpsc::UnboundedReceiver<String>,
) -> Result<()> {
    let mut open = true;
    while let Some(line) = lines.recv().await {
        if !open {
            continue;
        }
        match write_line(out, &line).await {
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => open = false,
            other => other?,
        }
    }
    Ok(())
}

async fn write_line<W: tokio::io::AsyncWrite + Unpin>(
    stdout: &mut W,
    line: &str,
) -> std::io::Result<()> {
    stdout.write_all(line.as_bytes()).await?;
    stdout.write_all(b"\n").await?;
    stdout.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A writer whose reader is gone: every write fails with a broken pipe.
    struct Gone;

    impl tokio::io::AsyncWrite for Gone {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn the_writer_keeps_draining_after_the_client_has_gone() {
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let drain = tokio::spawn(async move { drain_to(&mut Gone, &mut rx).await });
        tx.send("first".into()).unwrap();
        // Still taking lines after the first failed write, so a call that is
        // running never finds the channel closed under it
        tokio::task::yield_now().await;
        assert!(!drain.is_finished());
        tx.send("second".into()).unwrap();
        drop(tx);
        assert!(drain.await.unwrap().is_ok());
    }

    /// A writer that fails every write with `kind`.
    struct Failing(std::io::ErrorKind);

    impl tokio::io::AsyncWrite for Failing {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(self.0.into()))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn a_write_that_fails_for_any_other_reason_than_a_gone_client_is_an_error() {
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        tx.send("line".into()).unwrap();
        drop(tx);
        let mut denied = Failing(std::io::ErrorKind::PermissionDenied);
        let err = drain_to(&mut denied, &mut rx).await.unwrap_err();
        assert_eq!(
            err.downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::PermissionDenied)
        );
    }

    fn request(
        method: &str,
        id: Option<serde_json::Value>,
        params: Option<serde_json::Value>,
    ) -> JsonRpcRequest {
        JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id,
            method: method.to_string(),
            params,
        }
    }

    fn session() -> Session {
        Session::new(mpsc::unbounded_channel().0)
    }

    #[tokio::test]
    async fn a_notification_is_never_answered_even_when_it_carries_an_id() {
        for id in [None, Some(serde_json::json!(7))] {
            let req = request("notifications/cancelled", id.clone(), None);
            assert!(dispatch(&session(), req, id).await.is_none());
        }
        // Only a method under `notifications/` goes unanswered
        let req = request("nope", Some(serde_json::json!(1)), None);
        let reply = dispatch(&session(), req, Some(serde_json::json!(1))).await;
        assert_eq!(reply.unwrap().error.unwrap().code, METHOD_NOT_FOUND);
    }

    #[tokio::test]
    async fn a_call_or_a_read_with_params_that_are_not_an_object_is_refused_as_such() {
        for method in ["tools/call", "resources/read"] {
            for params in [
                serde_json::json!([]),
                serde_json::json!("x"),
                serde_json::json!(3),
            ] {
                let id = Some(serde_json::json!(1));
                let req = request(method, id.clone(), Some(params.clone()));
                let error = dispatch(&session(), req, id).await.unwrap().error.unwrap();
                assert_eq!(error.code, INVALID_PARAMS, "{method} {params}");
                assert_eq!(
                    error.message, "Missing or invalid 'params' object",
                    "{method} {params}"
                );
            }
        }
    }

    #[test]
    fn two_hundred_nested_arrays_are_a_parse_error_not_a_crash() {
        let line = "[".repeat(200) + &"]".repeat(200);
        let (id, e) = decode(&line).unwrap_err();
        assert_eq!(id, None);
        assert_eq!(e.code, PARSE_ERROR);
    }

    mod props {
        use super::*;
        use proptest::prelude::*;
        use serde_json::{json, Value};

        /// Leaves, then arrays, objects and request-shaped objects up to
        /// `depth` levels. The request-shaped arm is what reaches `Ok(_)` and
        /// an `id` of every JSON type, which a plain object arm rarely builds.
        fn json_value(depth: u32) -> impl Strategy<Value = Value> {
            let leaf = prop_oneof![
                Just(Value::Null),
                any::<bool>().prop_map(Value::Bool),
                any::<i64>().prop_map(|n| json!(n)),
                any::<String>().prop_map(Value::String),
            ];
            let key = prop_oneof![
                Just("id".to_string()),
                Just("method".to_string()),
                Just("params".to_string()),
                "[a-z]{0,6}",
            ];
            leaf.prop_recursive(depth, 32, 4, move |inner| {
                prop_oneof![
                    prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
                    prop::collection::btree_map(key.clone(), inner.clone(), 0..4)
                        .prop_map(|m| Value::Object(m.into_iter().collect())),
                    (inner.clone(), inner).prop_map(
                        |(id, params)| json!({"method": "m", "id": id, "params": params})
                    ),
                ]
            })
        }

        proptest! {
            #[test]
            fn any_text_that_is_not_json_is_a_parse_error_with_no_id(s in any::<String>()) {
                prop_assume!(serde_json::from_str::<Value>(s.trim()).is_err());
                match decode(s.trim()) {
                    Err((None, e)) => prop_assert_eq!(e.code, PARSE_ERROR),
                    Err((id, _)) => prop_assert!(false, "a parse error carried id {id:?}"),
                    Ok(_) => prop_assert!(false, "text that is not JSON decoded"),
                }
            }

            // The id is echoed as sent, whatever its type: JSON-RPC limits it
            // to a string, a number or null, and the decoder does not police that
            #[test]
            fn any_json_is_a_request_or_an_invalid_request_echoing_its_id(v in json_value(4)) {
                if let Err((id, e)) = decode(&v.to_string()) {
                    prop_assert_eq!(e.code, INVALID_REQUEST);
                    prop_assert_eq!(id, v.get("id").cloned());
                }
            }
        }
    }
}
