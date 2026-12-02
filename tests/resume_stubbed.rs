// `start --auth-expired` against a stub `systemctl` and a gcloud that is or is
// not logged in again: which parked tunnels come back, which stay parked and
// what is printed for each. A supervisor that stopped for an expired login
// leaves `run/<label>.auth`; the marker is what these tests plant.
#![cfg(target_os = "linux")]

mod common;

use common::{text, Harness, CONFIG, LOGGED_IN_STUB, SYSTEMCTL_STUB, TUNNELS};
use std::path::PathBuf;
use std::process::Output;

const DB: &str = "gtunnel-demo-db.service";

/// A gcloud whose login has not been renewed: the token it prints is an error
const LOGGED_OUT: &str = "#!/bin/sh\necho 'ERROR: login expired' >&2\nexit 1\n";

/// A second tunnel on an account the configuration does not know
const OTHER_TUNNEL: &str = r#"
[[tunnels]]
name = "cache"
account_name = "elsewhere"
auto_start = false

[tunnels.spec]
mode = "access"
remote_port = 6379
local_port = 16379

[tunnels.spec.target]
kind = "instance"
instance = "redis-1"
zone = "europe-west1-b"
"#;

fn harness(gcloud: &str) -> Harness {
    Harness::build(
        &[("gcloud", gcloud), ("systemctl", SYSTEMCTL_STUB)],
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

fn marker(h: &Harness, label: &str, slug: &str) -> PathBuf {
    let path = h.config_path("run").join(format!("{label}.auth"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, format!("{slug}\n")).unwrap();
    path
}

fn started(calls: &[String]) -> bool {
    calls.iter().any(|c| c == &format!("--user start {DB}"))
}

#[test]
fn with_nothing_parked_it_says_so_and_touches_nothing() {
    let h = harness(LOGGED_IN_STUB);
    let out = h.run(&["start", "--auth-expired"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert_eq!(
        text(&out.stdout),
        "No tunnel is stopped on an expired login\n",
        "{}",
        all_output(&out)
    );
    assert!(calls(&h).is_empty(), "{:?}", calls(&h));
}

#[test]
fn a_renewed_login_brings_a_parked_tunnel_back() {
    let h = harness(LOGGED_IN_STUB);
    let auth = marker(&h, DB, "login-expired");
    let out = h.run_with_env(&["start", "--auth-expired"], &[("SYSTEMCTL_READY", "1")]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert_eq!(
        text(&out.stdout),
        "started demo.db\n",
        "{}",
        all_output(&out)
    );
    assert!(!auth.exists(), "the marker outlived the resume");
    assert!(started(&calls(&h)), "{:?}", calls(&h));
}

#[test]
fn a_login_still_expired_leaves_the_tunnel_parked_and_fails() {
    let h = harness(LOGGED_OUT);
    let auth = marker(&h, DB, "login-expired");
    let out = h.run(&["start", "--auth-expired"]);
    assert_ne!(out.status.code(), Some(0), "{}", all_output(&out));
    assert_eq!(
        text(&out.stdout),
        "demo: login still not usable, 1 waiting. Run `gcloud auth login`\n",
        "{}",
        all_output(&out)
    );
    assert!(auth.exists(), "a marker was cleared without a start");
    assert!(!started(&calls(&h)), "{:?}", calls(&h));
}

#[test]
fn a_tunnel_that_does_not_come_back_is_named_with_why_and_fails() {
    let h = harness(LOGGED_IN_STUB);
    marker(&h, DB, "login-expired");
    // No ready file is written, so the start times out
    let out = h.run(&["start", "--auth-expired"]);
    assert_ne!(out.status.code(), Some(0), "{}", all_output(&out));
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains("could not start demo.db: "),
        "{}",
        all_output(&out)
    );
    assert!(stdout.contains("db"), "{stdout}");
    assert!(!stdout.contains("started demo.db"), "{stdout}");
    assert!(started(&calls(&h)), "{:?}", calls(&h));
}

#[test]
fn a_tunnel_stopped_for_another_reason_is_left_alone_and_named() {
    let h = harness(LOGGED_IN_STUB);
    let auth = marker(&h, DB, "key-invalid");
    let out = h.run(&["start", "--auth-expired"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert_eq!(
        text(&out.stdout),
        "left demo.db stopped: key-invalid needs fixing first, a new login does not help\n",
        "{}",
        all_output(&out)
    );
    assert!(auth.exists());
    assert!(!started(&calls(&h)), "{:?}", calls(&h));
}

#[test]
fn a_parked_tunnel_of_an_account_the_configuration_lost_stays_waiting() {
    let tunnels = format!("{TUNNELS}{OTHER_TUNNEL}");
    let h = Harness::build(
        &[("gcloud", LOGGED_IN_STUB), ("systemctl", SYSTEMCTL_STUB)],
        CONFIG,
        Some(&tunnels),
    )
    .with_env("GTUNNEL_NO_DISCOVERY", "1")
    .with_env("GTUNNEL_START_DEADLINE", "1s");
    marker(&h, "gtunnel-elsewhere-cache.service", "login-expired");
    let out = h.run(&["start", "--auth-expired"]);
    assert_ne!(out.status.code(), Some(0), "{}", all_output(&out));
    assert_eq!(
        text(&out.stdout),
        "elsewhere: login still not usable, 1 waiting. Run `gcloud auth login`\n",
        "{}",
        all_output(&out)
    );
}

#[test]
fn the_account_flag_leaves_the_parked_tunnels_of_other_accounts_alone() {
    let tunnels = format!("{TUNNELS}{OTHER_TUNNEL}");
    let h = Harness::build(
        &[("gcloud", LOGGED_IN_STUB), ("systemctl", SYSTEMCTL_STUB)],
        CONFIG,
        Some(&tunnels),
    )
    .with_env("GTUNNEL_NO_DISCOVERY", "1")
    .with_env("GTUNNEL_START_DEADLINE", "1s");
    let other = marker(&h, "gtunnel-elsewhere-cache.service", "login-expired");
    let out = h.run(&["--account", "demo", "start", "--auth-expired"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert_eq!(
        text(&out.stdout),
        "No tunnel is stopped on an expired login\n",
        "{}",
        all_output(&out)
    );
    assert!(other.exists());
}

#[test]
fn an_account_the_configuration_does_not_have_is_refused() {
    let h = harness(LOGGED_IN_STUB);
    marker(&h, DB, "login-expired");
    let out = h.run(&["--account", "nope", "start", "--auth-expired"]);
    assert_ne!(out.status.code(), Some(0), "{}", all_output(&out));
    assert!(!started(&calls(&h)), "{:?}", calls(&h));
}
