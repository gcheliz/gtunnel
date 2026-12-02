use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PARSE_ERROR: i32 = -32700;
pub const INVALID_REQUEST: i32 = -32600;
pub const METHOD_NOT_FOUND: i32 = -32601;
pub const INVALID_PARAMS: i32 = -32602;
pub const INTERNAL_ERROR: i32 = -32603;

/// Newest first, so `[0]` is what an unknown or missing request falls back to.
/// A client newer than this list gets the latest we speak rather than an
/// error: a client that also knows the stateless era then stays on the
/// handshake path instead of guessing at one we do not serve (#149).
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2024-11-05"];

/// The stateless revision. It is not in `SUPPORTED_PROTOCOL_VERSIONS` on
/// purpose: that list answers `initialize`, and a stateless request has no
/// handshake to counter-offer in. The era is told apart by a request carrying
/// this revision in `_meta`, never by a method name, so a legacy client sees
/// no change (#149).
pub const MODERN_PROTOCOL_VERSIONS: [&str; 1] = ["2026-07-28"];

/// The revision is not valid JSON-RPC, so it has its own code rather than
/// borrowing `INVALID_PARAMS`: a client reads `data.supported` and retries.
pub const UNSUPPORTED_PROTOCOL_VERSION: i32 = -32022;

pub const META_PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
pub const META_CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
pub const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";

/// Echo the requested revision when we speak it, otherwise offer our latest.
/// The spec lets the server counter-offer, and the client decides whether to
/// continue, so this never fails on a missing or odd `protocolVersion`.
pub fn negotiate_version(requested: Option<&str>) -> &'static str {
    requested
        .and_then(|r| SUPPORTED_PROTOCOL_VERSIONS.iter().find(|v| **v == r))
        .copied()
        .unwrap_or(SUPPORTED_PROTOCOL_VERSIONS[0])
}

/// Checks the `_meta` of a request that opted into the stateless era.
/// `Ok(None)` means the request is legacy and must be served untouched;
/// `Ok(Some(version))` is a modern request this server speaks.
pub fn modern_version(params: Option<&Value>) -> Result<Option<&'static str>, JsonRpcError> {
    let Some(meta) = params
        .and_then(|p| p.get("_meta"))
        .and_then(Value::as_object)
    else {
        return Ok(None);
    };
    let Some(version) = meta.get(META_PROTOCOL_VERSION) else {
        return Ok(None);
    };
    let Some(requested) = version.as_str() else {
        return Err(JsonRpcError::new(
            INVALID_PARAMS,
            format!("'{META_PROTOCOL_VERSION}' must be a string"),
        ));
    };
    let Some(supported) = MODERN_PROTOCOL_VERSIONS.iter().find(|v| **v == requested) else {
        return Err(JsonRpcError::with_data(
            UNSUPPORTED_PROTOCOL_VERSION,
            "Unsupported protocol version",
            serde_json::json!({"supported": MODERN_PROTOCOL_VERSIONS, "requested": requested}),
        ));
    };
    if !meta
        .get(META_CLIENT_CAPABILITIES)
        .is_some_and(Value::is_object)
    {
        return Err(JsonRpcError::new(
            INVALID_PARAMS,
            format!("Missing '{META_CLIENT_CAPABILITIES}' in _meta"),
        ));
    }
    Ok(Some(supported))
}

/// How long a client may reuse a modern result, in milliseconds, or `None`
/// for a method whose result is not a `CacheableResult`.
///
/// The tool and resource lists and the discover document are fixed for a
/// binary (the template list included), so an hour is safe; `resources/read` serves live tunnel and account
/// state, so it must never be reused. Every one is `private` (see
/// [`stamp_cacheable`]) because that state belongs to one user.
pub fn cache_ttl_ms(method: &str) -> Option<u64> {
    match method {
        "server/discover" | "tools/list" | "resources/list" | "resources/templates/list" => {
            Some(3_600_000)
        }
        "resources/read" => Some(0),
        _ => None,
    }
}

/// Adds the required `ttlMs` and `cacheScope` of the 2026-07-28 schema to a
/// success result of `method`. Legacy eras never call this: the fields do not
/// exist before that version.
pub fn stamp_cacheable(method: &str, mut result: Value) -> Value {
    if let (Some(ttl), Some(obj)) = (cache_ttl_ms(method), result.as_object_mut()) {
        obj.insert("ttlMs".into(), ttl.into());
        obj.insert("cacheScope".into(), "private".into());
    }
    result
}

/// The question a stateless server asks in place of a result. No
/// `requestState`: the retry re-sends the arguments, so the server holds
/// nothing between the rounds and has nothing to sign.
pub fn stamp_input_required(requests: serde_json::Map<String, Value>) -> Value {
    serde_json::json!({"resultType": "input_required", "inputRequests": requests})
}

