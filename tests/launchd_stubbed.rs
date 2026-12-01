// The watchdog's install and `doctor --fix`'s orphan removal against a stub
// `launchctl`, so the launchd glue runs as a person runs it and never reaches
// the real service manager. The stub records every call and answers `print`
// the way the test asks through LAUNCHCTL_PRINT.
#![cfg(target_os = "macos")]

mod common;

use common::{text, Harness, CONFIG, LOGGED_IN_STUB, TUNNELS};
use wiremock::MockServer;

/// `daemon::watchdog_label()` on macOS, `launchd::WATCHDOG_LABEL`
const WATCHDOG: &str = "com.gtunnel.watchdog";

/// A tunnel label no record owns: `daemon::platform_label("demo", "ghost")`
const GHOST: &str = "com.gtunnel.demo.ghost";

const LAUNCHCTL: &str = r#"#!/bin/sh
echo "$@" >> "$STUB_DIR/launchctl.argv"
case "$1" in
  print)
    case "$LAUNCHCTL_PRINT" in
      foreign)
        echo "state = running"
        echo "path = /elsewhere/x.plist"
        exit 0
        ;;
      error)
        echo "Operation not permitted" >&2
        exit 1
        ;;
      *)
        echo "Could not find service" >&2
        exit 113
        ;;
    esac
    ;;
  bootstrap)
    if [ -n "$LAUNCHCTL_BOOTSTRAP_FAILS" ]; then
      echo "Bootstrap failed: 5" >&2
      exit 5
    fi
    ;;
esac
exit 0
"#;

fn harness() -> Harness {
    Harness::build(
        &[("gcloud", LOGGED_IN_STUB), ("launchctl", LAUNCHCTL)],
        CONFIG,
        Some(TUNNELS),
    )
}

fn calls(h: &Harness) -> Vec<String> {
    std::fs::read_to_string(h.root().join("stub/launchctl.argv"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn position(calls: &[String], verb: &str) -> Option<usize> {
    calls.iter().position(|c| c.starts_with(verb))
}

#[test]
fn watch_install_writes_both_plists_and_reloads_the_agent() {
    let h = harness();
    let out = h.run(&["watch", "install"]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}{}", text(&out.stderr));
    assert!(stdout.contains("Watchdog installed:"), "{stdout}");
    assert!(stdout.contains("Log: "), "{stdout}");

    let binary = std::fs::canonicalize(env!("CARGO_BIN_EXE_gtunnel")).unwrap();
    for plist in [
        h.config_path(&format!("agents/{WATCHDOG}.plist")),
        h.root()
            .join(format!("Library/LaunchAgents/{WATCHDOG}.plist")),
    ] {
        let body =
            std::fs::read_to_string(&plist).unwrap_or_else(|e| panic!("{}: {e}", plist.display()));
        let names = body.contains(&*binary.to_string_lossy())
            || body.contains(env!("CARGO_BIN_EXE_gtunnel"));
        assert!(
            names,
            "{} does not run the test binary:\n{body}",
            plist.display()
        );
    }
    let calls = calls(&h);
    let (out, boot) = (position(&calls, "bootout"), position(&calls, "bootstrap"));
    assert!(
        matches!((out, boot), (Some(a), Some(b)) if a < b),
        "bootout then bootstrap: {calls:?}"
    );
}

#[test]
fn a_refused_bootstrap_fails_the_install_with_launchds_words() {
    let h = harness();
    let out = h.run_with_env(&["watch", "install"], &[("LAUNCHCTL_BOOTSTRAP_FAILS", "1")]);
    assert_ne!(out.status.code(), Some(0), "{}", text(&out.stdout));
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("launchctl bootstrap failed: Bootstrap failed: 5"),
        "{stderr}"
    );
}

/// A plist for the orphan at `path` whose log is `log`: what the ownership
/// check reads to tell this config's agent file from another's
fn write_plist(path: &std::path::Path, log: &std::path::Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{GHOST}</string>
  <key>StandardOutPath</key>
  <string>{}</string>
</dict>
</plist>
"#,
            log.display()
        ),
    )
    .unwrap();
}

