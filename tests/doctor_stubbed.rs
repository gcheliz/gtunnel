// `doctor` and `doctor --fix` over a machine the test lays out: unit files in
// the harness home, a stub `systemctl`, a stub gcloud and a wiremock server
// standing in for Google. What these prove is what the report says and what
// `--fix` removes, together, as a person runs them. The stub never starts a
// real service, and HOME is the harness root, so no unit of the developer's
// own is ever listed or removed.
#![cfg(target_os = "linux")]

mod common;

use common::{text, Harness, CONFIG, LOGGED_IN_STUB, SYSTEMCTL_STUB, TUNNELS};
use serde_json::json;
use std::path::PathBuf;
use std::process::Output;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PROJECT: &str = "example-dev-1a2b";
const DB: &str = "gtunnel-demo-db.service";

/// The variables a service carries from the shell that installed it. Blank,
/// they are never compared, so the developer's own proxy or CA bundle cannot
/// turn a clean machine into one with drift.
const FORWARDED: [&str; 12] = [
    "CLOUDSDK_CONFIG",
    "CLOUDSDK_PYTHON",
    "CLOUDSDK_PYTHON_SITEPACKAGES",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "https_proxy",
    "http_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "REQUESTS_CA_BUNDLE",
    "CLOUDSDK_CORE_CUSTOM_CA_CERTS_FILE",
];

fn blank_forwarded(h: Harness) -> Harness {
    FORWARDED.iter().fold(h, |h, name| h.with_env(name, ""))
}

/// A port nothing listens on now, picked at random below the ephemeral ranges
/// (Linux from 32768, macOS from 49152). A port from `bind(":0")` would be
/// free only until the next server or outgoing connection is handed it.
fn free_port() -> u16 {
    use std::hash::{BuildHasher, Hasher};
    loop {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        // RandomState is seeded per process; the pid and the clock vary it further
        h.write_u32(std::process::id());
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        );
        let port = 20_000 + (h.finish() % 12_000) as u16;
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

/// `doctor` checks a tunnel's local port by binding it for a moment, so every
/// test sharing the fixture's 15432 would see the others' checks as a conflict.
/// Each test gets a port of its own instead.
fn harness(tunnels: Option<&str>) -> Harness {
    let tunnels = tunnels.map(|t| {
        t.replace(
            "local_port = 15432",
            &format!("local_port = {}", free_port()),
        )
    });
    blank_forwarded(
        Harness::build(
            &[("gcloud", LOGGED_IN_STUB), ("systemctl", SYSTEMCTL_STUB)],
            CONFIG,
            tunnels.as_deref(),
        )
        // A watchdog that is installed, so only what a test lays out is reported
        .with_env("SYSTEMCTL_ACTIVE", "1"),
    )
}

fn units_dir(h: &Harness) -> PathBuf {
    h.root().join(".config/systemd/user")
}

/// A unit file as gtunnel writes one: it logs under this config dir, which is
/// what says the unit is this configuration's
fn write_unit(h: &Harness, file: &str, log_name: &str) -> PathBuf {
    std::fs::create_dir_all(units_dir(h)).unwrap();
    let path = units_dir(h).join(file);
    std::fs::write(
        &path,
        format!(
            "[Service]\nExecStart=/usr/bin/true\nStandardOutput=append:{}\n",
            h.config_path(&format!("logs/{log_name}.log")).display()
        ),
    )
    .unwrap();
    path
}

fn all_output(out: &Output) -> String {
    format!(
        "stdout: {}\nstderr: {}",
        text(&out.stdout),
        text(&out.stderr)
    )
}

fn calls(h: &Harness) -> Vec<String> {
    std::fs::read_to_string(h.root().join("stub/systemctl.argv"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn saved(h: &Harness) -> String {
    std::fs::read_to_string(h.config_path("tunnels.toml")).unwrap_or_default()
}

/// Google as a healthy project: the instance exists, an IAP rule admits port
/// 5432 and the caller may tunnel. Mounted on `server` for tunnel `db`.
async fn healthy_project(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path(format!(
            "/projects/{PROJECT}/zones/europe-west1-b/instances/postgres-1"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "name": "postgres-1",
            "status": "RUNNING",
            "zone": format!("https://www.googleapis.com/compute/v1/projects/{PROJECT}/zones/europe-west1-b"),
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/projects/{PROJECT}/global/firewalls")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [{
                "name": "allow-iap",
                "network": "default",
                "direction": "INGRESS",
                "sourceRanges": ["35.235.240.0/20"],
                "allowed": [{ "IPProtocol": "tcp", "ports": ["5432"] }],
            }]
        })))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/projects/{PROJECT}/iap_tunnel/zones/europe-west1-b/instances/postgres-1:testIamPermissions"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "permissions": ["iap.tunnelInstances.accessViaIAP"]
        })))
        .mount(server)
        .await;
}

