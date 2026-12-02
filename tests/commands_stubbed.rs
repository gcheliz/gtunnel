// The start, stop-for-a-reason and list paths of the commands against a stub
// `systemctl`, so the readiness wait, the hint of a failed start and the
// markers a supervisor leaves run as a person meets them and never reach the
// real service manager. HOME is the harness root, so units land under
// `<root>/.config/systemd/user/`. The stub logs every call to
// `$STUB_DIR/systemctl.argv`; a `start` writes what the supervisor would write
// after it: the ready file for `SYSTEMCTL_READY`, the auth marker for
// `SYSTEMCTL_AUTH` and `SYSTEMCTL_LOG_LINES` into the log. A start resets the
// log first, so a line a test wants read has to arrive this way.
#![cfg(target_os = "linux")]

mod common;

use common::{text, Harness, CONFIG, LOGGED_IN_STUB, SYSTEMCTL_STUB as SYSTEMCTL, TUNNELS};
use std::process::Output;

/// `daemon::platform_label("demo", "db")` for the tunnel TUNNELS holds
const DB: &str = "gtunnel-demo-db.service";

fn harness() -> Harness {
    Harness::build(
        &[("gcloud", LOGGED_IN_STUB), ("systemctl", SYSTEMCTL)],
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

fn run_dir(h: &Harness) -> std::path::PathBuf {
    h.config_path("run")
}

fn log_of_db(h: &Harness) -> std::path::PathBuf {
    h.config_path("logs/demo-db.log")
}

/// A harness whose one tunnel listens on `port` instead of the fixed one
fn harness_on(port: u16) -> Harness {
    Harness::build(
        &[("gcloud", LOGGED_IN_STUB), ("systemctl", SYSTEMCTL)],
        CONFIG,
        Some(&TUNNELS.replace("15432", &port.to_string())),
    )
    .with_env("GTUNNEL_NO_DISCOVERY", "1")
    .with_env("GTUNNEL_START_DEADLINE", "1s")
}

// ---- start ----

#[test]
fn a_start_writes_the_unit_starts_it_and_prints_the_tunnel_once_it_listens() {
    let h = harness();
    let out = h.run_with_env(&["start", "db"], &[("SYSTEMCTL_READY", "1")]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert_eq!(
        text(&out.stdout),
        "\u{25cf} db  localhost:15432\n",
        "{}",
        all_output(&out)
    );
    let calls = calls(&h);
    assert_eq!(
        calls.last().map(String::as_str),
        Some(format!("--user start {DB}").as_str()),
        "{calls:?}"
    );
    assert!(
        calls.contains(&"--user daemon-reload".to_string()),
        "{calls:?}"
    );
    let log = std::fs::read_to_string(log_of_db(&h)).unwrap();
    assert!(log.contains("starting db on localhost:15432"), "{log}");
}

#[test]
fn a_ready_file_left_by_an_earlier_run_does_not_count_as_ready() {
    let h = harness();
    std::fs::create_dir_all(run_dir(&h)).unwrap();
    let stale = run_dir(&h).join(format!("{DB}.ready"));
    std::fs::write(&stale, "").unwrap();

    let out = h.run(&["start", "db"]);

    assert_eq!(out.status.code(), Some(1), "{}", all_output(&out));
    assert!(!stale.exists(), "the stale file outlived the start");
    let stdout = text(&out.stdout);
    assert!(stdout.contains("db failed to start"), "{stdout}");
    assert!(stdout.contains("not listening after 1s"), "{stdout}");
    assert!(stdout.contains("Logs: gtunnel logs db"), "{stdout}");
}

#[test]
fn a_start_clears_the_markers_of_the_run_before() {
    let h = harness();
    std::fs::create_dir_all(run_dir(&h)).unwrap();
    let auth = run_dir(&h).join(format!("{DB}.auth"));
    let crash = run_dir(&h).join(format!("{DB}.crash"));
    std::fs::write(&auth, "login-expired\n").unwrap();
    std::fs::write(&crash, "exit 1\n").unwrap();

    let out = h.run_with_env(&["start", "db"], &[("SYSTEMCTL_READY", "1")]);

    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert!(!auth.exists(), "the auth marker survived a start");
    assert!(!crash.exists(), "the crash marker survived a start");
}

#[test]
fn a_job_the_service_manager_reports_failed_ends_the_wait_at_once() {
    let h = harness();
    let began = std::time::Instant::now();
    let out = h.run_with_env(
        &["start", "db"],
        &[
            ("SYSTEMCTL_SHOW", "ActiveState=failed"),
            ("GTUNNEL_START_DEADLINE", "60s"),
        ],
    );
    assert_eq!(out.status.code(), Some(1), "{}", all_output(&out));
    assert!(
        began.elapsed() < std::time::Duration::from_secs(20),
        "a failed job waited out the deadline"
    );
    let stdout = text(&out.stdout);
    assert!(stdout.contains("db failed to start"), "{stdout}");
    assert!(!stdout.contains("not listening"), "{stdout}");
}

#[test]
fn a_failed_start_says_what_the_newest_recognised_log_line_means() {
    let h = harness();
    let out = h.run_with_env(
        &["start", "db"],
        &[
            ("SYSTEMCTL_SHOW", "ActiveState=failed"),
            (
                "SYSTEMCTL_LOG_LINES",
                "ERROR: Error while connecting [4033: 'not authorized'].\\n\
                 ERROR: Error while connecting [4003: 'failed to connect to backend'].\\n\
                 something nobody classified\\n",
            ),
        ],
    );
    assert_eq!(out.status.code(), Some(1), "{}", all_output(&out));
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("IAP cannot reach the target port"),
        "{stdout}"
    );
    assert!(!stdout.contains("Not authorized for IAP"), "{stdout}");
}

#[test]
fn a_supervisor_that_stopped_for_a_login_fails_the_start_as_an_auth_failure() {
    let h = harness();
    let out = h.run_with_env(
        &["start", "db"],
        &[
            ("SYSTEMCTL_SHOW", "ActiveState=failed"),
            ("SYSTEMCTL_AUTH", "login-expired"),
        ],
    );
    // A marker the start itself had cleared and the supervisor wrote again
    assert_eq!(out.status.code(), Some(4), "{}", all_output(&out));
}

#[test]
fn a_start_of_a_tunnel_already_up_leaves_it_alone_and_looks_at_its_port() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let h = harness_on(port);
    let out = h.run_with_env(
        &["start", "db"],
        &[("SYSTEMCTL_SHOW", "ActiveState=active")],
    );
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert_eq!(
        text(&out.stdout),
        format!("\u{25cf} db  localhost:{port}\n"),
        "{}",
        all_output(&out)
    );
    let calls = calls(&h);
    assert!(
        !calls
            .iter()
            .any(|c| c.contains(" start ") || c.contains("daemon-reload") || c.contains("restart")),
        "a running tunnel was touched: {calls:?}"
    );
    drop(listener);
}

#[test]
fn a_tunnel_up_whose_port_nobody_listens_on_is_a_failed_start() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let h = harness_on(port);
    let out = h.run_with_env(
        &["start", "db"],
        &[("SYSTEMCTL_SHOW", "ActiveState=active")],
    );
    assert_eq!(out.status.code(), Some(1), "{}", all_output(&out));
    assert!(
        text(&out.stdout).contains("not listening after 1s"),
        "{}",
        all_output(&out)
    );
}

