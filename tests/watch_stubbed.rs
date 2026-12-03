// One watch pass over a tunnel the service manager says is running, against a
// stub `systemctl` that records every call: what the pass sends to the manager
// (stop, start, nothing), and what it leaves for a person to read. The network
// gate dials a listener of the test's own, so the verdict never depends on the
// network of the machine that runs it.
#![cfg(target_os = "linux")]

mod common;

use common::{text, Harness, CONFIG, LOGGED_IN_STUB, SYSTEMCTL_STUB, TUNNELS};
use std::io::Write;
use std::net::TcpListener;

const DB: &str = "gtunnel-demo-db.service";
const RUNNING: &str = "ActiveState=active\nMainPID=4242\nNRestarts=0";

/// The `db` tunnel of `TUNNELS`, bound to a port the test chose
fn tunnels_on(port: u16) -> String {
    TUNNELS.replace("local_port = 15432", &format!("local_port = {port}"))
}

fn listener() -> (TcpListener, u16) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    (l, port)
}

/// The recording stub, except that a `stop` is also a person saying no: the
/// ledger gets their row, newer than anything the pass has seen
fn stub_with_a_person() -> String {
    format!(
        r#"#!/bin/sh
if [ "$2" = "stop" ] && [ -n "$PERSON_STOPS" ]; then
  printf '{{"demo/db": {{"state": "stopped", "at": %s, "user": true}}}}' "$(( $(date +%s) + 3600 ))" > "$GTUNNEL_CONFIG_DIR/lifecycle.json"
fi
{}"#,
        SYSTEMCTL_STUB.trim_start_matches("#!/bin/sh\n")
    )
}

fn harness(gate_port: u16, db_port: u16) -> Harness {
    Harness::build(
        &[
            ("gcloud", LOGGED_IN_STUB),
            ("systemctl", &stub_with_a_person()),
        ],
        CONFIG,
        Some(&tunnels_on(db_port)),
    )
    .with_env("GTUNNEL_TEST_JITTER", "0")
    .with_env("GTUNNEL_NO_DISCOVERY", "1")
    .with_env(
        "GTUNNEL_TEST_IAP_ENDPOINT",
        &format!("127.0.0.1:{gate_port}"),
    )
}

fn pass(h: &Harness, extra: &[(&str, &str)]) -> String {
    let mut env = vec![("SYSTEMCTL_SHOW", RUNNING), ("SYSTEMCTL_ACTIVE", "1")];
    env.extend_from_slice(extra);
    let out = h.run_with_env(&["watch", "--once", "--verbose"], &env);
    let stdout = text(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {}",
        text(&out.stderr)
    );
    stdout
}

fn calls(h: &Harness) -> Vec<String> {
    std::fs::read_to_string(h.root().join("stub/systemctl.argv"))
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.contains(" show ") && !l.contains("is-active"))
        .map(str::to_string)
        .collect()
}

fn log_of(h: &Harness) -> String {
    std::fs::read_to_string(h.config_path("logs/demo-db.log")).unwrap_or_default()
}

