mod common;

use common::{alive, sleeper, Harness};
use std::fs;
use std::io::Write;
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const STUB: &str = r#"#!/bin/sh
exit 0
"#;

// Login passes, so a start gets as far as the job; only the tunnel itself fails
#[cfg(target_os = "macos")]
const FAILING_STUB: &str = r#"#!/bin/sh
case "$1 $2" in
  "auth print-access-token")
    echo stub-token
    exit 0
    ;;
esac
echo "ERROR: boom" >&2
exit 1
"#;

const TWO_ACCOUNTS: &str = r#"selected_account = "demo"

[[accounts]]
name = "demo"
gcloud_configuration = "work"
project = "example-dev-1a2b"
default_zone = "europe-west1-b"

[[accounts]]
name = "other"
gcloud_configuration = "other"
project = "example-prod-3c4d"
default_zone = "europe-west1-b"
"#;

use common::{CONFIG, TUNNELS};

// The MCP server also runs with discovery off, so no test looks for a real
// project through the machine's gcloud
impl Harness {
    fn new() -> Self {
        Self::stubbed(STUB)
    }

    // The supervisor sleeps its first backoff before launchd reports the
    // failure: the default 10 s, scaled by a random jitter, made a failed
    // start take 0-11 s. A variable, not `[restart]` in config.toml: the start
    // writes it into the job's environment, and the job does not inherit
    // `GTUNNEL_CONFIG_DIR`
    #[cfg(target_os = "macos")]
    fn failing_gcloud() -> Harness {
        Self::stubbed(FAILING_STUB).with_env("GTUNNEL_RESTART_BASE_BACKOFF", "500ms")
    }

    fn logged_out() -> Harness {
        Self::configured(LOGGED_OUT_STUB, TWO_ACCOUNTS)
    }

    fn stubbed(stub: &str) -> Harness {
        Self::configured(stub, CONFIG)
    }

    fn configured(stub: &str, config: &str) -> Harness {
        Harness::build(&[("gcloud", stub)], config, Some(TUNNELS))
            .with_env("GTUNNEL_NO_DISCOVERY", "1")
    }

    fn run_mcp_pipe(&self, input: &str) -> (String, String, bool) {
        self.run_mcp_pipe_bytes(input.as_bytes())
    }

    fn run_mcp_pipe_bytes(&self, input: &[u8]) -> (String, String, bool) {
        let mut child = self
            .command(&["mcp"], &[])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn gtunnel mcp");

        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(input).unwrap();
            stdin.flush().unwrap();
        }

        let out = child.wait_with_output().expect("wait on mcp");
        (
            common::text(&out.stdout),
            common::text(&out.stderr),
            out.status.success(),
        )
    }

    fn run_text(&self, args: &[&str]) -> (String, String, bool) {
        let out = self.run(args);
        (
            common::text(&out.stdout),
            common::text(&out.stderr),
            out.status.success(),
        )
    }
}

#[test]
fn validate_counts_the_template() {
    let h = Harness::new();
    let (stdout, stderr, success) = h.run_text(&["mcp", "--validate"]);
    assert!(success, "stderr: {stderr}");
    assert!(
        stdout.contains("Validated 14 tools, 2 resources and 1 resource template successfully.")
    );
}

#[test]
fn mcp_stdio_initialize_handshake() {
    let h = Harness::new();
    for version in ["2024-11-05", "2025-06-18", "2025-11-25"] {
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"{version}"}}}}"#
        );
        let (stdout, stderr, success) = h.run_mcp_pipe(&format!("{req}\n"));
        assert!(success, "stderr: {stderr}");

        let line = stdout.lines().next().expect("response line");
        let resp: serde_json::Value = serde_json::from_str(line).expect("valid json response");
        assert_eq!(resp["jsonrpc"], "2.0");
        assert_eq!(resp["id"], 1);
        assert_eq!(resp["result"]["protocolVersion"], version);
        assert_eq!(resp["result"]["serverInfo"]["name"], "gtunnel");
        assert!(resp["result"]["capabilities"]["tools"].is_object());
        assert!(resp["result"]["capabilities"]["resources"].is_object());
    }
}

#[test]
fn initialize_without_params_answers_the_latest() {
    let h = Harness::new();
    let req = r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#;
    let (stdout, stderr, success) = h.run_mcp_pipe(&format!("{req}\n"));
    assert!(success, "stderr: {stderr}");

    let line = stdout.lines().next().expect("response line");
    let resp: serde_json::Value = serde_json::from_str(line).expect("valid json response");
    assert_eq!(resp["result"]["protocolVersion"], "2025-11-25");
}

#[test]
fn initialize_from_a_newer_client_answers_the_latest() {
    let h = Harness::new();
    let req = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2026-07-28"}}"#;
    let (stdout, stderr, success) = h.run_mcp_pipe(&format!("{req}\n"));
    assert!(success, "stderr: {stderr}");

    let line = stdout.lines().next().expect("response line");
    let resp: serde_json::Value = serde_json::from_str(line).expect("valid json response");
    assert_eq!(resp["result"]["protocolVersion"], "2025-11-25");
}

#[test]
fn mcp_stdio_tools_list_returns_fourteen_tools() {
    let h = Harness::new();
    let req = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
    let (stdout, stderr, success) = h.run_mcp_pipe(&format!("{req}\n"));
    assert!(success, "stderr: {stderr}");

    let line = stdout.lines().next().expect("response line");
    let resp: serde_json::Value = serde_json::from_str(line).expect("valid json response");
    let tools = resp["result"]["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 14);

    let tool_names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(tool_names.contains(&"gtunnel_list_tunnels"));
    assert!(tool_names.contains(&"gtunnel_start_tunnel"));
    assert!(tool_names.contains(&"gtunnel_stop_tunnel"));
    assert!(tool_names.contains(&"gtunnel_restart_tunnel"));
    assert!(tool_names.contains(&"gtunnel_get_status"));
    assert!(tool_names.contains(&"gtunnel_get_logs"));
    assert!(tool_names.contains(&"gtunnel_add_tunnel"));
    assert!(tool_names.contains(&"gtunnel_delete_tunnel"));
    assert!(tool_names.contains(&"gtunnel_list_accounts"));
    assert!(tool_names.contains(&"gtunnel_doctor"));
    assert!(tool_names.contains(&"gtunnel_run_tunnel"));
    assert!(tool_names.contains(&"gtunnel_rename_tunnel"));
    assert!(tool_names.contains(&"gtunnel_move_tunnel"));
    assert!(tool_names.contains(&"gtunnel_expose_tunnel"));
}

fn listed_tools() -> Vec<serde_json::Value> {
    let h = Harness::new();
    let req = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
    let (stdout, stderr, success) = h.run_mcp_pipe(&format!("{req}\n"));
    assert!(success, "stderr: {stderr}");
    let line = stdout.lines().next().expect("response line");
    let resp: serde_json::Value = serde_json::from_str(line).expect("valid json response");
    resp["result"]["tools"].as_array().expect("tools").clone()
}

#[test]
fn every_tool_carries_a_title_and_all_four_hints() {
    for tool in listed_tools() {
        let name = tool["name"].as_str().unwrap();
        let title = tool["title"].as_str().unwrap_or("");
        assert!(!title.is_empty(), "{name} has no title");
        for hint in [
            "readOnlyHint",
            "destructiveHint",
            "idempotentHint",
            "openWorldHint",
        ] {
            assert!(
                tool["annotations"][hint].is_boolean(),
                "{name} lacks boolean {hint}"
            );
        }
    }
}

#[test]
fn read_only_and_destructive_tools_say_so() {
    let read_only = [
        "gtunnel_list_tunnels",
        "gtunnel_get_status",
        "gtunnel_get_logs",
        "gtunnel_list_accounts",
        "gtunnel_doctor",
    ];
    let destructive = [
        "gtunnel_stop_tunnel",
        "gtunnel_restart_tunnel",
        "gtunnel_delete_tunnel",
        "gtunnel_rename_tunnel",
        "gtunnel_move_tunnel",
        "gtunnel_expose_tunnel",
    ];
    for tool in listed_tools() {
        let name = tool["name"].as_str().unwrap();
        let a = &tool["annotations"];
        assert_eq!(
            a["readOnlyHint"].as_bool().unwrap(),
            read_only.contains(&name),
            "readOnlyHint of {name}"
        );
        assert_eq!(
            a["destructiveHint"].as_bool().unwrap(),
            destructive.contains(&name),
            "destructiveHint of {name}"
        );
    }
}

// The hints are four positional bools, so a swap of the last two compiles and
// passes every other test; this pins each tool to its row
#[test]
fn every_tool_carries_its_idempotent_and_open_world_hints() {
    let expected = [
        ("gtunnel_list_tunnels", true, false),
        ("gtunnel_get_status", true, false),
        ("gtunnel_get_logs", true, false),
        ("gtunnel_list_accounts", true, false),
        ("gtunnel_doctor", true, true),
        ("gtunnel_start_tunnel", true, true),
        ("gtunnel_stop_tunnel", true, false),
        ("gtunnel_restart_tunnel", true, true),
        ("gtunnel_add_tunnel", false, true),
        ("gtunnel_run_tunnel", false, true),
        ("gtunnel_delete_tunnel", false, false),
        ("gtunnel_rename_tunnel", false, true),
        ("gtunnel_move_tunnel", false, true),
        ("gtunnel_expose_tunnel", false, true),
    ];
    let tools = listed_tools();
    for (name, idempotent, open_world) in expected {
        let tool = tools
            .iter()
            .find(|t| t["name"] == name)
            .unwrap_or_else(|| panic!("{name} is listed"));
        let a = &tool["annotations"];
        assert_eq!(a["idempotentHint"], idempotent, "idempotentHint of {name}");
        assert_eq!(a["openWorldHint"], open_world, "openWorldHint of {name}");
    }
}

/// `tools/list` and one `tools/call` in a single process, so the schema the
/// server advertised is the one its own answer is held to.
fn call_with_schema(
    h: &Harness,
    tool: &str,
    args: serde_json::Value,
) -> (Option<serde_json::Value>, serde_json::Value) {
    let list = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
    let call = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {"name": tool, "arguments": args},
    });
    let (stdout, stderr, success) = h.run_mcp_pipe(&format!("{list}\n{call}\n"));
    assert!(success, "stderr: {stderr}");
    let mut lines = stdout.lines();
    let listed: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    let called: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    let schema = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == tool)
        .and_then(|t| t.get("outputSchema").cloned());
    (schema, called["result"].clone())
}

fn assert_conforms(schema: &Option<serde_json::Value>, result: &serde_json::Value) {
    let schema = schema.as_ref().expect("the tool declares an outputSchema");
    let validator = jsonschema::validator_for(schema).expect("a valid schema");
    let structured = &result["structuredContent"];
    assert!(
        validator.is_valid(structured),
        "structuredContent does not match its outputSchema: {structured}"
    );
}

#[test]
fn each_json_tools_structured_output_matches_its_schema() {
    type Check = fn(&serde_json::Value) -> bool;
    let rows: [(&str, serde_json::Value, &str, Check); 4] = [
        (
            "gtunnel_list_accounts",
            serde_json::json!({}),
            "the selected account is demo",
            |v| v["selected_account"] == "demo",
        ),
        (
            "gtunnel_list_tunnels",
            serde_json::json!({}),
            "the first tunnel is db",
            |v| v["tunnels"][0]["name"] == "db",
        ),
        (
            "gtunnel_get_status",
            serde_json::json!({"name": "db"}),
            "a stopped tunnel has no probe latency",
            |v| v["probe_latency_ms"].is_null(),
        ),
        (
            "gtunnel_doctor",
            serde_json::json!({}),
            "the findings are an array",
            |v| v["findings"].is_array(),
        ),
    ];
    for (tool, args, what, check) in rows {
        let h = Harness::new();
        let (schema, result) = call_with_schema(&h, tool, args);
        // `assert_conforms` is shared and names no tool, so the row is named here
        let conforms = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_conforms(&schema, &result)
        }));
        assert!(
            conforms.is_ok(),
            "{tool}: the schema check failed: {result}"
        );
        assert!(
            check(&result["structuredContent"]),
            "{tool}: {what}: {result}"
        );
    }
}