#[test]
fn a_quiet_log_level_waits_on_the_port_since_ssh_prints_no_listener_line() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let h = harness_on(port).with_env("GTUNNEL_LOG_LEVEL", "quiet");
    // No ready file is ever written: only the open port can make this ready
    let out = h.run(&["start", "db"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert_eq!(
        text(&out.stdout),
        format!("\u{25cf} db  localhost:{port}\n"),
        "{}",
        all_output(&out)
    );
    drop(listener);
}

#[test]
fn without_a_quiet_log_level_an_open_port_alone_is_not_ready() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let h = harness_on(port);
    let out = h.run(&["start", "db"]);
    assert_eq!(out.status.code(), Some(1), "{}", all_output(&out));
    drop(listener);
}

// ---- list ----

#[test]
fn list_says_why_a_stopped_tunnel_stopped() {
    let h = harness();
    std::fs::create_dir_all(run_dir(&h)).unwrap();
    let auth = run_dir(&h).join(format!("{DB}.auth"));

    std::fs::write(&auth, "login-expired\n").unwrap();
    let out = h.run(&["list"]);
    assert!(
        text(&out.stdout).contains("[auth expired]"),
        "{}",
        all_output(&out)
    );

    std::fs::write(&auth, "key-invalid\n").unwrap();
    let out = h.run(&["list"]);
    let stdout = text(&out.stdout);
    assert!(stdout.contains("[credentials refused]"), "{stdout}");
    assert!(!stdout.contains("[auth expired]"), "{stdout}");

    std::fs::remove_file(&auth).unwrap();
    std::fs::write(run_dir(&h).join(format!("{DB}.crash")), "exit 255\n").unwrap();
    let out = h.run(&["list"]);
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("[restart budget spent: exit 255]"),
        "{stdout}"
    );
}

