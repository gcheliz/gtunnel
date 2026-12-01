use anyhow::{Context, Result};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::protocol::{
    modern_version, stamp_cacheable, stamp_modern, InitializeResult, JsonRpcError, JsonRpcRequest,
    JsonRpcResponse, ResourcesCapability, ServerCapabilities, ServerInfo, ToolsCapability,
    INSTRUCTIONS, INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, MODERN_PROTOCOL_VERSIONS,
    PARSE_ERROR,
};
use super::tools::{all_resources, all_tools, execute_tool, read_resource};
use super::validator::ToolValidator;

/// Handles a single incoming JSON-RPC 2.0 message line.
/// Returns Some(response) if a response is expected, or None for notifications.
pub async fn handle_message(line: &str) -> Option<JsonRpcResponse> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Two steps, because JSON-RPC gives them two codes: text that is not JSON
    // is a parse error, and JSON that is not a request is an invalid one
    let value: serde_json::Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(e) => {
            return Some(JsonRpcResponse::error(
                None,
                JsonRpcError::new(PARSE_ERROR, format!("Parse error: {e}")),
            ));
        }
    };
    let id = value.get("id").cloned();
    let req: JsonRpcRequest = match serde_json::from_value(value) {
        Ok(r) => r,
        Err(e) => {
            return Some(JsonRpcResponse::error(
                id,
                JsonRpcError::new(INVALID_REQUEST, format!("Invalid Request: {e}")),
            ));
        }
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
                    "capabilities": capabilities(),
                    "instructions": INSTRUCTIONS,
                }),
            )),
        ));
    }

    let method = req.method.clone();
    let mut resp = dispatch(req, id).await?;
    if modern {
        resp.result = resp
            .result
            .map(|r| stamp_modern(stamp_cacheable(&method, r)));
    }
    Some(resp)
}

/// One set of capabilities for `initialize` and `server/discover`, so the two
/// eras cannot advertise different things.
fn capabilities() -> ServerCapabilities {
    ServerCapabilities {
        tools: Some(ToolsCapability {
            list_changed: Some(false),
        }),
        resources: Some(ResourcesCapability {
            subscribe: Some(false),
            list_changed: Some(false),
        }),
    }
}

async fn dispatch(req: JsonRpcRequest, id: Option<serde_json::Value>) -> Option<JsonRpcResponse> {
    match req.method.as_str() {
        "initialize" => {
            let requested = req
                .params
                .as_ref()
                .and_then(|p| p.get("protocolVersion"))
                .and_then(serde_json::Value::as_str);
            let version = super::protocol::negotiate_version(requested);
            let result = InitializeResult {
                protocol_version: version.to_string(),
                capabilities: capabilities(),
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

            match execute_tool(tool_name, arguments).await {
                Ok(res) => Some(JsonRpcResponse::success(id, json!(res))),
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

            match read_resource(uri) {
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

/// Runs the Model Context Protocol stdio server loop.
/// Reads from stdin line-by-line and writes JSON-RPC responses to stdout.
pub async fn run() -> Result<()> {
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut reader = BufReader::new(stdin);
    let mut raw = Vec::new();

    // Bytes, not `lines()`: a line that is not UTF-8 is one client's mistake,
    // and `lines()` reports it as an error that a `while let Ok` took for the
    // end of input, so every request after it went unanswered with exit 0
    loop {
        raw.clear();
        let read = reader
            .read_until(b'\n', &mut raw)
            .await
            .context("Failed to read from stdin")?;
        if read == 0 {
            break;
        }
        let resp = match std::str::from_utf8(&raw) {
            Ok(line) => handle_message(line).await,
            Err(e) => Some(JsonRpcResponse::error(
                None,
                JsonRpcError::new(PARSE_ERROR, format!("Parse error: {e}")),
            )),
        };
        if let Some(resp) = resp {
            let serialized = serde_json::to_string(&resp)?;
            match write_line(&mut stdout, &serialized).await {
                // The client closed its end: it has gone, which ends the
                // session rather than failing it
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
                other => other?,
            }
        }
    }

    Ok(())
}

async fn write_line(stdout: &mut tokio::io::Stdout, line: &str) -> std::io::Result<()> {
    stdout.write_all(line.as_bytes()).await?;
    stdout.write_all(b"\n").await?;
    stdout.flush().await
}
