// One watch pass, `watch --once --verbose`, run as the watchdog runs it, over
// tunnels whose local ports the test opens or leaves shut. The service manager
// is a stub that says every tunnel is running, so no tunnel is ever started,
// and the network gate dials a listener of the test's own, so the verdict
// never depends on the network of the machine that runs it.

mod common;

use common::{text, Harness, CONFIG, LOGGED_IN_STUB};
use std::net::TcpListener;

/// Every job is running, with a pid the parser reads
const RUNNING_LAUNCHD: &str = r#"#!/bin/sh
if [ "$1" = "print" ]; then
  echo "state = running"
  echo "pid = $$"
fi
exit 0
"#;

const RUNNING_SYSTEMD: &str = r#"#!/bin/sh
for a in "$@"; do
  if [ "$a" = "show" ]; then
    echo "ActiveState=active"
    echo "MainPID=$$"
    echo "NRestarts=0"
    exit 0
  fi
done
exit 0
"#;

fn tunnel(name: &str, local_port: u16) -> String {
    format!(
        r#"[[tunnels]]
name = "{name}"
account_name = "demo"
auto_start = false

[tunnels.spec]
mode = "access"
remote_port = 5432
local_port = {local_port}

[tunnels.spec.target]
kind = "instance"
instance = "bastion"
zone = "europe-west1-b"

"#
    )
}

/// A port nothing listens on: bound, read and let go
fn closed_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn listener() -> (TcpListener, u16) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    (l, port)
}

/// A port that answers the way a tunnel's far end does: the probe times a
/// round trip, so an accept alone is no answer (`probe::probe_tunnel`). The
/// thread ends with the test process.
fn answering() -> u16 {
    let (l, port) = listener();
    std::thread::spawn(move || {
        for mut conn in l.incoming().flatten() {
            use std::io::Write;
            let _ = conn.write_all(b"ok\n");
        }
    });
    port
}

fn harness(tunnels: &str, gate_port: u16) -> Harness {
    Harness::build(
        &[
            ("gcloud", LOGGED_IN_STUB),
            ("launchctl", RUNNING_LAUNCHD),
            ("systemctl", RUNNING_SYSTEMD),
        ],
        CONFIG,
        Some(tunnels),
    )
    .with_env("GTUNNEL_TEST_JITTER", "0")
    .with_env(
        "GTUNNEL_TEST_IAP_ENDPOINT",
        &format!("127.0.0.1:{gate_port}"),
    )
}

fn pass(h: &Harness) -> String {
    let out = h.run(&["watch", "--once", "--verbose"]);
    let stdout = text(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {}",
        text(&out.stderr)
    );
    stdout
}

fn verdict<'a>(stdout: &'a str, key: &str) -> &'a str {
    stdout
        .lines()
        .find(|l| l.starts_with(&format!("{key}:")))
        .unwrap_or_else(|| panic!("no {key} verdict in:\n{stdout}"))
}

#[test]
fn a_pass_with_the_network_down_judges_no_tunnel() {
    let h = harness(&tunnel("db", closed_port()), closed_port());
    let stdout = pass(&h);
    assert!(
        stdout.contains("the network is unreachable: no tunnel is judged this pass"),
        "{stdout}"
    );
    assert!(
        verdict(&stdout, "demo.db").ends_with("-> Nothing"),
        "{stdout}"
    );
}

#[test]
fn a_tunnel_whose_port_answers_is_left_alone() {
    let (_gate, gate_port) = listener();
    let h = harness(&tunnel("db", answering()), gate_port);
    let stdout = pass(&h);
    assert!(
        !stdout.contains("the network is unreachable"),
        "the gate was up: {stdout}"
    );
    let db = verdict(&stdout, "demo.db");
    assert!(db.ends_with("-> Nothing"), "{stdout}");
    assert!(!db.contains("Failed"), "the port answered: {stdout}");
    let log = std::fs::read_to_string(h.config_path("logs/demo-db.log")).unwrap_or_default();
    assert!(!log.contains("restarting"), "{log}");
    assert!(h.config_path("breakers.toml").exists(), "{stdout}");
}

fn three_on(ports: [u16; 3]) -> String {
    ["db", "cache", "queue"]
        .iter()
        .zip(ports)
        .map(|(name, port)| tunnel(name, port))
        .collect()
}

#[test]
fn most_tunnels_failing_at_once_is_one_outage_not_three_verdicts() {
    let (_gate, gate_port) = listener();
    let ports = [closed_port(), closed_port(), closed_port()];
    let h = harness(&three_on(ports), gate_port).with_env("GTUNNEL_WATCH_PARTIAL_OUTAGE", "1");
    let stdout = pass(&h);
    assert!(
        stdout.contains("3 of 3 tunnels stopped answering at once"),
        "{stdout}"
    );
    for key in ["demo.db", "demo.cache", "demo.queue"] {
        assert!(verdict(&stdout, key).ends_with("-> Nothing"), "{stdout}");
    }
    let marker = h.config_path("run/watch.partial-outage");
    assert!(marker.exists(), "{stdout}");

    // The marker is the edge: a second pass in the same outage leaves it as
    // the first one wrote it, so the outage is announced once
    let written = std::fs::metadata(&marker).unwrap().modified().unwrap();
    pass(&h);
    assert!(marker.exists());
    assert_eq!(
        std::fs::metadata(&marker).unwrap().modified().unwrap(),
        written,
        "the second pass wrote the marker again"
    );
}

#[test]
fn the_outage_marker_goes_when_the_tunnels_answer_again() {
    let (_gate, gate_port) = listener();
    let h = harness(
        &three_on([answering(), answering(), answering()]),
        gate_port,
    )
    .with_env("GTUNNEL_WATCH_PARTIAL_OUTAGE", "1");
    let marker = h.config_path("run/watch.partial-outage");
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(&marker, "1\n").unwrap();
    let stdout = pass(&h);
    assert!(!marker.exists(), "{stdout}");
}