#[test]
fn a_stopped_tunnel_reads_stopped_in_list_and_in_get_status() {
    let h = Harness::new();
    let rows = json_text(&call(&h, "gtunnel_list_tunnels", "{}"));
    assert_eq!(rows[0]["health"], "stopped", "{rows}");
    let s = json_text(&call(&h, "gtunnel_get_status", r#"{"name":"db"}"#));
    assert_eq!(s["status"], "stopped", "{s}");
    assert_eq!(s["health"], "stopped", "{s}");
}

// A protocol error carries no kind and, built from `to_string`, only the
// outermost context: "Failed to parse <path>" with no line to go and fix
#[test]
fn a_broken_tunnels_file_is_a_tool_failure_naming_the_parsers_line_and_column() {
    let h = Harness::new();
    fs::write(
        h.dir.path().join("config/tunnels.toml"),
        "[[tunnels]]\nname = \n",
    )
    .unwrap();
    for tool in [
        "gtunnel_list_tunnels",
        "gtunnel_get_status",
        "gtunnel_get_logs",
    ] {
        let args = if tool == "gtunnel_list_tunnels" {
            "{}"
        } else {
            r#"{"name":"db"}"#
        };
        let result = call(&h, tool, args);
        assert_eq!(result["isError"], true, "{tool}: {result}");
        let text = result["content"][0]["text"].as_str().expect("text");
        assert!(
            text.contains("line 2, column"),
            "{tool}: the parser's position is missing: {text}"
        );
        assert_eq!(kind(&result), "internal", "{tool}: {result}");
    }
}

#[test]
fn list_tunnels_with_no_tunnels_is_an_empty_array() {
    let h = Harness::new();
    fs::write(h.dir.path().join("config/tunnels.toml"), "").unwrap();
    let (schema, result) = call_with_schema(&h, "gtunnel_list_tunnels", serde_json::json!({}));
    assert_conforms(&schema, &result);
    assert_eq!(
        result["structuredContent"],
        serde_json::json!({"tunnels": []})
    );
}

#[test]
fn a_failed_json_tool_still_matches_its_schema() {
    let h = Harness::new();
    let (schema, result) = call_with_schema(
        &h,
        "gtunnel_list_tunnels",
        serde_json::json!({"account": "nope"}),
    );
    assert_eq!(result["isError"], true);
    assert_eq!(result["structuredContent"]["error"]["kind"], "not_found");
    assert_conforms(&schema, &result);
}

#[test]
fn json_tool_text_is_unchanged() {
    let h = Harness::new();
    let (_, result) = call_with_schema(&h, "gtunnel_list_tunnels", serde_json::json!({}));
    let text = result["content"][0]["text"].as_str().unwrap();
    let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
    assert!(parsed.is_array(), "the text stays the bare array: {text}");
    // Byte for byte what the text was before structured output: the row's own
    // field order, which a re-serialised `Value` would sort away
    let expected = r#"[
  {
    "status": "stopped",
    "name": "db",
    "mode": "access",
    "url": "localhost:15432",
    "target": "postgres-1:5432 (europe-west1-b)",
    "account": "demo",
    "auto_start": false,
    "unmanaged": false,
    "run": false,
    "local_port": 15432,
    "health": "stopped"
  }
]"#;
    assert_eq!(text, expected);
}

#[test]
fn text_tools_declare_no_output_schema() {
    for tool in listed_tools() {
        let name = tool["name"].as_str().unwrap();
        let text_only = [
            "gtunnel_start_tunnel",
            "gtunnel_stop_tunnel",
            "gtunnel_restart_tunnel",
            "gtunnel_get_logs",
            "gtunnel_add_tunnel",
            "gtunnel_delete_tunnel",
            "gtunnel_rename_tunnel",
            "gtunnel_move_tunnel",
        ];
        assert_eq!(
            tool.get("outputSchema").is_some(),
            !text_only.contains(&name),
            "outputSchema presence of {name}"
        );
    }
}

#[test]
fn a_tool_call_with_missing_or_mistyped_arguments_is_invalid_params() {
    for (id, tool, arguments, message) in [
        (
            None,
            "gtunnel_start_tunnel",
            serde_json::json!({}),
            "auth_expired",
        ),
        // gtunnel_stop_tunnel requires "name"; start does not, since
        // `auth_expired` takes its place
        (
            Some(3),
            "gtunnel_stop_tunnel",
            serde_json::json!({}),
            "Missing required parameter 'name'",
        ),
        // name must be a string, pass integer instead
        (
            Some(4),
            "gtunnel_start_tunnel",
            serde_json::json!({"name": 12345}),
            "Parameter 'name' must be of type string",
        ),
    ] {
        let h = Harness::new();
        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id.unwrap_or(4),
            "method": "tools/call",
            "params": {"name": tool, "arguments": arguments},
        });
        let (stdout, stderr, success) = h.run_mcp_pipe(&format!("{req}\n"));
        assert!(success, "{tool} {arguments}: stderr: {stderr}");

        let line = stdout
            .lines()
            .next()
            .unwrap_or_else(|| panic!("{tool} {arguments}: no response line"));
        let resp: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("{tool} {arguments}: invalid json response: {e}: {line}"));
        if let Some(id) = id {
            assert_eq!(resp["id"], id, "{tool} {arguments}: {line}");
            assert!(resp["error"].is_object(), "{tool} {arguments}: {line}");
        }
        assert_eq!(resp["error"]["code"], -32602, "{tool} {arguments}: {line}"); // INVALID_PARAMS
        assert!(
            resp["error"]["message"]
                .as_str()
                .unwrap_or_else(|| panic!("{tool} {arguments}: no error message: {line}"))
                .contains(message),
            "{tool} {arguments}: {line}"
        );
    }
}

#[test]
fn mcp_stdio_tool_call_list_accounts_succeeds() {
    let h = Harness::new();
    let req = r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"gtunnel_list_accounts","arguments":{}}}"#;
    let (stdout, stderr, success) = h.run_mcp_pipe(&format!("{req}\n"));
    assert!(success, "stderr: {stderr}");

    let line = stdout.lines().next().expect("response line");
    let resp: serde_json::Value = serde_json::from_str(line).expect("valid json response");
    assert_eq!(resp["id"], 5);
    assert!(resp["result"]["content"].is_array());
    let text = resp["result"]["content"][0]["text"].as_str().unwrap();
    let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(parsed["selected_account"], "demo");
    assert_eq!(parsed["accounts"][0]["name"], "demo");
}

#[test]
fn the_accounts_resource_is_the_list_accounts_payload() {
    let h = Harness::new();
    // An impersonated account with a relay: the two fields the resource served
    // before the two paths shared one payload must not be lost on the way.
    fs::write(
        h.dir.path().join("config/config.toml"),
        format!(
            "{CONFIG}impersonate_service_account = \"sa@example-dev-1a2b.iam.gserviceaccount.com\"\n\n\
             [accounts.expose]\n\
             relay_instance = \"relay\"\n\
             relay_zone = \"europe-west1-b\"\n\
             network = \"default\"\n\
             default_domain = \"example.internal\"\n"
        ),
    )
    .unwrap();
    let tool = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"gtunnel_list_accounts","arguments":{}}}"#;
    let read = r#"{"jsonrpc":"2.0","id":2,"method":"resources/read","params":{"uri":"gtunnel://accounts"}}"#;
    let list = r#"{"jsonrpc":"2.0","id":3,"method":"resources/list"}"#;
    let (stdout, stderr, ok) = h.run_mcp_pipe(&format!("{tool}\n{read}\n{list}\n"));
    assert!(ok, "stderr: {stderr}");
    let f = frames(&stdout);
    let from_tool: serde_json::Value =
        serde_json::from_str(f[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let from_resource: serde_json::Value =
        serde_json::from_str(f[1]["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(from_resource, from_tool);
    assert_eq!(from_resource["selected_account"], "demo");
    assert_eq!(from_resource["accounts"][0]["selected"], true);
    assert_eq!(
        from_resource["accounts"][0]["impersonate_service_account"],
        "sa@example-dev-1a2b.iam.gserviceaccount.com"
    );
    assert_eq!(
        from_resource["accounts"][0]["expose"]["relay_instance"],
        "relay"
    );
    let desc = f[2]["result"]["resources"][1]["description"]
        .as_str()
        .unwrap();
    assert!(desc.contains("gtunnel_list_accounts"), "{desc}");
}

#[test]
fn mcp_stdio_resources_list_and_read() {
    let h = Harness::new();
    let req_list = r#"{"jsonrpc":"2.0","id":6,"method":"resources/list"}"#;
    let req_read = r#"{"jsonrpc":"2.0","id":7,"method":"resources/read","params":{"uri":"gtunnel://accounts"}}"#;
    let (stdout, stderr, success) = h.run_mcp_pipe(&format!("{req_list}\n{req_read}\n"));
    assert!(success, "stderr: {stderr}");

    let mut lines = stdout.lines();
    let list_line = lines.next().expect("list line");
    let resp_list: serde_json::Value = serde_json::from_str(list_line).unwrap();
    let resources = resp_list["result"]["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 2);

    let read_line = lines.next().expect("read line");
    let resp_read: serde_json::Value = serde_json::from_str(read_line).unwrap();
    assert_eq!(resp_read["id"], 7);
    assert_eq!(
        resp_read["result"]["contents"][0]["uri"],
        "gtunnel://accounts"
    );
}

#[test]
fn a_malformed_or_unknown_request_gets_its_json_rpc_error_code() {
    for (label, input, code, id) in [
        (
            "an unknown method",
            r#"{"jsonrpc":"2.0","id":8,"method":"unsupported/method"}"#,
            -32601, // METHOD_NOT_FOUND
            Some(8),
        ),
        (
            "text that is not JSON",
            "not valid json at all",
            -32700, // PARSE_ERROR
            None,
        ),
        // Valid JSON with an id and no method: the text parsed, the request did not
        (
            "JSON that is not a request",
            "{\"jsonrpc\":\"2.0\",\"id\":1}",
            -32600, // INVALID_REQUEST
            Some(1),
        ),
    ] {
        let h = Harness::new();
        let (stdout, stderr, success) = h.run_mcp_pipe(&format!("{input}\n"));
        assert!(success, "{label}: stderr: {stderr}");

        let line = stdout
            .lines()
            .next()
            .unwrap_or_else(|| panic!("{label}: no response line"));
        let resp: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("{label}: invalid json response: {e}: {line}"));
        if let Some(id) = id {
            assert_eq!(resp["id"], id, "{label}: {line}");
        }
        assert_eq!(resp["error"]["code"], code, "{label}: {line}");
    }
}

// Every line of stdout is a frame: a stray `println!` from a command core would
// break the client's parser, so one that is not a JSON-RPC 2.0 object fails here
fn frames(stdout: &str) -> Vec<serde_json::Value> {
    stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            let v: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("stdout line is not JSON ({e}): {line}"));
            assert_eq!(v["jsonrpc"], "2.0", "not a JSON-RPC 2.0 object: {line}");
            v
        })
        .collect()
}

#[test]
fn mutating_tools_write_only_json_rpc_to_stdout() {
    let h = Harness::new();
    let input = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"gtunnel_add_tunnel","arguments":{"name":"k8s","target":"10.0.0.10:443","via":"bastion","start":false}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"gtunnel_stop_tunnel","arguments":{"name":"db"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"gtunnel_delete_tunnel","arguments":{"name":"k8s"}}}"#,
        "\n",
    );
    let (stdout, stderr, ok) = h.run_mcp_pipe(input);
    assert!(ok, "stderr: {stderr}");
    let frames = frames(&stdout);
    assert_eq!(frames.len(), 4, "{stdout}");
    for f in &frames[1..] {
        assert!(f.get("result").is_some(), "{f}");
        assert_ne!(f["result"]["isError"], serde_json::json!(true), "{f}");
    }
}

#[test]
fn a_tool_failure_carries_is_error_and_the_cause_chain() {
    let h = Harness::new();
    let input = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"gtunnel_delete_tunnel","arguments":{"name":"nope"}}}"#,
        "\n",
    );
    let (stdout, _, _) = h.run_mcp_pipe(input);
    let frames = frames(&stdout);
    assert_eq!(
        frames[0]["result"]["isError"],
        serde_json::json!(true),
        "{stdout}"
    );
    let text = frames[0]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("nope"), "{text}");
}

#[test]
fn add_with_an_instance_that_reads_as_a_flag_is_invalid_params() {
    let h = Harness::new();
    let input = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"gtunnel_add_tunnel","arguments":{"name":"bad","target":"10.0.0.10:22","via":"--command=id"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"gtunnel_add_tunnel","arguments":{"name":"bad","target":"-oProxyCommand=id:22","via":"bastion"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"gtunnel_run_tunnel","arguments":{"target":"--command=id:22","ttl_minutes":5}}}"#,
        "\n",
    );
    let (stdout, _, _) = h.run_mcp_pipe(input);
    let frames = frames(&stdout);
    assert_eq!(frames.len(), 3, "{stdout}");
    for f in &frames {
        assert_eq!(f["error"]["code"], -32602, "{f}");
    }
    let msg = frames[0]["error"]["message"].as_str().unwrap();
    assert!(msg.contains("--command=id"), "{msg}");
    let tunnels = fs::read_to_string(h.dir.path().join("config/tunnels.toml")).unwrap();
    assert!(!tunnels.contains("bad"), "{tunnels}");
}

// The job is a launchd one, so the test needs a macOS user session. Its tunnel
// is not `k8s`: tests run in parallel and a label is shared by name, so the
// other tests' delete of `k8s` would unload this job mid-start
#[cfg(target_os = "macos")]
#[test]
fn add_with_failed_start_keeps_the_record_and_reports_the_failure() {
    let h = Harness::failing_gcloud();
    let add = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"gtunnel_add_tunnel","arguments":{"name":"redis","target":"10.0.0.10:443","via":"bastion","start":true}}}"#,
        "\n",
    );
    let (stdout, _, _) = h.run_mcp_pipe(add);
    let tunnels = fs::read_to_string(h.dir.path().join("config/tunnels.toml")).unwrap();
    // The failed start leaves a loaded job in the user's launchd domain
    let del = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"gtunnel_delete_tunnel","arguments":{"name":"redis"}}}"#,
        "\n",
    );
    h.run_mcp_pipe(del);

    let frames = frames(&stdout);
    assert_eq!(
        frames[0]["result"]["isError"],
        serde_json::json!(true),
        "{stdout}"
    );
    let text = frames[0]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("redis failed to start"), "{text}");
    // The failure must come from launchd's `Error`, not from the deadline
    assert!(!text.contains("not listening after"), "{text}");
    assert!(tunnels.contains("name = \"redis\""), "{tunnels}");
}

