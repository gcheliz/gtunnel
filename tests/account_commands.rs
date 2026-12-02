// `init`, `account list` and `account select` as a person runs them: answers
// typed on stdin, the project and zone lists served by a wiremock server
// standing in for Google, and the saved config read back.
//
// The accounts here are used by no other test and nothing is ever started, so
// no launchd label or systemd unit of a real config is touched.

mod common;

use common::{text, Harness};
use serde_json::json;
use std::io::Write;
use std::process::{Output, Stdio};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Logged in, and two gcloud configurations: `work` with a project and a zone,
/// `other` with a project and no zone.
const GCLOUD: &str = r#"#!/bin/sh
case "$1 $2 $3" in
  "auth print-access-token "*)
    echo stub-token
    ;;
  "config configurations list")
    cat <<'JSON'
[
  {"name":"work","is_active":true,
   "properties":{"core":{"project":"example-dev-1a2b","account":"you@example.com"},
                 "compute":{"zone":"europe-west1-b"}}},
  {"name":"other","is_active":false,
   "properties":{"core":{"project":"example-prod-3c4d"},"compute":{}}}
]
JSON
    ;;
esac
exit 0
"#;

const CONFIG: &str = r#"selected_account = "fakeone"

[[accounts]]
name = "fakeone"
gcloud_configuration = "work"
project = "example-dev-1a2b"
default_zone = "europe-west1-b"

[[accounts]]
name = "faketwo"
gcloud_configuration = "other"
project = "example-prod-3c4d"
default_zone = "europe-west1-c"
"#;

fn harness(server: &MockServer) -> Harness {
    Harness::build(&[("gcloud", GCLOUD)], CONFIG, None).with_gcp(server)
}

async fn serve_projects(server: &MockServer, projects: &[(&str, &str)]) {
    let listed: Vec<_> = projects
        .iter()
        .map(|(id, name)| json!({ "projectId": id, "displayName": name, "state": "ACTIVE" }))
        .collect();
    Mock::given(method("GET"))
        .and(path("/projects:search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "projects": listed })))
        .mount(server)
        .await;
}

async fn serve_zones(server: &MockServer, project: &str, zones: &[&str]) {
    let items: Vec<_> = zones.iter().map(|z| json!({ "name": z })).collect();
    Mock::given(method("GET"))
        .and(path(format!("/projects/{project}/zones")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "items": items })))
        .mount(server)
        .await;
}

/// `gtunnel init` with `answers` on stdin, one per line.
fn init(h: &Harness, answers: &[&str]) -> Output {
    let mut child = h
        .command(&["init"], &[])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn init");
    let mut stdin = child.stdin.take().unwrap();
    for answer in answers {
        writeln!(stdin, "{answer}").unwrap();
    }
    drop(stdin);
    child.wait_with_output().expect("init")
}

fn saved(h: &Harness) -> toml::Value {
    let raw = std::fs::read_to_string(h.config_path("config.toml")).expect("config.toml");
    toml::from_str(&raw).expect("a config that parses")
}