/// A machine with the `db` tunnel installed and nothing wrong with it
async fn clean() -> (Harness, MockServer) {
    let server = MockServer::start().await;
    healthy_project(&server).await;
    let h = harness(Some(TUNNELS)).with_gcp(&server);
    write_unit(&h, DB, "demo-db");
    (h, server)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_with_nothing_wrong_reports_nothing() {
    let (h, _server) = clean().await;
    let out = h.run(&["doctor"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert_eq!(
        text(&out.stdout),
        "Nothing to report\n",
        "{}",
        all_output(&out)
    );
}

// ---- services nobody owns ----

#[tokio::test(flavor = "multi_thread")]
async fn a_unit_of_this_configuration_that_no_tunnel_owns_is_an_orphan() {
    let (h, _server) = clean().await;
    write_unit(&h, "gtunnel-demo-ghost.service", "demo-ghost");
    let out = h.run(&["doctor"]);
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains(
            "gtunnel:\n  - Service gtunnel-demo-ghost.service is installed but no tunnel in \
             tunnels.toml owns it"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains("1 of these can be fixed with `gtunnel doctor --fix`"),
        "{stdout}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn files_that_are_not_this_configurations_gtunnel_services_are_not_orphans() {
    let (h, _server) = clean().await;
    // Another tool's unit, a timer of ours, the watchdog and a gtunnel unit
    // that logs under another configuration directory
    write_unit(&h, "other.service", "demo-other");
    write_unit(&h, "gtunnel-demo-ghost.timer", "demo-ghost");
    // The watchdog is one job for the machine and owns no record; its
    // definition names this configuration directory, so it is not reported
    std::fs::write(
        units_dir(&h).join("gtunnel-watchdog.service"),
        format!(
            "[Service]\nEnvironment=\"GTUNNEL_CONFIG_DIR={}\"\nStandardOutput=append:{}\n",
            h.config_path("").display(),
            h.config_path("logs/watchdog.log").display()
        ),
    )
    .unwrap();
    std::fs::write(
        units_dir(&h).join("gtunnel-else-thing.service"),
        "[Service]\nStandardOutput=append:/somewhere/else/logs/else-thing.log\n",
    )
    .unwrap();
    let out = h.run(&["doctor"]);
    assert_eq!(
        text(&out.stdout),
        "Nothing to report\n",
        "{}",
        all_output(&out)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn fix_removes_an_orphan_unit_and_says_so() {
    let (h, _server) = clean().await;
    let ghost = write_unit(&h, "gtunnel-demo-ghost.service", "demo-ghost");
    let out = h.run(&["doctor", "--fix", "--yes"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("fixed: Service gtunnel-demo-ghost.service"),
        "{stdout}"
    );
    assert!(!ghost.exists(), "the orphan unit is still there");
    assert!(
        units_dir(&h).join(DB).exists(),
        "a tunnel's own unit was removed"
    );
    assert!(
        calls(&h).contains(&"--user disable gtunnel-demo-ghost.service".to_string()),
        "{:?}",
        calls(&h)
    );
}

// ---- records without a service ----

#[tokio::test(flavor = "multi_thread")]
async fn a_tunnel_with_no_unit_is_stale_state_and_fix_drops_its_record() {
    let server = MockServer::start().await;
    healthy_project(&server).await;
    let h = harness(Some(TUNNELS)).with_gcp(&server);

    let out = h.run(&["doctor"]);
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains(
            "account demo:\n  - Tunnel 'db' is in tunnels.toml but has no service installed"
        ),
        "{stdout}"
    );

    let out = h.run(&["doctor", "--fix", "--yes"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert!(
        text(&out.stdout)
            .contains("fixed: Tunnel 'db' is in tunnels.toml but has no service installed"),
        "{}",
        all_output(&out)
    );
    assert!(!saved(&h).contains("name = \"db\""), "{}", saved(&h));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tunnel_whose_unit_is_installed_is_not_stale_even_when_stopped() {
    let (h, _server) = clean().await;
    let out = h.run(&["doctor"]);
    assert!(
        !text(&out.stdout).contains("has no service installed"),
        "{}",
        all_output(&out)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_record_is_kept_when_the_service_manager_says_it_is_running() {
    let server = MockServer::start().await;
    healthy_project(&server).await;
    let h = harness(Some(TUNNELS)).with_gcp(&server);
    // No unit, so the scan calls it stale; by the time of the fix it runs
    let out = h.run_with_env(
        &["doctor", "--fix", "--yes"],
        &[("SYSTEMCTL_SHOW", "ActiveState=active")],
    );
    assert!(saved(&h).contains("name = \"db\""), "{}", all_output(&out));
}

// ---- auto-start ----

#[tokio::test(flavor = "multi_thread")]
async fn a_unit_enabled_at_login_against_a_record_that_says_off_is_drift() {
    let (h, _server) = clean().await;
    let wants = units_dir(&h).join("default.target.wants");
    std::fs::create_dir_all(&wants).unwrap();
    std::os::unix::fs::symlink(units_dir(&h).join(DB), wants.join(DB)).unwrap();

    let out = h.run(&["doctor"]);
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("Tunnel 'db' starts at login, but tunnels.toml has auto-start off."),
        "{stdout}"
    );

    let out = h.run(&["doctor", "--fix", "--yes"]);
    assert!(
        text(&out.stdout).contains("fixed: Tunnel 'db' starts at login"),
        "{}",
        all_output(&out)
    );
    assert!(
        calls(&h).contains(&format!("--user disable {DB}")),
        "the record says off, so the unit is brought to off: {:?}",
        calls(&h)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_record_that_says_on_with_nothing_enabled_is_drift_the_other_way() {
    let server = MockServer::start().await;
    healthy_project(&server).await;
    let on = TUNNELS.replace("auto_start = false", "auto_start = true");
    let h = harness(Some(&on)).with_gcp(&server);
    write_unit(&h, DB, "demo-db");

    let out = h.run(&["doctor"]);
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains(
            "Tunnel 'db' has auto-start on in tunnels.toml but nothing starts it at login."
        ),
        "{stdout}"
    );

    let out = h.run(&["doctor", "--fix", "--yes"]);
    assert!(
        text(&out.stdout).contains("fixed: Tunnel 'db' has auto-start on"),
        "{}",
        all_output(&out)
    );
    assert!(
        calls(&h).contains(&format!("--user enable {DB}")),
        "{:?}",
        calls(&h)
    );
}

// ---- runs and reservations ----

fn dead_pid() -> u32 {
    let mut child = std::process::Command::new("/bin/true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    pid
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_record_whose_process_is_gone_is_reported_and_fix_removes_it() {
    let (h, _server) = clean().await;
    let spec = r#"{"mode":"access","target":{"kind":"instance","instance":"my-vm","zone":"europe-west1-b"},"remote_port":5432,"local_port":15999}"#;
    common::write_run_record(
        h.root(),
        "demo",
        "scratch",
        dead_pid(),
        common::unix_now(),
        None,
        spec,
    );
    let record = h.config_path("run/demo-scratch.json");
    assert!(record.exists());

    let out = h.run(&["doctor"]);
    let stdout = text(&out.stdout);
    assert!(
        stdout
            .contains("account demo:\n  - Run record 'scratch' belongs to a process that is gone"),
        "{stdout}"
    );

    let out = h.run(&["doctor", "--fix", "--yes"]);
    assert!(
        text(&out.stdout).contains("fixed: Run record 'scratch' belongs to a process that is gone"),
        "{}",
        all_output(&out)
    );
    assert!(!record.exists(), "the dead run's record is still there");
}

fn with_reservation(reserved_at: u64) -> String {
    format!(
        "{TUNNELS}\n[[reservations]]\nreserved_at = {reserved_at}\n\n[reservations.tunnel]\nname = \"web\"\naccount_name = \"demo\"\nauto_start = false\n\n[reservations.tunnel.spec]\nmode = \"access\"\nremote_port = 80\nlocal_port = 18080\n\n[reservations.tunnel.spec.target]\nkind = \"instance\"\ninstance = \"postgres-1\"\nzone = \"europe-west1-b\"\n"
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reservation_older_than_ten_minutes_is_stale_and_fix_releases_it() {
    let server = MockServer::start().await;
    healthy_project(&server).await;
    let h = harness(Some(&with_reservation(1))).with_gcp(&server);
    write_unit(&h, DB, "demo-db");

    let out = h.run(&["doctor"]);
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains(
            "account demo:\n  - Tunnel 'web' claimed a relay port more than 10 minutes ago"
        ),
        "{stdout}"
    );

    let out = h.run(&["doctor", "--fix", "--yes"]);
    assert!(
        text(&out.stdout).contains("fixed: Tunnel 'web' claimed a relay port"),
        "{}",
        all_output(&out)
    );
    assert!(!saved(&h).contains("reservations"), "{}", saved(&h));
    assert!(saved(&h).contains("name = \"db\""), "{}", saved(&h));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reservation_just_made_is_left_for_the_expose_that_holds_it() {
    let server = MockServer::start().await;
    healthy_project(&server).await;
    let h = harness(Some(&with_reservation(common::unix_now()))).with_gcp(&server);
    write_unit(&h, DB, "demo-db");
    let out = h.run(&["doctor"]);
    assert_eq!(
        text(&out.stdout),
        "Nothing to report\n",
        "{}",
        all_output(&out)
    );
}

// ---- the watchdog ----

#[tokio::test(flavor = "multi_thread")]
async fn without_a_watchdog_the_report_says_so_and_fix_installs_it() {
    let server = MockServer::start().await;
    healthy_project(&server).await;
    let h = blank_forwarded(Harness::build(
        &[("gcloud", LOGGED_IN_STUB), ("systemctl", SYSTEMCTL_STUB)],
        CONFIG,
        Some(TUNNELS),
    ))
    .with_gcp(&server);
    write_unit(&h, DB, "demo-db");

    let out = h.run(&["doctor"]);
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("gtunnel:\n  - No watchdog is installed"),
        "{stdout}"
    );

    let out = h.run(&["doctor", "--fix", "--yes"]);
    assert!(
        text(&out.stdout).contains("fixed: No watchdog is installed"),
        "{}",
        all_output(&out)
    );
    assert!(units_dir(&h).join("gtunnel-watchdog.timer").exists());
    assert!(
        calls(&h).contains(&"--user enable --now gtunnel-watchdog.timer".to_string()),
        "{:?}",
        calls(&h)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn with_no_tunnels_there_is_nothing_for_a_watchdog_to_watch() {
    let h = blank_forwarded(Harness::build(
        &[("gcloud", LOGGED_IN_STUB), ("systemctl", SYSTEMCTL_STUB)],
        CONFIG,
        None,
    ));
    let server = MockServer::start().await;
    healthy_project(&server).await;
    let h = h.with_gcp(&server);
    let out = h.run(&["doctor"]);
    assert!(
        !text(&out.stdout).contains("No watchdog"),
        "{}",
        all_output(&out)
    );
}

// ---- findings about the project ----

#[tokio::test(flavor = "multi_thread")]
async fn a_port_held_by_someone_else_while_the_tunnel_is_stopped_is_a_conflict() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = MockServer::start().await;
    healthy_project(&server).await;
    let h = harness(Some(&TUNNELS.replace("15432", &port.to_string()))).with_gcp(&server);
    write_unit(&h, DB, "demo-db");

    let out = h.run(&["doctor"]);
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains(&format!(
            "  ! Tunnel 'db' wants local port {port}, which is already in use"
        )),
        "{stdout}"
    );
    assert!(
        !stdout.contains("can be fixed with"),
        "a finding with no fix offers none: {stdout}"
    );

    // The same port, held by the tunnel's own running service, is no conflict
    let out = h.run_with_env(&["doctor"], &[("SYSTEMCTL_SHOW", "ActiveState=active")]);
    assert!(
        !text(&out.stdout).contains("already in use"),
        "{}",
        all_output(&out)
    );
    drop(listener);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_instance_that_is_gone_and_a_role_that_is_missing_are_each_named() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!(
            "/projects/{PROJECT}/zones/europe-west1-b/instances/postgres-1"
        )))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": {"code": 404, "message": "not found", "errors": [{"reason": "notFound"}]}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/projects/{PROJECT}/global/firewalls")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "items": [] })))
        .mount(&server)
        .await;
    let h = harness(Some(TUNNELS)).with_gcp(&server);
    write_unit(&h, DB, "demo-db");
    let out = h.run(&["doctor"]);
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("  ! Tunnel 'db' points at an instance that no longer exists"),
        "{stdout}"
    );
    assert!(!stdout.contains("firewall rule for IAP"), "{stdout}");

    let server = MockServer::start().await;
    healthy_project(&server).await;
    server.reset().await;
    Mock::given(method("GET"))
        .and(path(format!(
            "/projects/{PROJECT}/zones/europe-west1-b/instances/postgres-1"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "name": "postgres-1", "status": "RUNNING",
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/projects/{PROJECT}/global/firewalls")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": [{
                "name": "allow-iap", "network": "default", "direction": "INGRESS",
                "sourceRanges": ["35.235.240.0/20"],
                "allowed": [{ "IPProtocol": "tcp", "ports": ["5432"] }],
            }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/projects/{PROJECT}/iap_tunnel/zones/europe-west1-b/instances/postgres-1:testIamPermissions"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "permissions": [] })))
        .mount(&server)
        .await;
    let h = harness(Some(TUNNELS)).with_gcp(&server);
    write_unit(&h, DB, "demo-db");
    let out = h.run(&["doctor"]);
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains(
            "  ! Tunnel 'db' needs roles/iap.tunnelResourceAccessor on the instance or project"
        ),
        "{stdout}"
    );
}

// ---- --fix ----

#[tokio::test(flavor = "multi_thread")]
async fn fix_with_only_findings_a_person_must_act_on_removes_nothing() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!(
            "/projects/{PROJECT}/zones/europe-west1-b/instances/postgres-1"
        )))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": {"code": 404, "message": "not found", "errors": [{"reason": "notFound"}]}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/projects/{PROJECT}/global/firewalls")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "items": [] })))
        .mount(&server)
        .await;
    let h = harness(Some(TUNNELS)).with_gcp(&server);
    write_unit(&h, DB, "demo-db");
    let out = h.run(&["doctor", "--fix", "--yes"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("Nothing here is gtunnel's to remove"),
        "{stdout}"
    );
    assert!(!stdout.contains("fixed:"), "{stdout}");
    assert!(
        !stdout.contains("can be fixed with `gtunnel doctor --fix`"),
        "{stdout}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_fix_that_is_not_confirmed_changes_nothing() {
    let (h, _server) = clean().await;
    let ghost = write_unit(&h, "gtunnel-demo-ghost.service", "demo-ghost");
    // No `--yes` and no terminal to answer: the prompt reads end of input
    let out = h.run(&["doctor", "--fix"]);
    assert!(
        ghost.exists(),
        "an unconfirmed fix removed the unit: {}",
        all_output(&out)
    );
    assert!(
        !text(&out.stdout).contains("fixed:"),
        "{}",
        all_output(&out)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_report_marks_what_a_fix_can_remove_apart_from_what_it_cannot() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/projects/{PROJECT}/global/firewalls")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "items": [] })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!(
            "/projects/{PROJECT}/zones/europe-west1-b/instances/postgres-1"
        )))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": {"code": 404, "message": "not found", "errors": [{"reason": "notFound"}]}
        })))
        .mount(&server)
        .await;
    let h = harness(Some(TUNNELS)).with_gcp(&server);
    write_unit(&h, "gtunnel-demo-ghost.service", "demo-ghost");
    write_unit(&h, DB, "demo-db");
    let out = h.run(&["doctor"]);
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("  - Service gtunnel-demo-ghost.service"),
        "{stdout}"
    );
    assert!(
        stdout.contains("  ! Tunnel 'db' points at an instance"),
        "{stdout}"
    );
    // The `gtunnel:` heading is printed once for the machine-wide findings
    assert_eq!(stdout.matches("gtunnel:\n").count(), 1, "{stdout}");
    assert_eq!(stdout.matches("account demo:\n").count(), 1, "{stdout}");
}