#[test]
fn mcp_list_tunnels_includes_a_live_run_and_marks_it() {
    let h = Harness::new();
    let mut sleeper = Command::new("/bin/sleep").arg("30").spawn().expect("sleep");
    write_run_record(&h, "demo", "scratch", sleeper.id(), ACCESS_SPEC);
    let req = r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"gtunnel_list_tunnels","arguments":{}}}"#;
    let (stdout, stderr, success) = h.run_mcp_pipe(&format!("{req}\n"));
    let _ = sleeper.kill();
    let _ = sleeper.wait();
    assert!(success, "stderr: {stderr}");
    let resp: serde_json::Value =
        serde_json::from_str(stdout.lines().next().expect("line")).expect("json");
    let text = resp["result"]["content"][0]["text"].as_str().expect("text");
    let rows: serde_json::Value = serde_json::from_str(text).expect("rows");
    let run = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "scratch")
        .expect("the run is listed");
    assert_eq!(run["run"], true);
    assert_eq!(run["mode"], "access");
    assert_eq!(run["status"], "running");
    assert_eq!(run["expires_at"], run_started() + 300);
    let declared = rows.as_array().unwrap().iter().find(|r| r["name"] == "db");
    assert_eq!(declared.map(|r| r["run"].clone()), Some(false.into()));
}

/// The keys of each row, by name, from a JSON array of list rows.
fn keys_by_name(rows: &serde_json::Value) -> std::collections::BTreeMap<String, Vec<String>> {
    rows.as_array()
        .expect("an array of rows")
        .iter()
        .map(|r| {
            let obj = r.as_object().expect("a row object");
            let mut keys: Vec<String> = obj.keys().cloned().collect();
            keys.sort();
            (r["name"].as_str().unwrap().to_string(), keys)
        })
        .collect()
}

#[test]
fn list_json_and_mcp_list_tunnels_have_the_same_keys_for_a_tunnel_and_a_run() {
    let h = Harness::new();
    let mut sleeper = Command::new("/bin/sleep").arg("30").spawn().expect("sleep");
    write_run_record(&h, "demo", "scratch", sleeper.id(), ACCESS_SPEC);
    let mcp = json_text(&call(&h, "gtunnel_list_tunnels", "{}"));
    let (cli, stderr, success) = h.run_text(&["list", "--json"]);
    let _ = sleeper.kill();
    let _ = sleeper.wait();
    assert!(success, "stderr: {stderr}");
    let cli: serde_json::Value = serde_json::from_str(&cli).expect("list --json");

    let (cli, mcp) = (keys_by_name(&cli), keys_by_name(&mcp));
    assert_eq!(cli.len(), 2, "{cli:?}");
    assert_eq!(cli, mcp);
    for keys in cli.values() {
        assert!(keys.contains(&"health".to_string()), "{keys:?}");
        assert!(keys.contains(&"local_port".to_string()), "{keys:?}");
        assert!(keys.contains(&"unmanaged".to_string()), "{keys:?}");
    }
}

#[test]
fn mcp_list_tunnels_gives_a_public_run_no_local_port() {
    let h = Harness::new();
    let mut sleeper = Command::new("/bin/sleep").arg("30").spawn().expect("sleep");
    write_run_record(&h, "demo", "public", sleeper.id(), EXPOSE_SPEC);
    let rows = json_text(&call(&h, "gtunnel_list_tunnels", "{}"));
    let _ = sleeper.kill();
    let _ = sleeper.wait();
    let run = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "public")
        .expect("the public run");
    assert_eq!(run["mode"], "public", "{run}");
    assert!(run["local_port"].is_null(), "{run}");
    assert_eq!(run["health"], "unknown", "{run}");
}

const ACCESS_SPEC: &str = r#"{"mode":"access","target":{"kind":"instance","instance":"my-vm","zone":"europe-west1-b"},"remote_port":5432,"local_port":15999}"#;

const EXPOSE_SPEC: &str = r#"{"mode":"expose","local_target":"localhost:8080","domain":"example.com","hostname":"app.example.com","relay_port":9000,"private":false}"#;

/// When every fixture run started: now, once. `list` stops a run whose TTL has
/// passed, so a fixture that means "live" cannot be dated in 2023.
fn run_started() -> u64 {
    static STARTED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *STARTED.get_or_init(common::unix_now)
}

/// A run record as `gtunnel run` writes it, for a pid the test owns. No start
/// token, so liveness is judged by the pid alone, as for a record written
/// before the token existed.
fn write_run_record(h: &Harness, account: &str, name: &str, pid: u32, spec_json: &str) {
    common::write_run_record(
        h.dir.path(),
        account,
        name,
        pid,
        run_started(),
        Some(300),
        spec_json,
    );
}

/// Send one `tools/call` and return its `result`.
fn call(h: &Harness, tool: &str, args: &str) -> serde_json::Value {
    let req = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"{tool}","arguments":{args}}}}}"#
    );
    let (stdout, stderr, _) = h.run_mcp_pipe(&format!("{req}\n"));
    let f = frames(&stdout)
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("no reply; stderr: {stderr}"));
    f["result"].clone()
}

/// The text of a tool result, parsed as JSON.
fn json_text(result: &serde_json::Value) -> serde_json::Value {
    serde_json::from_str(result["content"][0]["text"].as_str().expect("text"))
        .unwrap_or_else(|e| panic!("not JSON ({e}): {result}"))
}

fn kind(result: &serde_json::Value) -> &serde_json::Value {
    &result["structuredContent"]["error"]["kind"]
}

// Login passes; any other call prints one line and stays up like a tunnel
const RUN_STUB: &str = r#"#!/bin/sh
case "$1 $2" in
  "auth print-access-token") echo stub-token; exit 0 ;;
esac
echo "Testing if tunnel connection works."
exec /bin/sleep 60
"#;

/// Launch `name` with gtunnel_run_tunnel and return its record as JSON. The
/// one-minute TTL is the backstop if a test dies before it stops the run. The
/// zone is named so the run starts gcloud without looking the instance up first.
fn launch_run(h: &Harness, name: &str) -> serde_json::Value {
    let result = call(
        h,
        "gtunnel_run_tunnel",
        &format!(
            r#"{{"name":"{name}","target":"my-vm:5432","zone":"europe-west1-b","ttl_minutes":1}}"#
        ),
    );
    assert_ne!(result["isError"], true, "{result}");
    let mut record = json_text(&result);
    // The tool answers with the run's description; the pid is in the record
    let file = h.dir.path().join(format!("config/run/demo-{name}.json"));
    let on_disk: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(file).expect("the record")).expect("json");
    record["pid"] = on_disk["pid"].clone();
    record
}