fn append_log(h: &Harness, text: &str) {
    let path = h.config_path("logs/demo-db.log");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

/// A port nothing listens on: the probe is refused
fn closed_port() -> u16 {
    listener().1
}

#[test]
fn a_running_tunnel_that_logs_a_descriptor_exhaustion_is_stopped_then_started() {
    let (_gate, gate_port) = listener();
    let h = harness(gate_port, closed_port());
    // The first refusal is only counted, and the first sighting seeds the row
    // at the end of the log: what is there is history, not news
    let first = pass(&h, &[]);
    assert!(
        first.contains("demo.db: Failed(ProbeRefused) -> Nothing"),
        "{first}"
    );
    assert!(calls(&h).is_empty(), "{:?}", calls(&h));

    // The second trips the breaker and the third finds it due
    let second = pass(&h, &[]);
    assert!(
        second.contains("demo.db: Failed(ProbeRefused) -> Nothing"),
        "{second}"
    );
    assert!(calls(&h).is_empty(), "{:?}", calls(&h));

    append_log(&h, "ERROR: Too many open files\n");
    let stdout = pass(&h, &[]);

    assert!(
        stdout.contains("demo.db: Failed(DescriptorsExhausted) -> Restart"),
        "{stdout}"
    );
    let calls = calls(&h);
    let stop = calls.iter().position(|c| c == &format!("--user stop {DB}"));
    let start = calls
        .iter()
        .position(|c| c == &format!("--user start {DB}"));
    assert!(
        matches!((stop, start), (Some(a), Some(b)) if a < b),
        "stop, then start: {calls:?}"
    );
    assert!(log_of(&h).contains("restarting"), "{}", log_of(&h));
}

#[test]
fn a_descriptor_exhaustion_already_in_the_log_is_history_on_the_first_pass() {
    let (_gate, gate_port) = listener();
    let h = harness(gate_port, closed_port());
    append_log(&h, "ERROR: Too many open files\n");
    let stdout = pass(&h, &[]);
    assert!(
        stdout.contains("demo.db: Failed(ProbeRefused) -> Nothing"),
        "{stdout}"
    );
    assert!(calls(&h).is_empty(), "{:?}", calls(&h));
}

#[test]
fn a_tunnel_parked_by_the_supervisor_is_not_judged_or_touched() {
    let (_gate, gate_port) = listener();
    let h = harness(gate_port, closed_port());
    let crash = h.config_path("run").join(format!("{DB}.crash"));
    std::fs::create_dir_all(crash.parent().unwrap()).unwrap();
    std::fs::write(&crash, "1\n").unwrap();
    append_log(&h, "ERROR: Too many open files\n");
    let stdout = pass(&h, &[]);
    assert!(!stdout.contains("demo.db:"), "{stdout}");
    assert!(calls(&h).is_empty(), "{:?}", calls(&h));
}

#[test]
fn a_tunnel_stopped_on_an_expired_login_is_resumed_by_a_pass_that_can_reach_the_network() {
    let (_gate, gate_port) = listener();
    let h = harness(gate_port, closed_port());
    let auth = h.config_path("run").join(format!("{DB}.auth"));
    std::fs::create_dir_all(auth.parent().unwrap()).unwrap();
    std::fs::write(&auth, "login-expired\n").unwrap();
    let out = h.run_with_env(
        &["watch", "--once", "--verbose"],
        &[("SYSTEMCTL_READY", "1")],
    );
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}{}", text(&out.stderr));
    assert!(stdout.contains("started demo.db"), "{stdout}");
    assert!(!auth.exists(), "the marker outlived the resume");
    assert!(
        calls(&h).iter().any(|c| c == &format!("--user start {DB}")),
        "{:?}",
        calls(&h)
    );
}

#[test]
fn an_offline_pass_resumes_nothing() {
    let (gate, gate_port) = listener();
    drop(gate);
    let h = harness(gate_port, closed_port());
    let auth = h.config_path("run").join(format!("{DB}.auth"));
    std::fs::create_dir_all(auth.parent().unwrap()).unwrap();
    std::fs::write(&auth, "login-expired\n").unwrap();
    let stdout = pass(&h, &[]);
    assert!(stdout.contains("the network is unreachable"), "{stdout}");
    assert!(
        auth.exists(),
        "a token fetch offline fails for the wrong reason"
    );
    assert!(calls(&h).is_empty(), "{:?}", calls(&h));
}

#[test]
fn a_person_acting_during_the_restart_means_the_tunnel_is_not_started_again() {
    let (_gate, gate_port) = listener();
    let h = harness(gate_port, closed_port());
    pass(&h, &[]);
    pass(&h, &[]);
    let stdout = pass(&h, &[("PERSON_STOPS", "1")]);
    assert!(
        stdout.contains("demo.db: Failed(ProbeRefused) -> Restart"),
        "{stdout}"
    );
    let calls = calls(&h);
    assert!(
        calls.iter().any(|c| c == &format!("--user stop {DB}")),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c == &format!("--user start {DB}")),
        "{calls:?}"
    );
    assert!(
        log_of(&h).contains("stopped or started by a person"),
        "{}",
        log_of(&h)
    );
}