fn account<'a>(config: &'a toml::Value, name: &str) -> &'a toml::Value {
    config["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("no account {name} in {config}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn init_lists_what_gcloud_has_and_saves_the_account_the_answers_describe() {
    let server = MockServer::start().await;
    serve_projects(
        &server,
        &[("example-prod-3c4d", "Prod"), ("example-dev-1a2b", "Dev")],
    )
    .await;
    serve_zones(
        &server,
        "example-prod-3c4d",
        &["europe-west1-b", "us-central1-a"],
    )
    .await;
    let h = harness(&server);

    let sa = "robot@example-prod-3c4d.iam.gserviceaccount.com";
    let out = init(&h, &["2", "fresh", "2", sa, "2"]);
    let stdout = text(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{stdout}\n{}",
        text(&out.stderr)
    );

    assert!(
        stdout.contains("  1. work (active)  project=example-dev-1a2b  account=you@example.com"),
        "{stdout}"
    );
    assert!(
        stdout.contains("  2. other  project=example-prod-3c4d  account=-"),
        "{stdout}"
    );
    // Sorted by id, and only the configuration's own project is the default
    assert!(stdout.contains("  1. example-dev-1a2b  Dev\n"), "{stdout}");
    assert!(
        stdout.contains("  2. example-prod-3c4d  Prod (default)"),
        "{stdout}"
    );
    assert!(stdout.contains("  1. europe-west1-b\n"), "{stdout}");
    assert!(stdout.contains("  2. us-central1-a\n"), "{stdout}");
    assert!(stdout.contains("Account 'fresh' saved to"), "{stdout}");

    let config = saved(&h);
    let fresh = account(&config, "fresh");
    assert_eq!(fresh["gcloud_configuration"].as_str(), Some("other"));
    assert_eq!(fresh["project"].as_str(), Some("example-prod-3c4d"));
    assert_eq!(fresh["default_zone"].as_str(), Some("us-central1-a"));
    assert_eq!(fresh["impersonate_service_account"].as_str(), Some(sa));
    // The accounts that were there are still there
    account(&config, "fakeone");
    account(&config, "faketwo");
}

#[tokio::test(flavor = "multi_thread")]
async fn init_takes_the_active_configuration_the_projects_default_and_a_zone_gcloud_holds() {
    let server = MockServer::start().await;
    serve_projects(
        &server,
        &[("example-dev-1a2b", "Dev"), ("example-prod-3c4d", "Prod")],
    )
    .await;
    let h = harness(&server);

    // Enter four times: the active configuration, its name, its project, and
    // no service account to impersonate. The zone is not asked: `work` has one
    let out = init(&h, &["", "", "", ""]);
    let stdout = text(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{stdout}\n{}",
        text(&out.stderr)
    );
    assert!(!stdout.contains("Zones:"), "{stdout}");
    assert!(stdout.contains("(default)"), "{stdout}");

    let config = saved(&h);
    let work = account(&config, "work");
    assert_eq!(work["gcloud_configuration"].as_str(), Some("work"));
    assert_eq!(work["project"].as_str(), Some("example-dev-1a2b"));
    assert_eq!(work["default_zone"].as_str(), Some("europe-west1-b"));
    assert!(
        work.get("impersonate_service_account").is_none(),
        "no answer means no impersonation: {work}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn init_refuses_a_configuration_number_outside_the_list() {
    let server = MockServer::start().await;
    let h = harness(&server);
    for answer in ["0", "3", "work"] {
        let out = init(&h, &[answer]);
        let err = text(&out.stderr);
        assert_ne!(out.status.code(), Some(0), "{answer}: {err}");
        assert!(
            err.contains(&format!("'{answer}' is not one of the listed numbers")),
            "{answer}: {err}"
        );
    }
    let config = saved(&h);
    assert_eq!(config["accounts"].as_array().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn init_refuses_a_name_an_account_already_has() {
    let server = MockServer::start().await;
    let h = harness(&server);
    let out = init(&h, &["1", "faketwo"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(err.contains("Account 'faketwo' already exists"), "{err}");
    assert_eq!(saved(&h)["accounts"].as_array().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn init_types_the_project_when_the_account_sees_none() {
    let server = MockServer::start().await;
    serve_projects(&server, &[]).await;
    let h = harness(&server);
    let out = init(&h, &["1", "typed", "example-typed-5e6f", ""]);
    let stdout = text(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{stdout}\n{}",
        text(&out.stderr)
    );
    assert!(
        stdout.contains("Could not list projects: no project is visible to this account"),
        "{stdout}"
    );
    assert!(!stdout.contains("Projects:"), "{stdout}");
    let config = saved(&h);
    assert_eq!(
        account(&config, "typed")["project"].as_str(),
        Some("example-typed-5e6f")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn init_says_why_the_project_list_failed_and_still_takes_a_typed_project() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/projects:search"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "error": { "code": 403, "message": "stand-in refusal" }
        })))
        .mount(&server)
        .await;
    let h = harness(&server);
    let out = init(&h, &["1", "typed", "example-typed-5e6f", ""]);
    let stdout = text(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{stdout}\n{}",
        text(&out.stderr)
    );
    assert!(stdout.contains("Could not list projects: "), "{stdout}");
    assert!(
        !stdout.contains("no project is visible"),
        "a failure is not an empty list: {stdout}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn init_saves_no_zone_when_none_is_given_and_says_so() {
    let server = MockServer::start().await;
    serve_projects(&server, &[]).await;
    serve_zones(&server, "example-prod-3c4d", &[]).await;
    let h = harness(&server);
    let out = init(&h, &["2", "zoneless", "example-prod-3c4d", "", ""]);
    let stdout = text(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{stdout}\n{}",
        text(&out.stderr)
    );
    assert!(stdout.contains("No default zone saved"), "{stdout}");
    let config = saved(&h);
    assert_eq!(
        account(&config, "zoneless")["default_zone"].as_str(),
        Some("")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn init_refuses_a_typed_zone_the_project_does_not_have() {
    let server = MockServer::start().await;
    serve_projects(&server, &[]).await;
    serve_zones(&server, "example-prod-3c4d", &["europe-west1-b"]).await;
    let h = harness(&server);
    let out = init(
        &h,
        &["2", "wrongzone", "example-prod-3c4d", "", "mars-north1-a"],
    );
    let err = text(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("Zone 'mars-north1-a' does not exist"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn account_list_marks_the_selected_account_in_text_and_in_json() {
    let server = MockServer::start().await;
    let h = harness(&server);

    let out = h.run(&["account", "list"]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let rows: Vec<&str> = stdout.lines().collect();
    assert_eq!(rows.len(), 2, "{stdout}");
    assert!(rows[0].starts_with("* fakeone"), "{stdout}");
    assert!(rows[1].starts_with("  faketwo"), "{stdout}");

    let out = h.run(&["account", "list", "--json"]);
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(rows[0]["selected"], true, "{rows}");
    assert_eq!(rows[1]["selected"], false, "{rows}");
}

#[tokio::test(flavor = "multi_thread")]
async fn account_select_changes_the_selected_account_and_says_so() {
    let server = MockServer::start().await;
    let h = harness(&server);
    let out = h.run(&["account", "select", "faketwo"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        text(&out.stdout).contains("Selected account 'faketwo'"),
        "{}",
        text(&out.stdout)
    );
    assert_eq!(saved(&h)["selected_account"].as_str(), Some("faketwo"));
}