/// Poll the run's record until it is gone; false after 5s.
fn record_gone(h: &Harness, name: &str) -> bool {
    let path = h.dir.path().join(format!("config/run/demo-{name}.json"));
    for _ in 0..100 {
        if !path.exists() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    false
}

fn pid_alive(pid: u64) -> bool {
    alive(i32::try_from(pid).expect("a pid fits in i32"))
}

fn reap(mut child: std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn the_cli_stop_finds_a_live_run_and_its_record_goes() {
    let h = Harness::stubbed(RUN_STUB);
    let record = launch_run(&h, "clistop");
    let pid = record["pid"].as_u64().expect("a pid");
    let (stdout, stderr, ok) = h.run_text(&["stop", "clistop"]);
    assert!(ok, "stderr: {stderr}");
    assert!(stdout.contains("clistop stopped"), "{stdout}");
    assert!(record_gone(&h, "clistop"));
    assert!(!pid_alive(pid), "the run's process {pid} is still alive");
}

#[test]
fn a_persistent_tunnel_wins_over_a_run_of_the_same_name() {
    let h = Harness::new();
    let run = sleeper();
    write_run_record(&h, "demo", "db", run.id(), ACCESS_SPEC);
    let result = call(&h, "gtunnel_stop_tunnel", r#"{"name":"db"}"#);
    let still_alive = pid_alive(u64::from(run.id()));
    reap(run);
    assert_eq!(
        result["content"][0]["text"], "Stopped tunnel 'db'",
        "{result}"
    );
    assert!(still_alive, "the run was stopped in the tunnel's place");
}

#[test]
fn the_skill_flow_for_a_run_is_run_status_logs_stop() {
    let h = Harness::stubbed(RUN_STUB);
    let record = launch_run(&h, "flow");
    let port = record["local_port"].as_u64().expect("a port");

    // The stub's line reaches the run log a moment after the record
    let ask = r#"{"name":"flow","lines":10}"#;
    let mut logs = call(&h, "gtunnel_get_logs", ask);
    for _ in 0..100 {
        if logs["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("Testing if tunnel connection works.")
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        logs = call(&h, "gtunnel_get_logs", ask);
    }
    assert_ne!(logs["isError"], true, "{logs}");
    assert!(
        logs["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Testing if tunnel connection works."),
        "{logs}"
    );

    let s = json_text(&call(&h, "gtunnel_get_status", r#"{"name":"flow"}"#));
    assert_eq!(s["run"], true, "{s}");
    assert_eq!(s["status"], "running", "{s}");
    assert_eq!(s["local_port"], port, "{s}");
    assert_eq!(s["pid"], record["pid"], "{s}");
    assert!(s["expires_at"].as_u64().is_some(), "{s}");
    assert!(s.get("health").is_some(), "{s}");

    let stop = call(&h, "gtunnel_stop_tunnel", r#"{"name":"flow"}"#);
    assert_eq!(stop["content"][0]["text"], "Stopped run 'flow'", "{stop}");
    assert!(record_gone(&h, "flow"));
}

#[test]
fn status_and_logs_of_a_run_without_a_log_or_in_another_account() {
    let h = Harness::new();
    let (a, b, c) = (sleeper(), sleeper(), sleeper());
    write_run_record(&h, "demo", "term", a.id(), ACCESS_SPEC);
    write_run_record(&h, "other", "elsewhere", b.id(), ACCESS_SPEC);
    write_run_record(&h, "demo", "public", c.id(), EXPOSE_SPEC);

    let logs = call(&h, "gtunnel_get_logs", r#"{"name":"term"}"#);
    assert_eq!(logs["isError"], true, "{logs}");
    assert_eq!(kind(&logs), "not_found", "{logs}");
    assert!(
        logs["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("started from a terminal"),
        "{logs}"
    );

    let s = json_text(&call(&h, "gtunnel_get_status", r#"{"name":"term"}"#));
    assert_eq!(s["run"], true, "{s}");
    assert_eq!(s["local_port"], 15999, "{s}");
    assert_eq!(s["expires_at"], run_started() + 300, "{s}");
    assert!(s["probe_latency_ms"].is_null(), "{s}");
    assert_eq!(s["health"], "unhealthy", "{s}");
    assert!(s.get("restarts").is_none(), "{s}");

    let other = call(&h, "gtunnel_get_status", r#"{"name":"elsewhere"}"#);
    assert_eq!(kind(&other), "not_found", "{other}");

    let p = json_text(&call(&h, "gtunnel_get_status", r#"{"name":"public"}"#));
    assert!(p["local_port"].is_null(), "{p}");
    assert_eq!(p["health"], "unknown", "{p}");

    for child in [a, b, c] {
        reap(child);
    }
}

#[test]
fn a_stale_run_record_is_not_found_by_status_or_logs() {
    let h = Harness::new();
    let mut dead = sleeper();
    let pid = dead.id();
    dead.kill().unwrap();
    dead.wait().unwrap();
    write_run_record(&h, "demo", "ghost", pid, ACCESS_SPEC);
    for tool in ["gtunnel_get_status", "gtunnel_get_logs"] {
        let r = call(&h, tool, r#"{"name":"ghost"}"#);
        assert_eq!(r["isError"], true, "{tool}: {r}");
        assert_eq!(kind(&r), "not_found", "{tool}: {r}");
    }
}

#[test]
fn a_persistent_tunnel_wins_for_status_and_logs() {
    let h = Harness::new();
    let run = sleeper();
    write_run_record(&h, "demo", "db", run.id(), ACCESS_SPEC);
    let s = json_text(&call(&h, "gtunnel_get_status", r#"{"name":"db"}"#));
    reap(run);
    assert_eq!(s["run"], false, "{s}");
}

const LOGGED_OUT_STUB: &str = r#"#!/bin/sh
echo "ERROR: (gcloud.auth.print-access-token) No credential found" >&2
exit 1
"#;

// The run child is gtunnel itself: it fails at the login gate with exit 4,
// before any record, so the kind is deterministic
#[test]
fn a_failed_run_carries_the_childs_kind() {
    let h = Harness::stubbed(LOGGED_OUT_STUB);
    let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"gtunnel_run_tunnel","arguments":{"name":"r1","target":"my-vm:5432","zone":"europe-west1-b","ttl_minutes":1}}}"#;
    let asked = Instant::now();
    let (stdout, _, _) = h.run_mcp_pipe(&format!("{req}\n"));
    // An exit is noticed when it happens, never at the end of the launch limit
    assert!(asked.elapsed() < SOON, "took {:?}", asked.elapsed());
    let f = &frames(&stdout)[0];
    assert_eq!(f["result"]["isError"], true, "{f}");
    assert_eq!(
        f["result"]["structuredContent"]["error"]["kind"], "auth",
        "{f}"
    );
}

/// `RUN_STUB` with a login check that takes `secs`.
fn slow_login_stub(secs: u32) -> String {
    RUN_STUB.replace(
        "echo stub-token",
        &format!("/bin/sleep {secs}; echo stub-token"),
    )
}

/// A Compute API that finds `my-vm` in one zone, after `delay`.
async fn slow_compute(delay: Duration) -> MockServer {
    use wiremock::matchers::{method, path};
    let gcp = MockServer::start().await;
    wiremock::Mock::given(method("GET"))
        .and(path("/projects/example-dev-1a2b/aggregated/instances"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_delay(delay)
                .set_body_json(serde_json::json!({"items": {"zones/europe-west1-c": {
                    "instances": [{"name": "my-vm", "zone": "zones/europe-west1-c"}],
                }}})),
        )
        .mount(&gcp)
        .await;
    gcp
}

const NO_ZONE_RUN: &str = r#"{"name":"slow","target":"my-vm:5432","ttl_minutes":1}"#;

fn error_text(result: &serde_json::Value) -> &str {
    assert_eq!(result["isError"], true, "{result}");
    result["content"][0]["text"].as_str().expect("text")
}

#[test]
fn a_run_whose_login_check_takes_six_seconds_still_launches() {
    let h = Harness::stubbed(&slow_login_stub(6));
    launch_run(&h, "slow");
    let (_, stderr, ok) = h.run_text(&["stop", "slow"]);
    assert!(ok, "stderr: {stderr}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_whose_zone_lookup_takes_six_seconds_still_launches() {
    let gcp = slow_compute(Duration::from_secs(6)).await;
    let h = Harness::stubbed(RUN_STUB).with_gcp(&gcp);
    let result = call(&h, "gtunnel_run_tunnel", NO_ZONE_RUN);
    assert_ne!(result["isError"], true, "{result}");
    let target = json_text(&result)["target"].to_string();
    let (_, stderr, ok) = h.run_text(&["stop", "slow"]);
    assert!(ok, "stderr: {stderr}");
    // The looked-up zone, not the account's default
    assert!(target.contains("europe-west1-c"), "{target}");
}

#[test]
fn a_launch_that_times_out_on_the_login_says_so() {
    let h = Harness::stubbed(&slow_login_stub(20)).with_env("GTUNNEL_TEST_LAUNCH_MS", "4000");
    let result = call(&h, "gtunnel_run_tunnel", NO_ZONE_RUN);
    let text = error_text(&result);
    assert!(text.contains("did not come up within 4s"), "{text}");
    assert!(
        text.contains("Still checking the gcloud login for 'demo'"),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_launch_that_times_out_on_the_zone_lookup_says_so() {
    let gcp = slow_compute(Duration::from_secs(20)).await;
    let h = Harness::stubbed(RUN_STUB)
        .with_gcp(&gcp)
        .with_env("GTUNNEL_TEST_LAUNCH_MS", "4000");
    let result = call(&h, "gtunnel_run_tunnel", NO_ZONE_RUN);
    let text = error_text(&result);
    assert!(text.contains("did not come up within 4s"), "{text}");
    assert!(
        text.contains("Still looking up the zone of 'my-vm'"),
        "{text}"
    );
}

#[test]
fn a_run_name_that_is_already_live_is_a_usage_error() {
    let h = Harness::new();
    let mut sleeper = Command::new("/bin/sleep").arg("30").spawn().expect("sleep");
    write_run_record(&h, "demo", "scratch", sleeper.id(), ACCESS_SPEC);
    let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"gtunnel_run_tunnel","arguments":{"name":"scratch","target":"my-vm:5432","zone":"europe-west1-b","ttl_minutes":1}}}"#;
    let (stdout, _, _) = h.run_mcp_pipe(&format!("{req}\n"));
    let _ = sleeper.kill();
    let _ = sleeper.wait();
    let f = &frames(&stdout)[0];
    assert_eq!(f["result"]["isError"], true, "{f}");
    assert_eq!(
        f["result"]["structuredContent"]["error"]["kind"], "usage",
        "{f}"
    );
}

#[test]
fn an_unknown_account_or_tunnel_is_a_tool_error_with_not_found() {
    let h = Harness::new();
    let calls = [
        r#"{"name":"gtunnel_list_tunnels","arguments":{"account":"nope"}}"#,
        r#"{"name":"gtunnel_stop_tunnel","arguments":{"name":"db","account":"nope"}}"#,
        r#"{"name":"gtunnel_get_status","arguments":{"name":"db","account":"nope"}}"#,
        r#"{"name":"gtunnel_get_logs","arguments":{"name":"db","account":"nope"}}"#,
        r#"{"name":"gtunnel_run_tunnel","arguments":{"target":"my-vm:5432","ttl_minutes":1,"account":"nope"}}"#,
        r#"{"name":"gtunnel_doctor","arguments":{"account":"nope"}}"#,
        r#"{"name":"gtunnel_get_status","arguments":{"name":"nope"}}"#,
        r#"{"name":"gtunnel_get_logs","arguments":{"name":"nope"}}"#,
    ];
    let input: String = calls
        .iter()
        .enumerate()
        .map(|(i, p)| {
            format!(r#"{{"jsonrpc":"2.0","id":{i},"method":"tools/call","params":{p}}}"#) + "\n"
        })
        .collect();
    let (stdout, _, _) = h.run_mcp_pipe(&input);
    let frames = frames(&stdout);
    assert_eq!(frames.len(), calls.len(), "{stdout}");
    for f in &frames {
        assert!(f.get("error").is_none(), "{f}");
        assert_eq!(f["result"]["isError"], true, "{f}");
        assert_eq!(
            f["result"]["structuredContent"]["error"]["kind"], "not_found",
            "{f}"
        );
    }
}

#[test]
fn add_with_a_port_out_of_range_is_invalid_params_and_writes_nothing() {
    let h = Harness::new();
    let before = fs::read_to_string(h.dir.path().join("config/tunnels.toml")).unwrap();
    let mut input = String::new();
    for (id, port) in [(1, "70000"), (2, "0"), (3, "-1")] {
        input.push_str(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"gtunnel_add_tunnel","arguments":{{"name":"k9","target":"10.0.0.10:443","via":"bastion","local_port":{port}}}}}}}"#
        ));
        input.push('\n');
    }
    let (stdout, _, _) = h.run_mcp_pipe(&input);
    let frames = frames(&stdout);
    assert_eq!(frames.len(), 3, "{stdout}");
    for f in &frames {
        assert_eq!(f["error"]["code"], -32602, "{f}");
        assert!(
            f["error"]["message"]
                .as_str()
                .unwrap()
                .contains("between 1 and 65535"),
            "{f}"
        );
    }
    let after = fs::read_to_string(h.dir.path().join("config/tunnels.toml")).unwrap();
    assert_eq!(before, after);
}

#[test]
fn a_notification_gets_no_reply_and_the_session_goes_on() {
    let h = Harness::new();
    let input = concat!(
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1,"reason":"x"}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":1,"progress":1}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
        "\n",
    );
    let (stdout, stderr, ok) = h.run_mcp_pipe(input);
    assert!(ok, "stderr: {stderr}");
    let frames = frames(&stdout);
    assert_eq!(frames.len(), 1, "{stdout}");
    assert_eq!(frames[0]["id"], 2);
    assert!(frames[0].get("error").is_none(), "{stdout}");
}

#[test]
fn the_cli_logs_of_a_run_print_its_log_and_a_terminal_run_has_none() {
    let h = Harness::stubbed(RUN_STUB);
    launch_run(&h, "clilogs");
    let mut out = String::new();
    for _ in 0..100 {
        out = h.run_text(&["logs", "clilogs"]).0;
        if out.contains("Testing if tunnel connection works.") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let (_, stop_err, stopped) = h.run_text(&["stop", "clilogs"]);
    assert!(
        out.contains("Testing if tunnel connection works."),
        "{out}\n{stop_err}"
    );
    assert!(stopped, "{stop_err}");

    // A run started from a terminal prints there and leaves no file
    let term = sleeper();
    write_run_record(&h, "demo", "term", term.id(), ACCESS_SPEC);
    let (stdout, stderr, ok) = h.run_text(&["logs", "term"]);
    reap(term);
    assert!(!ok, "{stdout}");
    assert!(stderr.contains("started from a terminal"), "{stderr}");
}

// Rename and move share one core with the CLI; these pin the MCP door of it

fn tunnels_toml(h: &Harness) -> String {
    fs::read_to_string(h.dir.path().join("config/tunnels.toml")).unwrap()
}

fn result_text(result: &serde_json::Value) -> &str {
    result["content"][0]["text"].as_str().expect("text")
}

#[test]
fn rename_over_mcp_renames_the_record() {
    let h = Harness::new();
    let input = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"gtunnel_rename_tunnel","arguments":{"name":"db","new_name":"database"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"gtunnel_list_tunnels","arguments":{}}}"#,
        "\n",
    );
    let (stdout, stderr, ok) = h.run_mcp_pipe(input);
    assert!(ok, "stderr: {stderr}");
    let frames = frames(&stdout);
    assert_eq!(frames.len(), 2, "{stdout}");
    let renamed = &frames[0]["result"];
    assert_ne!(renamed["isError"], serde_json::json!(true), "{renamed}");
    assert_eq!(result_text(renamed), "Renamed db to database");
    let list = result_text(&frames[1]["result"]);
    assert!(list.contains("\"database\""), "{list}");
    assert!(!list.contains("\"db\""), "{list}");
}

#[test]
fn rename_to_an_existing_name_is_refused_and_changes_nothing() {
    let h = Harness::new();
    let both = format!(
        "{}\n{}",
        TUNNELS,
        TUNNELS
            .replace("name = \"db\"", "name = \"cache\"")
            .replace("15432", "15433")
    );
    fs::write(h.dir.path().join("config/tunnels.toml"), &both).unwrap();
    let before = tunnels_toml(&h);
    let result = call(
        &h,
        "gtunnel_rename_tunnel",
        r#"{"name":"db","new_name":"cache"}"#,
    );
    assert_eq!(result["isError"], serde_json::json!(true), "{result}");
    assert_eq!(kind(&result), "usage", "{result}");
    assert_eq!(tunnels_toml(&h), before);
}

#[test]
fn rename_of_an_unknown_tunnel_is_not_found() {
    let h = Harness::new();
    let result = call(
        &h,
        "gtunnel_rename_tunnel",
        r#"{"name":"nope","new_name":"other"}"#,
    );
    assert_eq!(result["isError"], serde_json::json!(true), "{result}");
    assert_eq!(kind(&result), "not_found", "{result}");
}

#[test]
fn move_to_an_unknown_account_is_not_found_before_anything_stops() {
    let h = Harness::new();
    let before = tunnels_toml(&h);
    let result = call(&h, "gtunnel_move_tunnel", r#"{"name":"db","to":"nowhere"}"#);
    assert_eq!(result["isError"], serde_json::json!(true), "{result}");
    assert_eq!(kind(&result), "not_found", "{result}");
    assert_eq!(tunnels_toml(&h), before);
}

#[test]
fn move_to_the_same_account_points_at_rename() {
    let h = Harness::new();
    let result = call(&h, "gtunnel_move_tunnel", r#"{"name":"db","to":"demo"}"#);
    assert_eq!(result["isError"], serde_json::json!(true), "{result}");
    assert!(
        result_text(&result).contains("use `gtunnel rename`"),
        "{result}"
    );
}

#[test]
fn move_to_a_logged_out_account_fails_with_auth_and_no_prompt() {
    let h = Harness::logged_out();
    let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"gtunnel_move_tunnel","arguments":{"name":"db","to":"other"}}}"#;
    let (stdout, stderr, _) = h.run_mcp_pipe(&format!("{req}\n"));
    let frames = frames(&stdout);
    assert_eq!(frames.len(), 1, "stdout: {stdout}; stderr: {stderr}");
    let result = &frames[0]["result"];
    assert_eq!(result["isError"], serde_json::json!(true), "{result}");
    assert_eq!(kind(result), "auth", "{result}");
}

#[test]
fn rename_with_a_non_string_new_name_is_invalid_params() {
    let h = Harness::new();
    let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"gtunnel_rename_tunnel","arguments":{"name":"db","new_name":5}}}"#;
    let (stdout, _, _) = h.run_mcp_pipe(&format!("{req}\n"));
    let frames = frames(&stdout);
    assert_eq!(frames[0]["error"]["code"], -32602, "{stdout}");
}

// The expose tool is private unless told otherwise; these pin its door

// A relay block with placeholder values: enough for the name check, which runs
// before any GCP call, to be reached
const RELAY_CONFIG: &str = r#"selected_account = "demo"

[[accounts]]
name = "demo"
gcloud_configuration = "work"
project = "example-dev-1a2b"
default_zone = "europe-west1-b"

[accounts.expose]
relay_instance = "gtunnel-relay"
relay_zone = "europe-west1-b"
network = "default"
default_domain = "example.com"

[[accounts.expose.domains]]
domain = "example.com"
managed_zone = "example-zone"
"#;

#[test]
fn expose_without_a_relay_is_refused_and_changes_nothing() {
    let h = Harness::new();
    let before = tunnels_toml(&h);
    let result = call(
        &h,
        "gtunnel_expose_tunnel",
        r#"{"name":"web","target":"3000"}"#,
    );
    assert_eq!(result["isError"], serde_json::json!(true), "{result}");
    assert!(
        result_text(&result).contains("gtunnel relay up"),
        "{result}"
    );
    assert_eq!(kind(&result), "usage", "{result}");
    assert_eq!(tunnels_toml(&h), before);
}

#[test]
fn expose_with_a_string_public_is_invalid_params() {
    let h = Harness::configured(STUB, RELAY_CONFIG);
    let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"gtunnel_expose_tunnel","arguments":{"name":"web","target":"3000","public":"true"}}}"#;
    let (stdout, _, _) = h.run_mcp_pipe(&format!("{req}\n"));
    let frames = frames(&stdout);
    assert_eq!(frames[0]["error"]["code"], -32602, "{stdout}");
}

#[test]
fn expose_of_an_existing_name_is_refused() {
    let h = Harness::configured(STUB, RELAY_CONFIG);
    let before = tunnels_toml(&h);
    let result = call(
        &h,
        "gtunnel_expose_tunnel",
        r#"{"name":"db","target":"3000"}"#,
    );
    assert_eq!(result["isError"], serde_json::json!(true), "{result}");
    assert!(result_text(&result).contains("already exists"), "{result}");
    assert_eq!(tunnels_toml(&h), before);
}

#[test]
fn expose_of_a_target_that_is_not_a_local_service_is_refused_and_changes_nothing() {
    for (target, message) in [
        ("169.254.169.254:80", "only a service on this machine"),
        ("localhost:0", "port 0 is not a service"),
    ] {
        let h = Harness::configured(STUB, RELAY_CONFIG);
        let before = tunnels_toml(&h);
        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "gtunnel_expose_tunnel",
                "arguments": {"name": "web", "target": target},
            },
        });
        let (stdout, _, _) = h.run_mcp_pipe(&format!("{req}\n"));
        let frames = frames(&stdout);
        assert_eq!(frames[0]["error"]["code"], -32602, "{target}: {stdout}");
        assert!(
            frames[0]["error"]["message"]
                .as_str()
                .unwrap_or_else(|| panic!("{target}: no error message: {stdout}"))
                .contains(message),
            "{target}: {stdout}"
        );
        assert_eq!(tunnels_toml(&h), before, "{target}");
    }
}

#[test]
fn expose_tool_says_public_in_its_description() {
    let tool = listed_tools()
        .into_iter()
        .find(|t| t["name"] == "gtunnel_expose_tunnel")
        .expect("the expose tool is listed");
    let description = tool["description"].as_str().unwrap();
    assert!(description.contains("public: true"), "{description}");
    assert!(description.contains("anyone"), "{description}");
    assert!(description.contains("Private by default"), "{description}");
}

const MODERN_META: &str = r#""_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}"#;

fn one_frame(h: &Harness, req: &str) -> serde_json::Value {
    let (stdout, stderr, ok) = h.run_mcp_pipe(&format!("{req}\n"));
    assert!(ok, "stderr: {stderr}");
    frames(&stdout).remove(0)
}

#[test]
fn server_discover_returns_versions_capabilities_and_identity() {
    let h = Harness::new();
    let req = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{{{MODERN_META}}}}}"#
    );
    let f = one_frame(&h, &req);
    let r = &f["result"];
    assert_eq!(r["resultType"], "complete");
    assert_eq!(r["supportedVersions"], serde_json::json!(["2026-07-28"]));
    assert!(r["capabilities"]["tools"].is_object());
    assert!(r["capabilities"]["resources"].is_object());
    let info = &r["_meta"]["io.modelcontextprotocol/serverInfo"];
    assert_eq!(info["name"], "gtunnel");
    assert_eq!(info["version"], env!("CARGO_PKG_VERSION"));
}

#[test]
fn a_modern_request_with_an_unknown_version_gets_32022_and_the_supported_list() {
    let h = Harness::new();
    let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2031-01-01","io.modelcontextprotocol/clientCapabilities":{}}}}"#;
    let f = one_frame(&h, req);
    assert_eq!(f["error"]["code"], -32022);
    assert_eq!(f["error"]["message"], "Unsupported protocol version");
    assert_eq!(
        f["error"]["data"],
        serde_json::json!({"supported":["2026-07-28"],"requested":"2031-01-01"})
    );
}

#[test]
fn a_modern_request_without_client_capabilities_is_invalid_params() {
    let h = Harness::new();
    let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}}"#;
    let f = one_frame(&h, req);
    assert_eq!(f["error"]["code"], -32602);
}