#[test]
fn a_running_tunnel_shows_no_reason_for_stopping() {
    let h = harness();
    std::fs::create_dir_all(run_dir(&h)).unwrap();
    std::fs::write(run_dir(&h).join(format!("{DB}.auth")), "login-expired\n").unwrap();
    std::fs::write(run_dir(&h).join(format!("{DB}.crash")), "exit 255\n").unwrap();
    let out = h.run_with_env(&["list"], &[("SYSTEMCTL_SHOW", "ActiveState=active")]);
    let stdout = text(&out.stdout);
    assert!(stdout.contains("db"), "{stdout}");
    assert!(!stdout.contains("[auth expired]"), "{stdout}");
    assert!(!stdout.contains("restart budget"), "{stdout}");
}

// ---- restart, delete, autostart ----

#[test]
fn a_restart_stops_the_unit_before_it_starts_it_again() {
    let h = harness();
    let out = h.run_with_env(&["restart", "db"], &[("SYSTEMCTL_READY", "1")]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert_eq!(
        text(&out.stdout),
        "\u{25cf} db  localhost:15432\n",
        "{}",
        all_output(&out)
    );
    let calls = calls(&h);
    let stop = calls
        .iter()
        .position(|c| c == &format!("--user stop {DB}"))
        .unwrap_or_else(|| panic!("no stop in {calls:?}"));
    let start = calls
        .iter()
        .position(|c| c == &format!("--user start {DB}"))
        .unwrap_or_else(|| panic!("no start in {calls:?}"));
    assert!(stop < start, "{calls:?}");
}

#[test]
fn a_restart_goes_on_when_the_stop_is_refused() {
    let h = harness();
    let out = h.run_with_env(
        &["restart", "db"],
        &[
            ("SYSTEMCTL_READY", "1"),
            ("SYSTEMCTL_FAIL", "stop"),
            ("SYSTEMCTL_MSG", "Failed to stop: Access denied"),
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert!(
        text(&out.stdout).contains("db  localhost:15432"),
        "{}",
        all_output(&out)
    );
}

#[test]
fn a_restart_that_never_listens_fails_like_a_start() {
    let h = harness();
    let out = h.run(&["restart", "db"]);
    assert_eq!(out.status.code(), Some(1), "{}", all_output(&out));
    assert!(
        text(&out.stdout).contains("db failed to start"),
        "{}",
        all_output(&out)
    );
}

#[test]
fn a_delete_takes_the_log_and_every_marker_with_the_tunnel() {
    let h = harness();
    let out = h.run_with_env(&["start", "db"], &[("SYSTEMCTL_READY", "1")]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    let run = run_dir(&h);
    let leftovers = [
        run.join(format!("{DB}.auth")),
        run.join(format!("{DB}.crash")),
        run.join(format!("{DB}.listened")),
    ];
    for path in &leftovers {
        std::fs::write(path, "login-expired\n").unwrap();
    }
    assert!(log_of_db(&h).exists());

    let out = h.run(&["delete", "db"]);

    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert_eq!(text(&out.stdout), "Deleted db\n", "{}", all_output(&out));
    assert!(!log_of_db(&h).exists(), "the log outlived the tunnel");
    for path in &leftovers {
        assert!(!path.exists(), "{} outlived the tunnel", path.display());
    }
    let saved = std::fs::read_to_string(h.config_path("tunnels.toml")).unwrap();
    assert!(!saved.contains("name = \"db\""), "{saved}");
}

#[test]
fn a_delete_goes_on_when_the_service_manager_refuses_the_stop() {
    let h = harness();
    let out = h.run_with_env(
        &["delete", "db"],
        &[
            ("SYSTEMCTL_FAIL", "stop"),
            ("SYSTEMCTL_MSG", "Failed to stop: Access denied"),
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    let saved = std::fs::read_to_string(h.config_path("tunnels.toml")).unwrap();
    assert!(!saved.contains("name = \"db\""), "{saved}");
}

#[test]
fn deleting_a_tunnel_that_is_not_saved_fails_and_changes_nothing() {
    let h = harness();
    let out = h.run(&["delete", "nothing"]);
    assert_eq!(out.status.code(), Some(3), "{}", all_output(&out));
    assert!(
        text(&out.stderr).contains("Tunnel 'nothing' not found"),
        "{}",
        all_output(&out)
    );
    assert!(calls(&h).is_empty(), "{:?}", calls(&h));
}

#[test]
fn autostart_with_no_flag_only_reports_and_changes_nothing() {
    let h = harness();
    let before = std::fs::read_to_string(h.config_path("tunnels.toml")).unwrap();
    let out = h.run(&["autostart", "db"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert_eq!(
        text(&out.stdout),
        "db auto-start is off\n",
        "{}",
        all_output(&out)
    );
    assert!(calls(&h).is_empty(), "{:?}", calls(&h));
    assert_eq!(
        std::fs::read_to_string(h.config_path("tunnels.toml")).unwrap(),
        before
    );
}

#[test]
fn autostart_saves_the_choice_and_asking_for_what_is_already_so_does_nothing() {
    let h = harness();
    let out = h.run(&["autostart", "db", "--on"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    let saved = std::fs::read_to_string(h.config_path("tunnels.toml")).unwrap();
    assert!(saved.contains("auto_start = true"), "{saved}");
    assert_eq!(calls(&h), [format!("--user enable {DB}")]);

    let out = h.run(&["autostart", "db", "--on"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert_eq!(
        text(&out.stdout),
        "db auto-start is on\n",
        "{}",
        all_output(&out)
    );
    assert_eq!(calls(&h).len(), 1, "{:?}", calls(&h));

    let out = h.run(&["autostart", "db"]);
    assert_eq!(
        text(&out.stdout),
        "db auto-start is on\n",
        "{}",
        all_output(&out)
    );
}

// ---- zones ----

async fn serve_zones(server: &wiremock::MockServer, zones: &[&str]) {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};
    let items: Vec<_> = zones
        .iter()
        .map(|z| serde_json::json!({ "name": z }))
        .collect();
    Mock::given(method("GET"))
        .and(path("/projects/example-dev-1a2b/zones"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "items": items })),
        )
        .mount(server)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn zones_lists_each_zone_and_marks_the_default() {
    let server = wiremock::MockServer::start().await;
    serve_zones(&server, &["europe-west1-b", "us-central1-a"]).await;
    let h = harness().with_gcp(&server);
    let out = h.run(&["zones"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert_eq!(
        text(&out.stdout),
        "* europe-west1-b\n  us-central1-a\n",
        "{}",
        all_output(&out)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn zones_default_saves_a_zone_the_project_has() {
    let server = wiremock::MockServer::start().await;
    serve_zones(&server, &["europe-west1-b", "us-central1-a"]).await;
    let h = harness().with_gcp(&server);
    let out = h.run(&["zones", "default", "us-central1-a"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert_eq!(
        text(&out.stdout),
        "Default zone for 'demo' is now us-central1-a\n",
        "{}",
        all_output(&out)
    );
    let saved = std::fs::read_to_string(h.config_path("config.toml")).unwrap();
    assert!(
        saved.contains("default_zone = \"us-central1-a\""),
        "{saved}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn zones_default_refuses_a_zone_the_project_does_not_have() {
    let server = wiremock::MockServer::start().await;
    serve_zones(&server, &["europe-west1-b"]).await;
    let h = harness().with_gcp(&server);
    let out = h.run(&["zones", "default", "mars-north1-a"]);
    assert_ne!(out.status.code(), Some(0), "{}", all_output(&out));
    assert!(
        text(&out.stderr)
            .contains("Zone 'mars-north1-a' does not exist in project 'example-dev-1a2b'"),
        "{}",
        all_output(&out)
    );
    let saved = std::fs::read_to_string(h.config_path("config.toml")).unwrap();
    assert!(
        saved.contains("default_zone = \"europe-west1-b\""),
        "{saved}"
    );
}