/// An orphan's plist in this config's `agents/`, logging under its `logs/`
fn write_ghost(h: &Harness) -> std::path::PathBuf {
    let plist = h.config_path(&format!("agents/{GHOST}.plist"));
    write_plist(&plist, &h.config_path("logs/demo-ghost.log"));
    plist
}

/// The orphan's copy in `~/Library/LaunchAgents`, logging to `log`
fn write_agent(h: &Harness, log: &std::path::Path) -> std::path::PathBuf {
    let agent = h.root().join(format!("Library/LaunchAgents/{GHOST}.plist"));
    write_plist(&agent, log);
    agent
}

fn doctor_fix(h: &Harness, print: &str) -> std::process::Output {
    h.run_with_env(&["doctor", "--fix", "-y"], &[("LAUNCHCTL_PRINT", print)])
}

fn booted_out_ghost(h: &Harness) -> bool {
    calls(h)
        .iter()
        .any(|c| c.starts_with("bootout") && c.contains(GHOST))
}

#[tokio::test(flavor = "multi_thread")]
async fn doctor_fix_removes_an_orphan_plist_launchd_does_not_know() {
    let server = MockServer::start().await;
    let h = harness().with_gcp(&server);
    let plist = write_ghost(&h);
    let out = doctor_fix(&h, "missing");
    assert!(
        !plist.exists(),
        "stdout: {}\nstderr: {}",
        text(&out.stdout),
        text(&out.stderr)
    );
    assert!(!booted_out_ghost(&h), "{:?}", calls(&h));
}

#[tokio::test(flavor = "multi_thread")]
async fn doctor_fix_removes_the_launchagents_copy_that_logs_into_this_config() {
    let server = MockServer::start().await;
    let h = harness().with_gcp(&server);
    let plist = write_ghost(&h);
    let agent = write_agent(&h, &h.config_path("logs/demo-ghost.log"));
    let out = doctor_fix(&h, "missing");
    let all = format!("{}{}", text(&out.stdout), text(&out.stderr));
    assert!(!plist.exists(), "{all}");
    assert!(!agent.exists(), "{all}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_launchagents_copy_that_logs_elsewhere_is_kept() {
    let server = MockServer::start().await;
    let h = harness().with_gcp(&server);
    let plist = write_ghost(&h);
    let elsewhere = h.root().join("other-config/logs/demo-ghost.log");
    let agent = write_agent(&h, &elsewhere);
    let out = doctor_fix(&h, "missing");
    let all = format!("{}{}", text(&out.stdout), text(&out.stderr));
    assert!(!plist.exists(), "{all}");
    assert!(
        agent.exists(),
        "another config's agent file was removed: {all}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_orphan_loaded_from_another_config_is_left_running_with_its_files() {
    let server = MockServer::start().await;
    let h = harness().with_gcp(&server);
    let plist = write_ghost(&h);
    let agent = write_agent(&h, &h.config_path("logs/demo-ghost.log"));
    let out = doctor_fix(&h, "foreign");
    let all = text(&out.stderr);
    assert!(all.contains("is loaded from /elsewhere/x.plist"), "{all}");
    assert!(plist.exists(), "{all}");
    assert!(agent.exists(), "{all}");
    assert!(!booted_out_ghost(&h), "{:?}", calls(&h));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_launchd_answer_removes_nothing() {
    let server = MockServer::start().await;
    let h = harness().with_gcp(&server);
    let plist = write_ghost(&h);
    let out = doctor_fix(&h, "error");
    let all = text(&out.stderr);
    assert!(all.contains("whether it is loaded is unknown"), "{all}");
    assert!(plist.exists(), "{all}");
    assert!(!booted_out_ghost(&h), "{:?}", calls(&h));
}