#[test]
fn a_modern_tools_list_and_tools_call_carry_result_type_complete() {
    let h = Harness::new();
    let list =
        format!(r#"{{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{{{MODERN_META}}}}}"#);
    let call = format!(
        r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"gtunnel_list_tunnels","arguments":{{}},{MODERN_META}}}}}"#
    );
    let (stdout, stderr, ok) = h.run_mcp_pipe(&format!("{list}\n{call}\n"));
    assert!(ok, "stderr: {stderr}");
    let f = frames(&stdout);
    for frame in &f {
        assert_eq!(frame["result"]["resultType"], "complete", "{frame}");
        assert_eq!(
            frame["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            "gtunnel"
        );
    }
    assert_eq!(f[0]["result"]["tools"].as_array().unwrap().len(), 14);
    assert!(f[1]["result"]["content"][0]["text"].is_string());
    assert!(f[1]["result"]["structuredContent"].is_object());
}

#[test]
fn a_modern_read_of_an_unknown_resource_is_invalid_params() {
    let h = Harness::new();
    let req = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"resources/read","params":{{"uri":"gtunnel://nope",{MODERN_META}}}}}"#
    );
    let f = one_frame(&h, &req);
    assert_eq!(f["error"]["code"], -32602);
}

#[test]
fn server_discover_without_modern_meta_is_invalid_params() {
    let h = Harness::new();
    let f = one_frame(&h, r#"{"jsonrpc":"2.0","id":1,"method":"server/discover"}"#);
    assert_eq!(f["error"]["code"], -32602);
}

#[test]
fn a_legacy_initialize_session_is_unchanged() {
    let h = Harness::new();
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#;
    let list = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;
    let (stdout, stderr, ok) = h.run_mcp_pipe(&format!("{init}\n{list}\n"));
    assert!(ok, "stderr: {stderr}");
    let f = frames(&stdout);
    assert_eq!(f[0]["result"]["protocolVersion"], "2025-11-25");
    for frame in &f {
        assert!(frame["result"].get("resultType").is_none(), "{frame}");
        assert!(frame["result"].get("_meta").is_none(), "{frame}");
    }
}

// `lines()` read a line that is not UTF-8 as the end of input, so the server
// answered the first ping and left for good with exit 0
#[test]
fn a_line_that_is_not_utf8_gets_a_parse_error_and_the_server_keeps_answering() {
    let h = Harness::new();
    let mut input = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n".to_vec();
    input.extend_from_slice(b"\xff\xfe not json\n");
    input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n");
    let (stdout, stderr, ok) = h.run_mcp_pipe_bytes(&input);
    let replies = frames(&stdout);
    assert_eq!(replies.len(), 3, "stdout: {stdout}\nstderr: {stderr}");
    assert_eq!(replies[0]["id"], 1);
    assert!(replies[0]["result"].is_object(), "{}", replies[0]);
    assert_eq!(replies[1]["error"]["code"], -32700, "{}", replies[1]);
    assert!(replies[1]["id"].is_null(), "{}", replies[1]);
    assert_eq!(replies[2]["id"], 2);
    assert!(replies[2]["result"].is_object(), "{}", replies[2]);
    assert!(ok, "end of input is a clean exit: {stderr}");
}

fn initialize_result(h: &Harness, version: &str) -> serde_json::Value {
    let req = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"{version}"}}}}"#
    );
    one_frame(h, &req)["result"].clone()
}

#[test]
fn initialize_carries_instructions_and_a_title_in_every_revision() {
    let h = Harness::new();
    for version in ["2024-11-05", "2025-06-18", "2025-11-25"] {
        let r = initialize_result(&h, version);
        let instructions = r["instructions"]
            .as_str()
            .expect("instructions is a string");
        assert!(!instructions.trim().is_empty(), "{version}");
        assert!(
            instructions.contains("gtunnel_run_tunnel"),
            "{instructions}"
        );
        assert_eq!(r["serverInfo"]["title"], "gtunnel", "{version}");
    }
}

#[test]
fn server_discover_carries_the_same_instructions_as_initialize() {
    let h = Harness::new();
    let req = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{{{MODERN_META}}}}}"#
    );
    let discovered = one_frame(&h, &req)["result"]["instructions"].clone();
    let initialized = initialize_result(&h, "2025-11-25")["instructions"].clone();
    assert!(discovered.as_str().is_some_and(|s| !s.trim().is_empty()));
    assert_eq!(discovered, initialized);
}

#[test]
fn icons_are_offered_only_to_a_client_that_knows_them() {
    let h = Harness::new();
    for version in ["2024-11-05", "2025-06-18"] {
        let r = initialize_result(&h, version);
        assert!(r["serverInfo"].get("icons").is_none(), "{version}: {r}");
    }
    let r = initialize_result(&h, "2025-11-25");
    let icons = r["serverInfo"]["icons"]
        .as_array()
        .expect("icons is an array");
    assert_eq!(icons.len(), 1);
    assert_eq!(icons[0]["mimeType"], "image/svg+xml");
    let src = icons[0]["src"].as_str().unwrap();
    assert!(src.starts_with("data:image/svg+xml;base64,"), "{src}");
}

// The four results the 2026-07-28 schema derives from `CacheableResult`, with
// the request that asks for each. `server/discover` has no legacy form.
fn modern_cacheable_requests() -> Vec<(&'static str, &'static str, String)> {
    let plain = |method: &str, params: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":{{{params}{MODERN_META}}}}}"#
        )
    };
    vec![
        (
            "server/discover",
            "DiscoverResult",
            plain("server/discover", ""),
        ),
        ("tools/list", "ListToolsResult", plain("tools/list", "")),
        (
            "resources/list",
            "ListResourcesResult",
            plain("resources/list", ""),
        ),
        (
            "resources/read",
            "ReadResourceResult",
            plain("resources/read", r#""uri":"gtunnel://tunnels","#),
        ),
        (
            "resources/templates/list",
            "ListResourceTemplatesResult",
            plain("resources/templates/list", ""),
        ),
    ]
}

#[test]
fn every_modern_cacheable_result_says_how_long_it_may_be_reused_and_by_whom() {
    let h = Harness::new();
    for (method, _, req) in modern_cacheable_requests() {
        let r = &one_frame(&h, &req)["result"];
        let ttl = r["ttlMs"]
            .as_u64()
            .unwrap_or_else(|| panic!("{method}: ttlMs is not a non-negative integer: {r}"));
        assert_eq!(r["cacheScope"], "private", "{method}: {r}");
        if method == "resources/read" {
            assert_eq!(ttl, 0, "{method} carries live state");
        } else {
            assert!(ttl > 0, "{method} is fixed for a binary");
        }
    }
}

#[test]
fn a_legacy_session_gets_no_cache_fields_on_the_same_methods() {
    let h = Harness::new();
    let mut input = String::from(
        r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
    );
    input.push('\n');
    for (i, (method, params)) in [
        ("tools/list", "{}"),
        ("resources/list", "{}"),
        ("resources/read", r#"{"uri":"gtunnel://tunnels"}"#),
    ]
    .iter()
    .enumerate()
    {
        input.push_str(&format!(
            r#"{{"jsonrpc":"2.0","id":{},"method":"{method}","params":{params}}}"#,
            i + 1
        ));
        input.push('\n');
    }
    let (stdout, stderr, ok) = h.run_mcp_pipe(&input);
    assert!(ok, "stderr: {stderr}");
    let all = frames(&stdout);
    assert_eq!(all.len(), 4, "{stdout}");
    for f in &all[1..] {
        assert!(f["result"].is_object(), "{f}");
        assert!(f["result"].get("ttlMs").is_none(), "{f}");
        assert!(f["result"].get("cacheScope").is_none(), "{f}");
    }
}

// One vendored subset per revision (see each file's `$comment`). 2025-06-18
// is draft-07 and keeps its definitions under `definitions`, the later two
// are 2020-12 and use `$defs`
fn schema_for_revision(revision: &str, def: &str) -> serde_json::Value {
    let path = format!(
        "{}/tests/fixtures/mcp-schema-{revision}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let fixture: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).expect("the vendored schema is present"))
            .expect("the vendored schema is JSON");
    let key = if fixture.get("$defs").is_some() {
        "$defs"
    } else {
        "definitions"
    };
    serde_json::json!({
        "$schema": fixture["$schema"],
        key: fixture[key],
        "$ref": format!("#/{key}/{def}"),
    })
}

fn assert_valid_in(revision: &str, def: &str, value: &serde_json::Value) {
    let validator =
        jsonschema::validator_for(&schema_for_revision(revision, def)).expect("a valid schema");
    let errors: Vec<String> = validator
        .iter_errors(value)
        .map(|e| format!("{} at {}", e, e.instance_path()))
        .collect();
    assert!(errors.is_empty(), "{revision} {def}: {errors:#?}\n{value}");
}

fn assert_valid(def: &str, result: &serde_json::Value) {
    assert_valid_in("2026-07-28", def, result);
}

#[test]
fn every_modern_cacheable_result_validates_against_the_2026_07_28_schema() {
    let h = Harness::new();
    for (_, def, req) in modern_cacheable_requests() {
        assert_valid(def, &one_frame(&h, &req)["result"]);
    }
    let accounts = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"resources/read","params":{{"uri":"gtunnel://accounts",{MODERN_META}}}}}"#
    );
    assert_valid("ReadResourceResult", &one_frame(&h, &accounts)["result"]);
}

const HEALTH_URI: &str = "gtunnel://tunnels/demo/db/health";

fn legacy_session(requests: &[&str]) -> String {
    let mut input = String::from(
        r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
    );
    input.push('\n');
    for r in requests {
        input.push_str(r);
        input.push('\n');
    }
    input
}

