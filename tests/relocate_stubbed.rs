// `rename` and `move` against a stub `systemctl`, so the order of what they do
// to the service manager, the saved record and the log runs as a person meets
// it and never reaches a real one. A `move` asks the destination project about
// the instance, which a wiremock server answers.
#![cfg(target_os = "linux")]

mod common;

use common::{text, Harness, CONFIG, LOGGED_IN_STUB, SYSTEMCTL_STUB, TUNNELS};
use serde_json::json;
use std::process::Output;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const OLD: &str = "gtunnel-demo-db.service";
const NEW: &str = "gtunnel-demo-db2.service";

fn harness() -> Harness {
    Harness::build(
        &[("gcloud", LOGGED_IN_STUB), ("systemctl", SYSTEMCTL_STUB)],
        CONFIG,
        Some(TUNNELS),
    )
    .with_env("GTUNNEL_NO_DISCOVERY", "1")
    .with_env("GTUNNEL_START_DEADLINE", "1s")
}

fn calls(h: &Harness) -> Vec<String> {
    std::fs::read_to_string(h.root().join("stub/systemctl.argv"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn all_output(out: &Output) -> String {
    format!(
        "stdout: {}\nstderr: {}",
        text(&out.stdout),
        text(&out.stderr)
    )
}

fn unit(h: &Harness, name: &str) -> std::path::PathBuf {
    h.root().join(".config/systemd/user").join(name)
}

fn saved(h: &Harness) -> String {
    std::fs::read_to_string(h.config_path("tunnels.toml")).unwrap()
}

fn index_of(calls: &[String], line: &str) -> usize {
    calls
        .iter()
        .position(|c| c == line)
        .unwrap_or_else(|| panic!("no call `{line}` in {calls:?}"))
}

/// The unit and the log the tunnel had while it was installed
fn installed_db(h: &Harness) {
    std::fs::create_dir_all(unit(h, OLD).parent().unwrap()).unwrap();
    std::fs::write(unit(h, OLD), "[Service]\nExecStart=/old/gtunnel\n").unwrap();
    std::fs::create_dir_all(h.config_path("logs")).unwrap();
    std::fs::write(h.config_path("logs/demo-db.log"), "old history\n").unwrap();
}

#[test]
fn a_rename_moves_the_service_the_record_and_the_log_to_the_new_name() {
    let h = harness();
    installed_db(&h);
    let out = h.run(&["rename", "db", "db2"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert_eq!(
        text(&out.stdout),
        "Renamed db to db2\n",
        "{}",
        all_output(&out)
    );

    assert!(!unit(&h, OLD).exists(), "the old unit outlived the rename");
    let body = std::fs::read_to_string(unit(&h, NEW)).unwrap();
    assert!(body.contains("ExecStart="), "{body}");
    assert!(
        !h.config_path("logs/demo-db.log").exists(),
        "the old log was kept for a name that may be reused"
    );
    let record = saved(&h);
    assert!(record.contains("name = \"db2\""), "{record}");
    assert!(!record.contains("name = \"db\""), "{record}");

    let calls = calls(&h);
    let stop = index_of(&calls, &format!("--user stop {OLD}"));
    let gone = index_of(&calls, &format!("--user disable {OLD}"));
    let fresh = index_of(&calls, &format!("--user disable {NEW}"));
    assert!(stop < gone && gone < fresh, "{calls:?}");
    assert!(
        !calls.iter().any(|c| c.starts_with("--user start")),
        "a stopped tunnel was started by a rename: {calls:?}"
    );
}

#[test]
fn a_rename_of_a_running_tunnel_starts_it_again_under_the_new_name() {
    let h = harness();
    installed_db(&h);
    let out = h.run_with_env(
        &["rename", "db", "db2"],
        &[("SYSTEMCTL_SHOW", "ActiveState=active")],
    );
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    let calls = calls(&h);
    let stop = index_of(&calls, &format!("--user stop {OLD}"));
    let start = index_of(&calls, &format!("--user start {NEW}"));
    assert!(stop < start, "{calls:?}");
    assert!(
        !calls.iter().any(|c| c == &format!("--user start {OLD}")),
        "{calls:?}"
    );
}

#[test]
fn a_rename_whose_restart_is_refused_says_how_to_retry_and_keeps_the_new_name() {
    let h = harness();
    installed_db(&h);
    let out = h.run_with_env(
        &["rename", "db", "db2"],
        &[
            ("SYSTEMCTL_SHOW", "ActiveState=active"),
            ("SYSTEMCTL_FAIL", "start"),
            ("SYSTEMCTL_MSG", "Job for x.service failed"),
        ],
    );
    assert_ne!(out.status.code(), Some(0), "{}", all_output(&out));
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("'db2' was renamed and installed, but it could not be started"),
        "{stderr}"
    );
    assert!(
        stderr.contains("run `gtunnel start db2` to retry"),
        "{stderr}"
    );
    assert!(saved(&h).contains("name = \"db2\""));
}

#[test]
fn a_rename_onto_a_name_already_saved_is_refused_and_changes_nothing() {
    let tunnels = format!(
        "{TUNNELS}\n{}",
        TUNNELS
            .replace("name = \"db\"", "name = \"db2\"")
            .replace("15432", "15433")
    );
    let h = Harness::build(
        &[("gcloud", LOGGED_IN_STUB), ("systemctl", SYSTEMCTL_STUB)],
        CONFIG,
        Some(&tunnels),
    );
    let out = h.run(&["rename", "db", "db2"]);
    assert_ne!(out.status.code(), Some(0), "{}", all_output(&out));
    assert!(calls(&h).is_empty(), "{:?}", calls(&h));
    assert_eq!(saved(&h), tunnels);
}

// ---- move ----

const TWO_ACCOUNTS: &str = r#"selected_account = "demo"

[[accounts]]
name = "demo"
gcloud_configuration = "work"
project = "example-dev-1a2b"
default_zone = "europe-west1-b"

[[accounts]]
name = "other"
gcloud_configuration = "other-cfg"
project = "example-prod-3c4d"
default_zone = "europe-west1-b"
"#;

fn two_accounts() -> Harness {
    Harness::build(
        &[("gcloud", LOGGED_IN_STUB), ("systemctl", SYSTEMCTL_STUB)],
        TWO_ACCOUNTS,
        Some(TUNNELS),
    )
    .with_env("GTUNNEL_NO_DISCOVERY", "1")
    .with_env("GTUNNEL_START_DEADLINE", "1s")
}

async fn serve_instance(server: &MockServer, found: bool) {
    let template = if found {
        ResponseTemplate::new(200).set_body_json(json!({
            "name": "postgres-1",
            "status": "RUNNING",
            "zone": "https://www.googleapis.com/compute/v1/projects/example-prod-3c4d/zones/europe-west1-b",
        }))
    } else {
        ResponseTemplate::new(404).set_body_json(json!({
            "error": {"code": 404, "message": "not found", "errors": [{"reason": "notFound"}]}
        }))
    };
    Mock::given(method("GET"))
        .and(path(
            "/projects/example-prod-3c4d/zones/europe-west1-b/instances/postgres-1",
        ))
        .respond_with(template)
        .mount(server)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_puts_the_tunnel_on_the_destination_account() {
    let server = MockServer::start().await;
    serve_instance(&server, true).await;
    let h = two_accounts().with_gcp(&server);
    installed_db(&h);

    let out = h.run(&["move", "db", "--to", "other"]);

    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert_eq!(
        text(&out.stdout),
        "Moved db from demo to other\n",
        "{}",
        all_output(&out)
    );
    let record = saved(&h);
    assert!(record.contains("account_name = \"other\""), "{record}");
    assert!(!record.contains("account_name = \"demo\""), "{record}");
    assert!(!unit(&h, OLD).exists());
    assert!(unit(&h, "gtunnel-other-db.service").exists());
    assert!(!h.config_path("logs/demo-db.log").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_under_a_new_name_says_what_it_is_now_called() {
    let server = MockServer::start().await;
    serve_instance(&server, true).await;
    let h = two_accounts().with_gcp(&server);

    let out = h.run(&["move", "db", "--to", "other", "--rename", "db3"]);

    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert_eq!(
        text(&out.stdout),
        "Moved db from demo to other\nIt is now called db3\n",
        "{}",
        all_output(&out)
    );
    assert!(saved(&h).contains("name = \"db3\""));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_to_a_project_without_the_instance_is_refused_before_anything_changes() {
    let server = MockServer::start().await;
    serve_instance(&server, false).await;
    let h = two_accounts().with_gcp(&server);
    installed_db(&h);
    let before = saved(&h);

    let out = h.run(&["move", "db", "--to", "other"]);

    assert_eq!(out.status.code(), Some(3), "{}", all_output(&out));
    assert!(
        text(&out.stderr).contains("Instance 'postgres-1' not found in zone 'europe-west1-b'"),
        "{}",
        all_output(&out)
    );
    assert_eq!(saved(&h), before);
    assert!(unit(&h, OLD).exists(), "the old unit was removed");
    assert!(calls(&h).is_empty(), "{:?}", calls(&h));
}

#[test]
fn a_move_onto_the_account_it_is_on_is_refused() {
    let h = two_accounts();
    let out = h.run(&["move", "db", "--to", "demo"]);
    assert_ne!(out.status.code(), Some(0), "{}", all_output(&out));
    assert!(calls(&h).is_empty(), "{:?}", calls(&h));
}