/// Stamps a modern result: `resultType` and the server identity, merged into
/// any `_meta` the result already has. A `resultType` already present stays,
/// or every `input_required` would be rewritten to `complete`.
pub fn stamp_modern(mut result: Value) -> Value {
    if let Some(obj) = result.as_object_mut() {
        obj.entry("resultType").or_insert_with(|| "complete".into());
        let meta = obj
            .entry("_meta")
            .or_insert_with(|| Value::Object(Default::default()));
        if let Some(meta) = meta.as_object_mut() {
            meta.insert(
                META_SERVER_INFO.into(),
                serde_json::json!({"name": "gtunnel", "version": env!("CARGO_PKG_VERSION")}),
            );
        }
    }
    result
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    #[serde(default = "default_jsonrpc")]
    pub jsonrpc: String,
    #[serde(default)]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Option<Value>,
}

fn default_jsonrpc() -> String {
    "2.0".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl JsonRpcError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(code: i32, message: impl Into<String>, data: Value) -> Self {
        Self {
            code,
            message: message.into(),
            data: Some(data),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcResponse {
    pub fn success(id: Option<Value>, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn error(id: Option<Value>, error: JsonRpcError) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            result: None,
            error: Some(error),
        }
    }
}

/// The usage rules every client gets, skill installed or not. They name only
/// what a tool description cannot: which calls need the user's yes, which tool
/// to reach for first, and what counts as success. Tool behaviour itself stays
/// in the tool descriptions, so the two never disagree.
pub const INSTRUCTIONS: &str = "gtunnel manages GCP IAP tunnels on this machine. \
Confirm with the user before gtunnel_delete_tunnel, gtunnel_move_tunnel, \
gtunnel_rename_tunnel, or gtunnel_expose_tunnel with public: true; each changes \
something the user owns or publishes it to anyone. For one-off access prefer \
gtunnel_run_tunnel with the shortest ttl_minutes that covers the task: it closes \
by itself. Before reporting success, read isError on the result, then the tunnel's \
health from gtunnel_get_status or gtunnel_list_tunnels; only \"healthy\" means it works.";

/// Icons arrived in this revision (SEP-973). An older client validating
/// `serverInfo` strictly would see an unknown field, so it is not sent one.
const ICONS_SINCE: &str = "2025-11-25";

const ICON_SVG: &str = include_str!("../notify/gtunnel.svg");

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ServerInfo {
    pub name: String,
    /// What a client shows as the server's name; `name` stays the identifier.
    pub title: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icons: Option<Vec<Icon>>,
}

impl ServerInfo {
    /// The identity for a negotiated revision. Revisions are dates, so string
    /// order is release order.
    pub fn for_version(protocol_version: &str) -> Self {
        Self {
            name: "gtunnel".to_string(),
            title: "gtunnel".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            icons: (protocol_version >= ICONS_SINCE).then(|| vec![Icon::gtunnel()]),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Icon {
    pub src: String,
    #[serde(rename = "mimeType")]
    pub mime_type: String,
    pub sizes: Vec<String>,
}

impl Icon {
    /// Inlined as a `data:` URI: the server has no URL to serve from, and a
    /// file path means nothing to a client on another machine.
    fn gtunnel() -> Self {
        Self {
            src: format!("data:image/svg+xml;base64,{}", base64(ICON_SVG.as_bytes())),
            mime_type: "image/svg+xml".to_string(),
            sizes: vec!["any".to_string()],
        }
    }
}

/// Standard padded base64 (RFC 4648). Hand-written because one small icon does
/// not justify a dependency.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ToolsCapability {
    #[serde(rename = "listChanged", skip_serializing_if = "Option::is_none")]
    pub list_changed: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ResourcesCapability {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscribe: Option<bool>,
    #[serde(rename = "listChanged", skip_serializing_if = "Option::is_none")]
    pub list_changed: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ServerCapabilities {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<ToolsCapability>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourcesCapability>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct InitializeResult {
    #[serde(rename = "protocolVersion")]
    pub protocol_version: String,
    pub capabilities: ServerCapabilities,
    #[serde(rename = "serverInfo")]
    pub server_info: ServerInfo,
    pub instructions: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolDefinition {
    pub name: String,
    /// What a client's approval prompt shows instead of the `gtunnel_` id.
    pub title: String,
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
    pub annotations: ToolAnnotations,
    /// Only the tools that answer in JSON declare one; a text answer has no
    /// shape to promise. It always admits the error envelope as well, because
    /// the spec holds every structured result to the schema, a failure included.
    #[serde(
        rename = "outputSchema",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub output_schema: Option<Value>,
}

/// All four hints are always emitted: the spec defaults `destructiveHint` and
/// `openWorldHint` to true, so leaving one out would mislabel a read-only or
/// local-only tool as destructive and open-world to a client that trusts them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolAnnotations {
    #[serde(rename = "readOnlyHint")]
    pub read_only_hint: bool,
    #[serde(rename = "destructiveHint")]
    pub destructive_hint: bool,
    #[serde(rename = "idempotentHint")]
    pub idempotent_hint: bool,
    #[serde(rename = "openWorldHint")]
    pub open_world_hint: bool,
}

impl ToolAnnotations {
    pub const fn new(
        read_only: bool,
        destructive: bool,
        idempotent: bool,
        open_world: bool,
    ) -> Self {
        Self {
            read_only_hint: read_only,
            destructive_hint: destructive,
            idempotent_hint: idempotent,
            open_world_hint: open_world,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ContentItem {
    #[serde(rename = "type")]
    pub content_type: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCallResult {
    pub content: Vec<ContentItem>,
    #[serde(rename = "isError", skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    /// The same `{"error":{"kind","message"}}` object `--json` prints, so an
    /// agent branches on one set of kind strings whichever door it used.
    #[serde(rename = "structuredContent", skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
}

impl ToolCallResult {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![ContentItem {
                content_type: "text".to_string(),
                text: text.into(),
            }],
            is_error: None,
            structured_content: None,
        }
    }

    /// A JSON answer. `text` is what agents already parse out of `content[0]`
    /// and stays byte for byte as it was; `structured` is the same data as the
    /// object the spec requires, which differs only where the text is an array.
    pub fn json(text: &impl Serialize, structured: Value) -> Self {
        Self {
            structured_content: Some(structured),
            ..Self::text(serde_json::to_string_pretty(text).unwrap_or_default())
        }
    }

    pub fn error(message: impl Into<String>) -> Self {
        Self {
            content: vec![ContentItem {
                content_type: "text".to_string(),
                text: message.into(),
            }],
            is_error: Some(true),
            structured_content: None,
        }
    }

    /// A tool error that keeps its kind. The text stays the full chain.
    pub fn failure(err: &anyhow::Error) -> Self {
        Self {
            structured_content: Some(crate::error::to_json(err)),
            ..Self::error(crate::error::message_of(err))
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ResourceDefinition {
    pub uri: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "mimeType", skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

/// An RFC 6570 URI template a client can fill in to read a resource that is
/// one of many, so a tunnel is addressable without listing every one.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ResourceTemplate {
    pub uri_template: String,
    pub name: String,
    pub title: String,
    pub description: String,
    pub mime_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ResourceContent {
    pub uri: String,
    #[serde(rename = "mimeType", skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ResourceReadResult {
    pub contents: Vec<ResourceContent>,
}

#[cfg(test)]
mod negotiation_tests {
    use super::*;

    #[test]
    fn a_supported_version_is_echoed() {
        for v in ["2025-11-25", "2025-06-18", "2024-11-05"] {
            assert_eq!(negotiate_version(Some(v)), v);
        }
    }

    #[test]
    fn anything_else_gets_the_latest() {
        for v in [None, Some(""), Some("1900-01-01"), Some("2026-07-28")] {
            assert_eq!(negotiate_version(v), "2025-11-25");
        }
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[test]
    fn base64_matches_the_rfc_4648_vectors() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(plain.as_bytes()), encoded);
        }
    }

    #[test]
    fn the_error_codes_are_the_ones_json_rpc_names() {
        assert_eq!(PARSE_ERROR, -32700);
        assert_eq!(INVALID_REQUEST, -32600);
        assert_eq!(METHOD_NOT_FOUND, -32601);
        assert_eq!(INVALID_PARAMS, -32602);
        assert_eq!(INTERNAL_ERROR, -32603);
    }

    #[test]
    fn a_request_without_a_version_is_read_as_json_rpc_2() {
        let request: JsonRpcRequest =
            serde_json::from_str(r#"{"id": 1, "method": "ping"}"#).unwrap();
        assert_eq!(request.jsonrpc, "2.0");
        assert_eq!(request.method, "ping");
    }

    #[test]
    fn the_instructions_name_only_tools_the_server_has() {
        let tools: Vec<String> = crate::mcp::tools::all_tools()
            .into_iter()
            .map(|t| t.name)
            .collect();
        for word in INSTRUCTIONS.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
            if word.starts_with("gtunnel_") {
                assert!(tools.iter().any(|t| t == word), "{word} is not a tool");
            }
        }
    }
}

#[cfg(test)]
mod failure_tests {
    use super::*;

    #[test]
    fn a_failed_tool_carries_the_kind_beside_the_text() {
        let err: anyhow::Error =
            crate::error::GtunnelError::not_found("Tunnel 'x' not found").into();
        let result = ToolCallResult::failure(&err.context("stop"));
        assert_eq!(result.is_error, Some(true));
        assert_eq!(result.content[0].text, "stop: Tunnel 'x' not found");
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["structuredContent"]["error"]["kind"], "not_found");
        assert_eq!(
            json["structuredContent"]["error"]["message"],
            "stop: Tunnel 'x' not found"
        );
    }
}

#[cfg(test)]
mod modern_tests {
    use super::*;
    use serde_json::json;

    fn params(meta: Value) -> Value {
        json!({ "_meta": meta })
    }

    #[test]
    fn a_request_without_the_version_key_is_legacy() {
        assert_eq!(modern_version(None), Ok(None));
        assert_eq!(modern_version(Some(&json!({}))), Ok(None));
        let p = params(json!({"progressToken": 1}));
        assert_eq!(modern_version(Some(&p)), Ok(None));
    }

    #[test]
    fn a_complete_modern_request_is_accepted() {
        let p = params(json!({META_PROTOCOL_VERSION: "2026-07-28", META_CLIENT_CAPABILITIES: {}}));
        assert_eq!(modern_version(Some(&p)), Ok(Some("2026-07-28")));
    }

    #[test]
    fn an_unknown_modern_version_lists_only_modern_ones() {
        let p = params(json!({META_PROTOCOL_VERSION: "2025-11-25", META_CLIENT_CAPABILITIES: {}}));
        let err = modern_version(Some(&p)).unwrap_err();
        assert_eq!(err.code, UNSUPPORTED_PROTOCOL_VERSION);
        assert_eq!(
            err.data,
            Some(json!({"supported": ["2026-07-28"], "requested": "2025-11-25"}))
        );
    }

    #[test]
    fn stamping_merges_into_an_existing_meta() {
        let out = stamp_modern(json!({"_meta": {"keep": 1}}));
        assert_eq!(out["resultType"], "complete");
        assert_eq!(out["_meta"]["keep"], 1);
        assert_eq!(out["_meta"][META_SERVER_INFO]["name"], "gtunnel");
    }

    mod props {
        use super::*;
        use proptest::prelude::*;

        /// A copy of the strategy in `server::tests::props`, shallower: the
        /// two test modules are private to their files, and a shared helper
        /// would need production code to expose one.
        fn json_value(depth: u32) -> impl Strategy<Value = Value> {
            let leaf = prop_oneof![
                Just(Value::Null),
                any::<bool>().prop_map(Value::Bool),
                any::<i64>().prop_map(|n| json!(n)),
                any::<String>().prop_map(Value::String),
            ];
            let key = prop_oneof![
                Just("_meta".to_string()),
                Just(META_PROTOCOL_VERSION.to_string()),
                Just(META_CLIENT_CAPABILITIES.to_string()),
                "[a-z]{0,6}",
            ];
            leaf.prop_recursive(depth, 32, 4, move |inner| {
                prop_oneof![
                    prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
                    prop::collection::btree_map(key.clone(), inner.clone(), 0..4)
                        .prop_map(|m| Value::Object(m.into_iter().collect())),
                    (inner.clone(), inner).prop_map(|(version, caps)| json!({"_meta": {
                        META_PROTOCOL_VERSION: version,
                        META_CLIENT_CAPABILITIES: caps,
                    }})),
                ]
            })
        }

        proptest! {
            #[test]
            fn modern_version_answers_any_params(p in prop::option::of(json_value(3))) {
                if let Err(e) = modern_version(p.as_ref()) {
                    prop_assert!(
                        [INVALID_PARAMS, UNSUPPORTED_PROTOCOL_VERSION].contains(&e.code),
                        "unexpected code {}",
                        e.code
                    );
                }
            }
        }
    }

    #[test]
    fn stamp_modern_keeps_an_existing_result_type() {
        let kept = stamp_modern(json!({"resultType": "input_required"}));
        assert_eq!(kept["resultType"], "input_required");
        assert_eq!(stamp_modern(json!({}))["resultType"], "complete");
    }

    #[test]
    fn an_input_required_result_names_its_requests_and_no_state() {
        let mut requests = serde_json::Map::new();
        requests.insert("k".into(), json!({"method": "elicitation/create"}));
        let out = stamp_input_required(requests);
        assert_eq!(out["resultType"], "input_required");
        assert_eq!(out["inputRequests"]["k"]["method"], "elicitation/create");
        assert!(out.get("requestState").is_none());
    }
}