#[test]
fn templates_list_returns_the_health_template() {
    let h = Harness::new();
    let req = r#"{"jsonrpc":"2.0","id":1,"method":"resources/templates/list"}"#;
    let r = one_frame(&h, req);
    let result = &r["result"];
    assert_eq!(
        result["resourceTemplates"][0]["uriTemplate"], "gtunnel://tunnels/{account}/{name}/health",
        "{r}"
    );
    assert_eq!(
        result["resourceTemplates"][0]["mimeType"],
        "application/json"
    );
    assert_valid_in("2025-11-25", "ListResourceTemplatesResult", result);
    assert_valid_in("2025-06-18", "ListResourceTemplatesResult", result);
}

#[test]
fn reading_a_saved_tunnels_health_returns_its_status() {
    let h = Harness::new();
    let req = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"resources/read","params":{{"uri":"{HEALTH_URI}"}}}}"#
    );
    let r = one_frame(&h, &req);
    let contents = r["result"]["contents"].as_array().expect("contents");
    assert_eq!(contents.len(), 1, "{r}");
    assert_eq!(contents[0]["mimeType"], "application/json");
    assert_eq!(contents[0]["uri"], HEALTH_URI);
    let body: serde_json::Value =
        serde_json::from_str(contents[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["status"], "stopped", "{body}");
    assert_eq!(body["name"], "db", "{body}");
    assert_eq!(body["account"], "demo", "{body}");
    assert_eq!(body["health"], "stopped", "{body}");
    assert!(body.get("probe_latency_ms").is_some(), "{body}");
}

#[test]
fn reading_the_health_of_an_unknown_tunnel_is_invalid_params() {
    let h = Harness::new();
    for uri in [
        "gtunnel://tunnels/demo/ghost/health",
        "gtunnel://tunnels/nobody/db/health",
    ] {
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"resources/read","params":{{"uri":"{uri}"}}}}"#
        );
        let r = one_frame(&h, &req);
        assert_eq!(r["error"]["code"], -32602, "{r}");
        assert!(r["error"]["message"].as_str().unwrap().contains(uri), "{r}");
    }
}

#[test]
fn modern_templates_list_is_cacheable() {
    let h = Harness::new();
    let modern = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"resources/templates/list","params":{{{MODERN_META}}}}}"#
    );
    let r = &one_frame(&h, &modern)["result"];
    assert_eq!(r["resultType"], "complete", "{r}");
    assert!(r["ttlMs"].is_u64(), "{r}");
    assert_eq!(r["cacheScope"], "private", "{r}");
    assert_eq!(
        r["resourceTemplates"][0]["uriTemplate"],
        "gtunnel://tunnels/{account}/{name}/health"
    );

    let legacy =
        legacy_session(&[r#"{"jsonrpc":"2.0","id":1,"method":"resources/templates/list"}"#]);
    let (stdout, stderr, ok) = h.run_mcp_pipe(&legacy);
    assert!(ok, "stderr: {stderr}");
    let all = frames(&stdout);
    let r = &all[1]["result"];
    assert!(r["resourceTemplates"].is_array(), "{r}");
    assert!(
        r.get("ttlMs").is_none() && r.get("cacheScope").is_none(),
        "{r}"
    );
}

#[test]
fn a_client_response_line_is_no_longer_answered_invalid_request() {
    let h = Harness::new();
    let session = legacy_session(&[
        r#"{"jsonrpc":"2.0","id":"s-9","result":{}}"#,
        r#"{"jsonrpc":"2.0","id":"s-10","error":{"code":-32601,"message":"no"}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
    ]);
    let (stdout, stderr, ok) = h.run_mcp_pipe(&session);
    assert!(ok, "stderr: {stderr}");
    let all = frames(&stdout);
    let ids: Vec<_> = all.iter().map(|f| f["id"].clone()).collect();
    assert_eq!(ids, [serde_json::json!(0), serde_json::json!(1)], "{all:?}");
    assert!(all.iter().all(|f| f.get("error").is_none()), "{all:?}");
}

/// A running `gtunnel mcp` a test talks to line by line. Lines are read on a
/// thread into a channel, so no read blocks past the bound the test gives it.
/// Frames that arrive while a test waits for one reply are kept, in order, for
/// the next `next`, so a push is never lost to a request that raced it.
struct McpSession {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    backlog: std::collections::VecDeque<serde_json::Value>,
    init: serde_json::Value,
}

const SOON: Duration = Duration::from_secs(10);

impl McpSession {
    fn start(
        h: &Harness,
        version: &str,
        client_caps: serde_json::Value,
        envs: &[(&str, &str)],
    ) -> McpSession {
        let mut child = h
            .command(&["mcp"], envs)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn gtunnel mcp");
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                if tx.send(line).is_err() {
                    return;
                }
            }
        });
        let mut s = McpSession {
            child,
            stdin,
            lines,
            backlog: Default::default(),
            init: serde_json::Value::Null,
        };
        s.init = s.request(
            0,
            "initialize",
            serde_json::json!({
                "protocolVersion": version,
                "capabilities": client_caps,
                "clientInfo": {"name": "t", "version": "0"},
            }),
        );
        s.send(serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        s
    }

    fn send(&mut self, v: serde_json::Value) {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        writeln!(stdin, "{v}").expect("write to gtunnel mcp");
        stdin.flush().expect("flush");
    }

    /// The next frame from the server, or `None` when nothing arrives in time.
    fn next(&mut self, within: Duration) -> Option<serde_json::Value> {
        if let Some(v) = self.backlog.pop_front() {
            return Some(v);
        }
        let line = self.lines.recv_timeout(within).ok()?;
        Some(serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON ({e}): {line}")))
    }

    /// Send a request and return its response, keeping every other frame that
    /// arrives first.
    fn request(&mut self, id: u64, method: &str, params: serde_json::Value) -> serde_json::Value {
        self.send(
            serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        );
        let deadline = Instant::now() + SOON;
        let mut held = Vec::new();
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self
                .lines
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no response to {method}; held {held:?}"));
            let v: serde_json::Value = serde_json::from_str(&line).expect("JSON frame");
            if v["id"] == id && v.get("method").is_none() {
                self.backlog.extend(held);
                return v;
            }
            held.push(v);
        }
    }

    /// Close stdin, as a client that goes away does, and collect the exit. A
    /// server that does not end is killed so the test fails instead of hanging.
    fn close(mut self) -> Output {
        drop(self.stdin.take());
        let ended = common::poll(SOON, || self.child.try_wait().unwrap().is_some());
        if !ended {
            let _ = self.child.kill();
        }
        self.child.wait_with_output().expect("collect the exit")
    }
}

#[cfg(target_os = "macos")]
const SERVICE_MANAGER: (&str, &str) = (
    "launchctl",
    r#"#!/bin/sh
# `print` is the status read; the test makes the job "run" by creating $STUB_DIR/running
if [ "$1" = print ]; then
  if [ -f "$STUB_DIR/running" ]; then
    printf '\tstate = running\n\tpid = 4242\n'
    exit 0
  fi
  echo "Could not find service" >&2
  exit 113
fi
exit 0
"#,
);

#[cfg(not(target_os = "macos"))]
const SERVICE_MANAGER: (&str, &str) = (
    "systemctl",
    r#"#!/bin/sh
# `--user show` is the status read; the test makes the job "run" by creating $STUB_DIR/running
if [ "$2" = show ]; then
  if [ -f "$STUB_DIR/running" ]; then
    echo ActiveState=active
    echo MainPID=4242
  else
    echo ActiveState=inactive
  fi
fi
exit 0
"#,
);

impl Harness {
    /// The saved tunnel `db`, with a service manager whose answer the test
    /// flips by creating `stub/running`.
    fn with_service_manager() -> Harness {
        Harness::build(&[("gcloud", STUB), SERVICE_MANAGER], CONFIG, Some(TUNNELS))
            .with_env("GTUNNEL_NO_DISCOVERY", "1")
    }

    fn start_running(&self) {
        fs::write(self.root().join("stub/running"), "").unwrap();
    }
}

const FAST_POLL: &[(&str, &str)] = &[("GTUNNEL_TEST_MCP_POLL_MS", "50")];

fn subscribe(s: &mut McpSession, id: u64, uri: &str) -> serde_json::Value {
    s.request(id, "resources/subscribe", serde_json::json!({"uri": uri}))
}

fn is_update(frame: &serde_json::Value) -> bool {
    frame["method"] == "notifications/resources/updated"
}

fn assert_updated_for(frame: &serde_json::Value, uri: &str) {
    assert!(is_update(frame), "{frame}");
    assert_eq!(frame["params"]["uri"], uri, "{frame}");
    assert!(
        frame.get("id").is_none(),
        "a notification has no id: {frame}"
    );
    assert_valid_in("2025-11-25", "ResourceUpdatedNotification", frame);
    assert_valid_in("2025-06-18", "ResourceUpdatedNotification", frame);
}

#[test]
fn initialize_advertises_subscribe_and_discover_does_not() {
    let h = Harness::new();
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#;
    let caps = one_frame(&h, init)["result"]["capabilities"].clone();
    assert_eq!(caps["resources"]["subscribe"], true, "{caps}");
    assert_valid_in("2025-11-25", "ServerCapabilities", &caps);

    let discover = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{{{MODERN_META}}}}}"#
    );
    let caps = &one_frame(&h, &discover)["result"]["capabilities"];
    assert_eq!(caps["resources"]["subscribe"], false, "{caps}");
}

#[test]
fn subscribing_to_an_unknown_uri_is_invalid_params() {
    let h = Harness::new();
    let mut s = McpSession::start(&h, "2025-11-25", serde_json::json!({}), &[]);
    for uri in ["gtunnel://tunnels/demo/ghost/health", "gtunnel://nowhere"] {
        let r = subscribe(&mut s, 1, uri);
        assert_eq!(r["error"]["code"], -32602, "{r}");
        assert!(r["error"]["message"].as_str().unwrap().contains(uri), "{r}");
    }
    let r = s.request(2, "resources/subscribe", serde_json::json!({}));
    assert_eq!(r["error"]["code"], -32602, "{r}");
    assert!(s.close().status.success());
}

#[test]
fn a_modern_request_cannot_subscribe_or_unsubscribe() {
    let h = Harness::new();
    for method in ["resources/subscribe", "resources/unsubscribe"] {
        let req = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":{{"uri":"{HEALTH_URI}",{MODERN_META}}}}}"#
        );
        let r = one_frame(&h, &req);
        assert_eq!(r["error"]["code"], -32601, "{r}");
    }
}

#[test]
fn subscribing_answers_an_empty_result() {
    let h = Harness::new();
    let mut s = McpSession::start(&h, "2025-11-25", serde_json::json!({}), &[]);
    let r = subscribe(&mut s, 1, HEALTH_URI);
    assert_eq!(r["result"], serde_json::json!({}), "{r}");
    let r = s.request(
        2,
        "resources/unsubscribe",
        serde_json::json!({"uri": HEALTH_URI}),
    );
    assert_eq!(r["result"], serde_json::json!({}), "{r}");
    assert!(s.close().status.success());
}

#[test]
fn a_health_change_is_pushed_once() {
    let h = Harness::with_service_manager();
    let mut s = McpSession::start(&h, "2025-11-25", serde_json::json!({}), FAST_POLL);
    subscribe(&mut s, 1, HEALTH_URI);
    // The first read is the baseline: nothing is sent for it
    assert!(s.next(Duration::from_millis(400)).is_none());

    h.start_running();
    let frame = s.next(Duration::from_secs(3)).expect("an update");
    assert_updated_for(&frame, HEALTH_URI);
    assert!(
        s.next(Duration::from_millis(300)).is_none(),
        "a state that did not change again is not news"
    );
    assert!(s.close().status.success());
}

#[test]
fn an_unsubscribed_uri_stays_quiet() {
    let h = Harness::with_service_manager();
    let mut s = McpSession::start(&h, "2025-11-25", serde_json::json!({}), FAST_POLL);
    subscribe(&mut s, 1, HEALTH_URI);
    s.request(
        2,
        "resources/unsubscribe",
        serde_json::json!({"uri": HEALTH_URI}),
    );
    h.start_running();
    assert!(s.next(Duration::from_millis(500)).is_none());
    assert!(s.close().status.success());
}

#[test]
fn deleting_a_subscribed_tunnel_says_so_once() {
    let h = Harness::with_service_manager();
    let mut s = McpSession::start(&h, "2025-11-25", serde_json::json!({}), FAST_POLL);
    subscribe(&mut s, 1, HEALTH_URI);
    let r = s.request(
        2,
        "tools/call",
        serde_json::json!({"name": "gtunnel_delete_tunnel", "arguments": {"name": "db"}}),
    );
    assert!(r["result"]["isError"] != true, "{r}");

    let frame = s.next(Duration::from_secs(3)).expect("an update");
    assert_updated_for(&frame, HEALTH_URI);
    assert!(
        s.next(Duration::from_millis(300)).is_none(),
        "a deleted tunnel leaves the set after one update"
    );
    let r = s.request(3, "resources/read", serde_json::json!({"uri": HEALTH_URI}));
    assert_eq!(r["error"]["code"], -32602, "{r}");
    assert!(s.close().status.success());
}

#[test]
fn a_2024_client_can_subscribe_too() {
    let h = Harness::with_service_manager();
    let mut s = McpSession::start(&h, "2024-11-05", serde_json::json!({}), FAST_POLL);
    assert_eq!(
        s.init["result"]["capabilities"]["resources"]["subscribe"],
        true
    );
    subscribe(&mut s, 1, HEALTH_URI);
    h.start_running();
    let frame = s.next(Duration::from_secs(3)).expect("an update");
    assert!(is_update(&frame), "{frame}");
    assert_eq!(frame["params"]["uri"], HEALTH_URI);
    assert!(s.close().status.success());
}

