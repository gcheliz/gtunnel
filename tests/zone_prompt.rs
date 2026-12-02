// `add --via` when the instance's zone is not settled: asked on a terminal,
// refused with its own exit code on a pipe. The instance lookup is a wiremock
// server standing in for Google, and the terminal is a pseudo-terminal.

mod common;

use common::{text, Harness, LOGGED_IN_STUB};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use serde_json::json;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PROJECT: &str = "example-dev-1a2b";

fn config(default_zone: &str) -> String {
    format!(
        r#"selected_account = "fakezone"

[[accounts]]
name = "fakezone"
gcloud_configuration = "work"
project = "{PROJECT}"
default_zone = "{default_zone}"
"#
    )
}

fn harness(server: &MockServer, default_zone: &str) -> Harness {
    Harness::build(&[("gcloud", LOGGED_IN_STUB)], &config(default_zone), None).with_gcp(server)
}

async fn serve_bastion_in(server: &MockServer, zones: &[&str]) {
    let mut items = serde_json::Map::new();
    for zone in zones {
        items.insert(
            format!("zones/{zone}"),
            json!({ "instances": [{
                "name": "bastion",
                "status": "RUNNING",
                "zone": format!("https://www.googleapis.com/compute/v1/projects/{PROJECT}/zones/{zone}"),
            }] }),
        );
    }
    Mock::given(method("GET"))
        .and(path(format!("/projects/{PROJECT}/aggregated/instances")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "items": items })))
        .mount(server)
        .await;
    // Once a zone is chosen the instance is read back from it, to check the name
    Mock::given(method("GET"))
        .and(path_regex(format!(
            "^/projects/{PROJECT}/zones/[^/]+/instances/bastion$"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "name": "bastion",
            "status": "RUNNING",
        })))
        .mount(server)
        .await;
}

async fn serve_lookup_failing_with(server: &MockServer, status: u16) {
    Mock::given(method("GET"))
        .and(path(format!("/projects/{PROJECT}/aggregated/instances")))
        .respond_with(ResponseTemplate::new(status).set_body_json(json!({
            "error": { "code": status, "message": "stand-in failure" }
        })))
        .mount(server)
        .await;
}

const ADD: [&str; 5] = ["add", "pg", "10.0.0.10:5432", "--via", "bastion"];

/// `gtunnel add pg ...` on a pseudo-terminal. `answer` is typed once the zone
/// prompt shows; the whole screen and the exit status come back.
fn add_on_a_terminal(h: &Harness, answer: &str) -> (bool, String) {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 40,
            cols: 200,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open a pty");
    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_gtunnel"));
    cmd.args(ADD);
    cmd.env_clear();
    for (k, v) in h.env_pairs() {
        cmd.env(k, v);
    }
    let mut child = pair.slave.spawn_command(cmd).expect("spawn in the pty");
    drop(pair.slave);
    let mut writer = pair.master.take_writer().expect("writer");
    let mut reader = pair.master.try_clone_reader().expect("reader");
    let screen = Arc::new(Mutex::new(String::new()));
    let sink = Arc::clone(&screen);
    let reading = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        // Ends with an error once the child is gone and the slave closed
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            sink.lock()
                .unwrap()
                .push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    });
    let asked = common::poll(common::BOUND, || screen.lock().unwrap().contains("Zone"));
    assert!(asked, "never asked for a zone:\n{}", screen.lock().unwrap());
    writer
        .write_all(format!("{answer}\n").as_bytes())
        .expect("type the answer");
    writer.flush().ok();
    let status = child.wait().expect("wait");
    drop(pair.master);
    reading.join().ok();
    let screen = screen.lock().unwrap().clone();
    (status.success(), screen)
}

fn saved_zone(h: &Harness) -> String {
    std::fs::read_to_string(h.config_path("tunnels.toml")).unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_terminal_picks_among_the_zones_an_instance_is_in_and_the_add_goes_through() {
    let server = MockServer::start().await;
    serve_bastion_in(&server, &["europe-west1-b", "us-central1-a"]).await;
    let h = harness(&server, "");
    let (ok, screen) = add_on_a_terminal(&h, "2");
    assert!(ok, "{screen}");
    assert!(screen.contains("1. europe-west1-b"), "{screen}");
    assert!(screen.contains("2. us-central1-a"), "{screen}");
    let saved = saved_zone(&h);
    assert!(saved.contains("zone = \"us-central1-a\""), "{saved}");
}

#[tokio::test(flavor = "multi_thread")]
async fn enter_keeps_the_accounts_default_zone_the_prompt_shows() {
    let server = MockServer::start().await;
    serve_bastion_in(&server, &["europe-west1-b", "us-central1-a"]).await;
    let h = harness(&server, "us-central1-a");
    let (ok, screen) = add_on_a_terminal(&h, "");
    assert!(ok, "{screen}");
    assert!(screen.contains("Zone [us-central1-a]"), "{screen}");
    let saved = saved_zone(&h);
    assert!(saved.contains("zone = \"us-central1-a\""), "{saved}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_answer_with_no_default_leaves_the_add_refused_and_nothing_saved() {
    let server = MockServer::start().await;
    serve_bastion_in(&server, &["europe-west1-b", "us-central1-a"]).await;
    let h = harness(&server, "");
    let (ok, screen) = add_on_a_terminal(&h, "");
    assert!(!ok, "{screen}");
    assert!(saved_zone(&h).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pipe_is_never_asked_for_a_zone() {
    let server = MockServer::start().await;
    serve_bastion_in(&server, &["europe-west1-b", "us-central1-a"]).await;
    let h = harness(&server, "");
    let out = h.run(&ADD);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    assert!(!text(&out.stdout).contains("Zone"), "{}", text(&out.stdout));
    assert!(saved_zone(&h).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lookup_that_fails_for_a_server_error_asks_for_the_zone_flag_with_a_usage_exit() {
    let server = MockServer::start().await;
    serve_lookup_failing_with(&server, 500).await;
    let h = harness(&server, "");
    let out = h.run(&ADD);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(err.contains("Pass --zone"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lookup_the_credentials_were_refused_for_keeps_its_own_exit_code() {
    let server = MockServer::start().await;
    serve_lookup_failing_with(&server, 403).await;
    let h = harness(&server, "");
    let out = h.run(&ADD);
    let err = text(&out.stderr);
    assert_ne!(out.status.code(), Some(2), "{err}");
    assert_ne!(out.status.code(), Some(0), "{err}");
}