#[test]
fn a_session_with_a_subscription_ends_when_stdin_closes() {
    let h = Harness::with_service_manager();
    // A long interval: the watcher is asleep when stdin closes, so only the
    // close can end it
    let mut s = McpSession::start(
        &h,
        "2025-11-25",
        serde_json::json!({}),
        &[("GTUNNEL_TEST_MCP_POLL_MS", "60000")],
    );
    subscribe(&mut s, 1, HEALTH_URI);
    let started = Instant::now();
    let out = s.close();
    assert!(out.status.success(), "{:?}", out.status);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );
}

// Confirming a public expose. The GCP endpoint is a wiremock server with no
// routes: it answers every call 404, so "the server was never called" is
// provable (no recorded request) and "the expose went ahead" is too (it was
// called, and failed there, not at the confirmation).

use wiremock::MockServer;

fn relay_harness(gcp: &MockServer) -> Harness {
    // Logged in, so a call that is not stopped gets as far as the API
    Harness::build(
        &[("gcloud", common::LOGGED_IN_STUB)],
        RELAY_CONFIG,
        Some(TUNNELS),
    )
    .with_env("GTUNNEL_NO_DISCOVERY", "1")
    .with_gcp(gcp)
}

const EXPOSE_CALL_ID: u64 = 5;

fn send_expose(s: &mut McpSession, public: bool) {
    s.send(serde_json::json!({
        "jsonrpc": "2.0",
        "id": EXPOSE_CALL_ID,
        "method": "tools/call",
        "params": {
            "name": "gtunnel_expose_tunnel",
            "arguments": {"name": "web", "target": "3000", "public": public},
        },
    }));
}

/// The next frame, which must be the confirmation request.
fn the_question(s: &mut McpSession) -> serde_json::Value {
    let ask = s.next(SOON).expect("an elicitation/create request");
    assert_eq!(ask["method"], "elicitation/create", "{ask}");
    assert!(ask["id"].is_string(), "{ask}");
    ask
}

fn answer(s: &mut McpSession, ask: &serde_json::Value, result: serde_json::Value) {
    s.send(serde_json::json!({"jsonrpc": "2.0", "id": ask["id"], "result": result}));
}

/// The tool call's response, skipping nothing it should not: a frame that is
/// not the response is a failure, since no push is expected after the question.
fn the_expose_response(s: &mut McpSession) -> serde_json::Value {
    let frame = s.next(SOON).expect("the tool response");
    assert!(frame.get("method").is_none(), "{frame}");
    assert_eq!(frame["id"], EXPOSE_CALL_ID, "{frame}");
    frame
}

async fn requests_to(gcp: &MockServer) -> usize {
    gcp.received_requests().await.unwrap_or_default().len()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_public_expose_asks_before_it_creates() {
    let gcp = MockServer::start().await;
    let h = relay_harness(&gcp);
    let before = tunnels_toml(&h);
    let mut s = McpSession::start(
        &h,
        "2025-11-25",
        serde_json::json!({"elicitation": {}}),
        &[],
    );
    send_expose(&mut s, true);

    let ask = the_question(&mut s);
    assert_eq!(
        ask["params"]["message"],
        "Expose web publicly at https://web.example.com? Anyone on the internet can reach it.",
        "{ask}"
    );
    assert!(ask["params"].get("mode").is_none(), "{ask}");
    // The whole line, as a client of either revision would validate it
    assert_valid_in("2025-06-18", "ElicitRequest", &ask);
    assert_valid_in("2025-11-25", "ElicitRequest", &ask);
    assert_eq!(tunnels_toml(&h), before, "nothing is saved before the yes");
    assert_eq!(
        requests_to(&gcp).await,
        0,
        "nothing is built before the yes"
    );

    answer(
        &mut s,
        &ask,
        serde_json::json!({"action": "accept", "content": {"confirm": true}}),
    );
    let response = the_expose_response(&mut s);
    // The empty GCP stand-in fails the build, which is the proof the yes
    // let the expose proceed: the refusal text never appears
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!text.contains("Not exposed"), "{response}");
    assert!(requests_to(&gcp).await > 0, "{response}");
    assert!(s.close().status.success());
}

#[tokio::test(flavor = "multi_thread")]
async fn declining_creates_nothing() {
    let gcp = MockServer::start().await;
    let h = relay_harness(&gcp);
    let before = tunnels_toml(&h);
    let mut s = McpSession::start(
        &h,
        "2025-11-25",
        serde_json::json!({"elicitation": {}}),
        &[],
    );
    send_expose(&mut s, true);
    let ask = the_question(&mut s);
    answer(&mut s, &ask, serde_json::json!({"action": "decline"}));

    let response = the_expose_response(&mut s);
    let result = &response["result"];
    assert_eq!(result["isError"], true, "{response}");
    assert_eq!(
        result["content"][0]["text"],
        "Not exposed: the person declined. Nothing was created."
    );
    assert_eq!(kind(result), "usage", "{response}");
    assert_valid_in("2025-11-25", "CallToolResult", result);
    assert_eq!(tunnels_toml(&h), before);
    assert_eq!(requests_to(&gcp).await, 0);
    assert!(s.close().status.success());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_error_answer_to_the_question_creates_nothing() {
    let gcp = MockServer::start().await;
    let h = relay_harness(&gcp);
    let before = tunnels_toml(&h);
    let mut s = McpSession::start(
        &h,
        "2025-11-25",
        serde_json::json!({"elicitation": {}}),
        &[],
    );
    send_expose(&mut s, true);
    let ask = the_question(&mut s);
    s.send(serde_json::json!({
        "jsonrpc": "2.0",
        "id": ask["id"],
        "error": {"code": -32601, "message": "no elicitation here"},
    }));
    let response = the_expose_response(&mut s);
    assert_eq!(
        response["result"]["content"][0]["text"],
        "Not exposed: the client answered with an error. Nothing was created."
    );
    assert_eq!(tunnels_toml(&h), before);
    assert_eq!(requests_to(&gcp).await, 0);
    assert!(s.close().status.success());
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_stdin_while_asked_is_a_cancel() {
    let gcp = MockServer::start().await;
    let h = relay_harness(&gcp);
    let before = tunnels_toml(&h);
    let mut s = McpSession::start(
        &h,
        "2025-11-25",
        serde_json::json!({"elicitation": {}}),
        &[],
    );
    send_expose(&mut s, true);
    the_question(&mut s);

    let started = Instant::now();
    // `close` kills a server still running after SOON, which fails the status
    let out = s.close();
    assert!(out.status.success(), "{:?}", out.status);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );
    assert_eq!(tunnels_toml(&h), before);
    assert_eq!(requests_to(&gcp).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_ping_is_answered_while_an_elicitation_waits() {
    let gcp = MockServer::start().await;
    let h = relay_harness(&gcp);
    let mut s = McpSession::start(
        &h,
        "2025-11-25",
        serde_json::json!({"elicitation": {}}),
        &[],
    );
    send_expose(&mut s, true);
    let ask = the_question(&mut s);

    // The question is still unanswered: this response must not wait for it
    let pong = s.request(7, "ping", serde_json::json!({}));
    assert_eq!(pong["result"], serde_json::json!({}), "{pong}");

    answer(&mut s, &ask, serde_json::json!({"action": "cancel"}));
    let response = the_expose_response(&mut s);
    assert_eq!(
        response["result"]["content"][0]["text"],
        "Not exposed: the person cancelled. Nothing was created."
    );
    assert!(s.close().status.success());
}

// A call that is not asked goes straight to the build, which the empty GCP
// stand-in fails: the proof is that the response is the first frame
async fn is_never_asked(version: &str, caps: serde_json::Value, public: bool) {
    let gcp = MockServer::start().await;
    let h = relay_harness(&gcp);
    let mut s = McpSession::start(&h, version, caps, &[]);
    send_expose(&mut s, public);
    let response = the_expose_response(&mut s);
    let text = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!text.contains("Not exposed"), "{response}");
    assert!(s.close().status.success());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_private_expose_never_asks() {
    is_never_asked("2025-11-25", serde_json::json!({"elicitation": {}}), false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_2024_client_is_never_asked() {
    is_never_asked("2024-11-05", serde_json::json!({"elicitation": {}}), true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_url_only_client_is_never_asked() {
    is_never_asked(
        "2025-11-25",
        serde_json::json!({"elicitation": {"url": {}}}),
        true,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_modern_request_is_not_sent_an_elicitation_request() {
    let gcp = MockServer::start().await;
    let h = relay_harness(&gcp);
    // Stateless: the capability rides on the request, and the question is the
    // `input_required` result, not `elicitation/create`
    let req = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"gtunnel_expose_tunnel","arguments":{"name":"web","target":"3000","public":true},"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{"elicitation":{"form":{}}}}}}"#;
    let (stdout, stderr, ok) = h.run_mcp_pipe(&format!("{req}\n"));
    assert!(ok, "stderr: {stderr}");
    let all = frames(&stdout);
    assert!(
        all.iter().all(|f| f["method"] != "elicitation/create"),
        "{all:?}"
    );
    assert_eq!(all.len(), 1, "{all:?}");
}

// Confirming a public expose on 2026-07-28. There is no connection to ask on,
// so the question is a result and the answer is the retry's `inputResponses`.

mod modern_public {
    use super::*;

    fn line(caps: serde_json::Value, responses: Option<serde_json::Value>) -> String {
        let mut params = serde_json::json!({
            "name": "gtunnel_expose_tunnel",
            "arguments": {"name": "web", "target": "3000", "public": true},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": caps,
            },
        });
        if let Some(r) = responses {
            params["inputResponses"] = r;
        }
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params})
            .to_string()
    }

    fn form() -> serde_json::Value {
        serde_json::json!({"elicitation": {"form": {}}})
    }

    fn accepted() -> serde_json::Value {
        serde_json::json!({"confirm_public": {"action": "accept", "content": {"confirm": true}}})
    }

    async fn relay(working: bool) -> (MockServer, Harness) {
        let gcp = MockServer::start().await;
        if working {
            mount_a_working_relay(&gcp).await;
        }
        let h = Harness::build(
            &[("gcloud", common::LOGGED_IN_STUB), SERVICE_MANAGER],
            RELAY_CONFIG,
            Some(TUNNELS),
        )
        .with_env("GTUNNEL_NO_DISCOVERY", "1")
        .with_gcp(&gcp);
        (gcp, h)
    }

    fn only_frame(h: &Harness, req: String) -> serde_json::Value {
        let (stdout, stderr, ok) = h.run_mcp_pipe(&format!("{req}\n"));
        assert!(ok, "stderr: {stderr}");
        let mut all = frames(&stdout);
        assert_eq!(all.len(), 1, "{all:?}");
        let frame = all.remove(0);
        assert!(frame.get("method").is_none(), "{frame}");
        frame
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_modern_public_expose_returns_input_required() {
        let (gcp, h) = relay(false).await;
        let before = tunnels_toml(&h);
        let frame = only_frame(&h, line(form(), None));
        let result = &frame["result"];
        assert_eq!(result["resultType"], "input_required", "{frame}");
        let ask = &result["inputRequests"]["confirm_public"];
        assert_eq!(ask["method"], "elicitation/create", "{frame}");
        assert_eq!(
            ask["params"]["message"],
            "Expose web publicly at https://web.example.com? Anyone on the internet can reach it."
        );
        assert!(ask["params"].get("mode").is_none(), "{frame}");
        assert!(result.get("requestState").is_none(), "{frame}");
        // A tools/call is not a CacheableResult
        assert!(result.get("ttlMs").is_none(), "{frame}");
        assert_valid_in("2026-07-28", "InputRequiredResult", result);
        assert_valid_in("2026-07-28", "InputRequest", ask);
        assert_valid_in("2026-07-28", "ElicitRequest", ask);
        assert_eq!(tunnels_toml(&h), before, "nothing is saved before the yes");
        assert_eq!(requests_to(&gcp).await, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_retry_with_an_accepted_answer_exposes() {
        let (gcp, h) = relay(true).await;
        let frame = only_frame(&h, line(form(), Some(accepted())));
        let result = &frame["result"];
        assert_eq!(result["resultType"], "complete", "{frame}");
        assert_ne!(result["isError"], true, "{frame}");
        assert_valid_in("2026-07-28", "CallToolResult", result);
        assert!(requests_to(&gcp).await > 0);
        assert!(tunnels_toml(&h).contains("web"), "{}", tunnels_toml(&h));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_retry_with_a_decline_creates_nothing() {
        let (gcp, h) = relay(false).await;
        let before = tunnels_toml(&h);
        let answer = serde_json::json!({"confirm_public": {"action": "decline"}});
        let frame = only_frame(&h, line(form(), Some(answer)));
        let result = &frame["result"];
        assert_eq!(result["resultType"], "complete", "{frame}");
        assert_eq!(result["isError"], true, "{frame}");
        assert_eq!(
            result["content"][0]["text"],
            "Not exposed: the person declined. Nothing was created."
        );
        assert_eq!(kind(result), "usage", "{frame}");
        assert_valid_in("2026-07-28", "CallToolResult", result);
        assert_eq!(tunnels_toml(&h), before);
        assert_eq!(requests_to(&gcp).await, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_modern_client_without_the_capability_is_not_asked() {
        let (gcp, h) = relay(false).await;
        let frame = only_frame(&h, line(serde_json::json!({}), None));
        assert_eq!(frame["result"]["resultType"], "complete", "{frame}");
        assert!(frame["result"].get("inputRequests").is_none(), "{frame}");
        // The empty GCP stand-in fails the build: the expose ran
        assert!(requests_to(&gcp).await > 0, "{frame}");
    }

    // Review Focus 5. Nothing signs the first round, so an answer nobody asked
    // for is as good as one that was: it comes from the client that holds the
    // person, which is the only party that could have given it.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unasked_answer_on_the_first_call_is_honoured() {
        let (gcp, h) = relay(true).await;
        let frame = only_frame(&h, line(form(), Some(accepted())));
        assert_eq!(frame["result"]["resultType"], "complete", "{frame}");
        assert!(frame["result"].get("inputRequests").is_none(), "{frame}");
        assert!(requests_to(&gcp).await > 0);
    }
}

// Progress while a tool works. The opt-in is a `progressToken` on the call;
// without a usable one the single response line is all there is.

fn tool_call_line(
    id: u64,
    tool: &str,
    args: serde_json::Value,
    meta: Option<serde_json::Value>,
) -> String {
    let mut params = serde_json::json!({"name": tool, "arguments": args});
    if let Some(meta) = meta {
        params["_meta"] = meta;
    }
    serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params})
        .to_string()
}

fn is_progress(frame: &serde_json::Value) -> bool {
    frame["method"] == "notifications/progress"
}

/// The frames of a run launched over the pipe, with the run stopped after so no
/// test leaves a process for its one-minute TTL.
fn run_over_pipe(name: &str, meta: Option<serde_json::Value>) -> Vec<serde_json::Value> {
    let h = Harness::stubbed(RUN_STUB);
    let args = serde_json::json!({"name": name, "target": "my-vm:5432", "zone": "europe-west1-b", "ttl_minutes": 1});
    let line = tool_call_line(1, "gtunnel_run_tunnel", args, meta);
    let (stdout, stderr, ok) = h.run_mcp_pipe(&format!("{line}\n"));
    assert!(ok, "stderr: {stderr}");
    let out = frames(&stdout);
    let (_, stderr, ok) = h.run_text(&["stop", name]);
    assert!(ok, "stderr: {stderr}");
    out
}

#[test]
fn run_tunnel_reports_progress_before_its_result() {
    let out = run_over_pipe("prog", Some(serde_json::json!({"progressToken": "p1"})));
    assert_eq!(out.len(), 3, "{out:?}");
    let (last, pushes) = out.split_last().expect("frames");
    assert_eq!(last["id"], 1, "the response comes last: {out:?}");
    assert_ne!(last["result"]["isError"], true, "{last}");
    let climb: Vec<_> = pushes
        .iter()
        .map(|f| f["params"]["progress"].clone())
        .collect();
    assert_eq!(climb, vec![serde_json::json!(1), serde_json::json!(2)]);
    for f in pushes {
        assert!(is_progress(f), "{f}");
        assert_eq!(f["params"]["progressToken"], "p1");
        assert_eq!(f["params"]["total"], 2);
        assert!(f.get("id").is_none(), "{f}");
        assert_valid_in("2025-11-25", "ProgressNotification", f);
        assert_valid_in("2025-06-18", "ProgressNotification", f);
    }
    // The pipe never initialised, so no version is known and `message` is
    // left out; the stage names are asserted on a negotiated session below
    assert!(pushes.iter().all(|f| f["params"].get("message").is_none()));
}

#[test]
fn a_call_without_a_token_sends_only_its_result() {
    let out = run_over_pipe("notoken", None);
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(out[0]["id"], 1);
}

#[test]
fn a_null_token_is_ignored() {
    let out = run_over_pipe("nulltok", Some(serde_json::json!({"progressToken": null})));
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(out[0]["id"], 1);
}

#[test]
fn an_object_token_is_ignored() {
    let out = run_over_pipe("objtok", Some(serde_json::json!({"progressToken": {}})));
    assert_eq!(out.len(), 1, "{out:?}");
    assert_ne!(out[0]["result"]["isError"], true, "{out:?}");
}

#[test]
fn a_modern_call_gets_progress_that_validates_in_its_revision() {
    let meta = serde_json::json!({
        "progressToken": 3,
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    let out = run_over_pipe("modprog", Some(meta));
    assert_eq!(out.len(), 3, "{out:?}");
    for f in &out[..2] {
        assert!(is_progress(f), "{f}");
        assert_eq!(f["params"]["progressToken"], 3);
        assert!(f["params"]["message"].is_string(), "{f}");
        assert_valid_in("2026-07-28", "ProgressNotification", f);
    }
    assert_eq!(out[2]["id"], 1);
}

#[test]
fn a_2024_session_is_sent_progress_without_a_message() {
    let h = Harness::stubbed(RUN_STUB);
    let mut s = McpSession::start(&h, "2024-11-05", serde_json::json!({}), &[]);
    let args = serde_json::json!({"name": "old", "target": "my-vm:5432", "zone": "europe-west1-b", "ttl_minutes": 1});
    s.send(
        serde_json::from_str(&tool_call_line(
            9,
            "gtunnel_run_tunnel",
            args,
            Some(serde_json::json!({"progressToken": "p"})),
        ))
        .unwrap(),
    );
    let mut pushes = Vec::new();
    loop {
        let f = s.next(SOON).expect("a frame");
        if is_progress(&f) {
            pushes.push(f);
        } else {
            assert_eq!(f["id"], 9, "{f}");
            break;
        }
    }
    assert_eq!(pushes.len(), 2);
    for f in &pushes {
        assert!(f["params"].get("message").is_none(), "{f}");
    }
    assert!(s.close().status.success());
    let (_, stderr, ok) = h.run_text(&["stop", "old"]);
    assert!(ok, "stderr: {stderr}");
}

/// A relay whose GCP side answers every call a private expose makes, so the
/// whole of `expose_tunnel` runs: a catch-all mock per verb, shaped like
/// `src/expose/routes.rs`'s own.
async fn mount_a_working_relay(gcp: &MockServer) {
    mount_a_slow_relay(gcp, Duration::ZERO).await;
}

/// [`mount_a_working_relay`] with every write held for `delay`, so a client
/// can leave while the build is between stages.
async fn mount_a_slow_relay(gcp: &MockServer, delay: Duration) {
    use wiremock::matchers::{method, path_regex};
    use wiremock::{Mock, ResponseTemplate};
    let ok = |body: serde_json::Value| ResponseTemplate::new(200).set_body_json(body);
    let done = serde_json::json!({"name": "op-1", "status": "DONE"});
    for (verb, re, body) in [
        (
            "GET",
            r".*/urlMaps/.*",
            serde_json::json!({
                "name": "m", "fingerprint": "fp", "hostRules": [], "pathMatchers": [],
                "defaultService": "projects/p/global/backendServices/d"
            }),
        ),
        (
            "GET",
            r".*/instanceGroups/.*",
            serde_json::json!({"name": "ig", "fingerprint": "fp", "namedPorts": []}),
        ),
        (
            "GET",
            r".*/addresses/.*",
            serde_json::json!({"name": "ip", "address": "203.0.113.7"}),
        ),
        ("GET", r".*/rrsets.*", serde_json::json!({"rrsets": []})),
    ] {
        Mock::given(method(verb))
            .and(path_regex(re))
            .respond_with(ok(body))
            .mount(gcp)
            .await;
    }
    for verb in ["POST", "PUT", "PATCH"] {
        Mock::given(method(verb))
            .respond_with(ok(done.clone()).set_delay(delay))
            .mount(gcp)
            .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn expose_reports_each_stage() {
    let gcp = MockServer::start().await;
    mount_a_working_relay(&gcp).await;
    let h = Harness::build(
        &[("gcloud", common::LOGGED_IN_STUB), SERVICE_MANAGER],
        RELAY_CONFIG,
        Some(TUNNELS),
    )
    .with_env("GTUNNEL_NO_DISCOVERY", "1")
    .with_gcp(&gcp);
    let mut s = McpSession::start(&h, "2025-11-25", serde_json::json!({}), &[]);
    s.send(
        serde_json::from_str(&tool_call_line(
            EXPOSE_CALL_ID,
            "gtunnel_expose_tunnel",
            serde_json::json!({"name": "web", "target": "3000"}),
            Some(serde_json::json!({"progressToken": 9})),
        ))
        .unwrap(),
    );
    let mut pushes = Vec::new();
    let response = loop {
        let f = s.next(SOON).expect("a frame");
        if is_progress(&f) {
            pushes.push(f);
        } else {
            break f;
        }
    };
    assert_eq!(response["id"], EXPOSE_CALL_ID, "{response}");
    assert_ne!(response["result"]["isError"], true, "{response}");
    let steps: Vec<(i64, &str)> = pushes
        .iter()
        .map(|f| {
            (
                f["params"]["progress"].as_i64().unwrap(),
                f["params"]["message"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        steps,
        vec![
            (1, "reserving the address"),
            (2, "adding the route"),
            (3, "installing the service"),
            (4, "checking the certificate"),
        ]
    );
    for f in &pushes {
        assert_eq!(f["params"]["progressToken"], 9);
        assert_eq!(f["params"]["total"], 4);
        assert_valid_in("2025-11-25", "ProgressNotification", f);
    }
    // Nothing follows the response
    assert!(s.next(Duration::from_millis(300)).is_none());
    assert!(s.close().status.success());
}

/// The responses to `calls` pairs of an expose then a ping, sent back to back
/// without waiting, as the ids they arrive in.
fn ids_of_expose_ping_pairs(s: &mut McpSession, calls: u64, public: bool) -> Vec<u64> {
    for i in 0..calls {
        s.send(serde_json::json!({
            "jsonrpc": "2.0", "id": 100 + i, "method": "tools/call",
            "params": {
                "name": "gtunnel_expose_tunnel",
                "arguments": {"name": "web", "target": "3000", "public": public},
            },
        }));
        s.send(serde_json::json!({"jsonrpc": "2.0", "id": 200 + i, "method": "ping"}));
    }
    (0..calls * 2)
        .map(|_| s.next(SOON).expect("a response")["id"].as_u64().unwrap())
        .collect()
}

fn in_send_order(calls: u64) -> Vec<u64> {
    (0..calls).flat_map(|i| [100 + i, 200 + i]).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_without_elicitation_gets_its_responses_in_the_order_it_asked() {
    let gcp = MockServer::start().await;
    let h = relay_harness(&gcp);
    let mut s = McpSession::start(&h, "2025-11-25", serde_json::json!({}), &[]);
    assert_eq!(
        ids_of_expose_ping_pairs(&mut s, 20, false),
        in_send_order(20)
    );
    assert!(s.close().status.success());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_private_expose_by_a_client_that_can_elicit_keeps_its_place_in_the_queue() {
    let gcp = MockServer::start().await;
    let h = relay_harness(&gcp);
    let mut s = McpSession::start(
        &h,
        "2025-11-25",
        serde_json::json!({"elicitation": {}}),
        &[],
    );
    assert_eq!(
        ids_of_expose_ping_pairs(&mut s, 20, false),
        in_send_order(20)
    );
    assert!(s.close().status.success());
}

/// A client that reads one progress line and then closes its end of stdout
/// must not cut the call short: the build ends committed, with no reservation
/// left for `doctor` to clear.
#[tokio::test(flavor = "multi_thread")]
async fn an_expose_finishes_when_the_client_stops_reading_mid_call() {
    use std::io::{BufRead, BufReader};
    let gcp = MockServer::start().await;
    mount_a_slow_relay(&gcp, Duration::from_millis(400)).await;
    let h = Harness::build(
        &[("gcloud", common::LOGGED_IN_STUB), SERVICE_MANAGER],
        RELAY_CONFIG,
        Some(TUNNELS),
    )
    .with_env("GTUNNEL_NO_DISCOVERY", "1")
    .with_gcp(&gcp);
    let mut child = h
        .command(&["mcp"], &[])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn gtunnel mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let init = serde_json::json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "t", "version": "0"},
        },
    });
    writeln!(stdin, "{init}").unwrap();
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    writeln!(
        stdin,
        "{}",
        serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        tool_call_line(
            EXPOSE_CALL_ID,
            "gtunnel_expose_tunnel",
            serde_json::json!({"name": "web", "target": "3000"}),
            Some(serde_json::json!({"progressToken": 9})),
        )
    )
    .unwrap();
    line.clear();
    stdout.read_line(&mut line).unwrap();
    assert!(line.contains("notifications/progress"), "{line}");

    // Gone, mid-call: the next frame the server writes has nowhere to go
    drop(stdout);
    drop(stdin);
    let ended = common::poll(Duration::from_secs(20), || {
        child.try_wait().unwrap().is_some()
    });
    if !ended {
        let _ = child.kill();
    }
    let status = child.wait().unwrap();
    assert!(ended && status.success(), "{status:?}");

    let saved = tunnels_toml(&h);
    assert!(saved.contains("name = \"web\""), "{saved}");
    assert!(!saved.contains("reservations"), "{saved}");
    // The url map is written after the first progress line and the
    // certificate is read last: both happened though no one was listening
    let calls = gcp.received_requests().await.unwrap_or_default();
    let seen = |verb: &str, part: &str| {
        calls
            .iter()
            .any(|r| r.method.as_str() == verb && r.url.path().contains(part))
    };
    assert!(seen("PUT", "urlMaps"), "the route was never added");
    assert!(seen("GET", "certificates"), "the last stage never ran");
}
