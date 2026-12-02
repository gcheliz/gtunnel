// The watchdog's install and `doctor --fix`'s orphan removal against a stub
// `launchctl`, so the launchd glue runs as a person runs it and never reaches
// the real service manager. The stub records every call and answers `print`
// the way the test asks through LAUNCHCTL_PRINT (`running` is a job with pid
// 4242 on its third run), and fails `bootout` with the words in
// LAUNCHCTL_BOOTOUT_FAILS.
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
      running)
        printf '\tstate = running\n\tpid = 4242\n\truns = 3\n'
        exit 0
        ;;
      *)
        echo "Could not find service" >&2
        exit 113
        ;;
    esac
    ;;
  bootout)
    if [ -n "$LAUNCHCTL_BOOTOUT_FAILS" ]; then
      echo "$LAUNCHCTL_BOOTOUT_FAILS" >&2
      exit 3
    fi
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

/// The plist `daemon::plist_path("demo", "db")` and the login copy of it
const DB: &str = "com.gtunnel.demo.db";

fn db_plists(h: &Harness) -> [std::path::PathBuf; 2] {
    [
        h.config_path(&format!("agents/{DB}.plist")),
        h.root().join(format!("Library/LaunchAgents/{DB}.plist")),
    ]
}

fn write_db_plists(h: &Harness) {
    for plist in db_plists(h) {
        std::fs::create_dir_all(plist.parent().unwrap()).unwrap();
        std::fs::write(&plist, "<plist/>").unwrap();
    }
}

fn booted_out(h: &Harness, label: &str) -> bool {
    calls(h)
        .iter()
        .any(|c| c.starts_with("bootout") && c.ends_with(&format!("/{label}")))
}

#[test]
fn watch_status_reports_a_loaded_watchdog_and_its_log_under_the_config_dir() {
    let h = harness();
    let out = h.run_with_env(&["watch", "status"], &[("LAUNCHCTL_PRINT", "running")]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}{}", text(&out.stderr));
    assert!(stdout.contains("Watchdog installed, looking"), "{stdout}");
    let log = h.config_path("logs/watchdog.log");
    assert!(
        stdout.contains(&format!("Log: {}\n", log.display())),
        "{stdout}"
    );
}

#[test]
fn watch_status_reports_a_watchdog_launchd_does_not_hold_as_not_installed() {
    let h = harness();
    let out = h.run(&["watch", "status"]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}{}", text(&out.stderr));
    assert!(stdout.contains("Watchdog not installed"), "{stdout}");
    assert!(!stdout.contains("Log: "), "{stdout}");
}

#[test]
fn watch_uninstall_removes_both_plists_and_boots_the_watchdog_out() {
    let h = harness();
    let install = h.run(&["watch", "install"]);
    assert_eq!(install.status.code(), Some(0), "{}", text(&install.stderr));
    let plists = [
        h.config_path(&format!("agents/{WATCHDOG}.plist")),
        h.root()
            .join(format!("Library/LaunchAgents/{WATCHDOG}.plist")),
    ];
    assert!(plists.iter().all(|p| p.exists()), "install wrote them");

    let out = h.run(&["watch", "uninstall"]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}{}", text(&out.stderr));
    assert!(stdout.contains("Watchdog removed"), "{stdout}");
    for plist in &plists {
        assert!(!plist.exists(), "{} was left behind", plist.display());
    }
    // Install's own reload is a bootout too, so look at what came after it
    let after_install = calls(&h)
        .into_iter()
        .skip_while(|c| !c.starts_with("bootstrap"));
    assert!(
        after_install
            .into_iter()
            .any(|c| c.starts_with("bootout") && c.ends_with(&format!("/{WATCHDOG}"))),
        "{:?}",
        calls(&h)
    );
}

#[test]
fn delete_removes_the_definition_and_its_login_copy_and_boots_the_job_out() {
    let h = harness();
    write_db_plists(&h);
    let out = h.run(&["delete", "db"]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}{}", text(&out.stderr));
    assert!(stdout.contains("Deleted db"), "{stdout}");
    for plist in db_plists(&h) {
        assert!(!plist.exists(), "{} was left behind", plist.display());
    }
    assert!(booted_out(&h, DB), "{:?}", calls(&h));
}

#[test]
fn stop_treats_a_job_launchd_cannot_find_as_already_stopped() {
    let h = harness();
    let out = h.run_with_env(
        &["stop", "db"],
        &[("LAUNCHCTL_BOOTOUT_FAILS", "Could not find service")],
    );
    let all = format!("{}{}", text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{all}");
    assert!(all.contains("db stopped"), "{all}");
}

#[test]
fn stop_treats_a_process_that_is_already_gone_as_stopped() {
    let h = harness();
    let out = h.run_with_env(
        &["stop", "db"],
        &[(
            "LAUNCHCTL_BOOTOUT_FAILS",
            "Boot-out failed: 3: No such process",
        )],
    );
    let all = format!("{}{}", text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{all}");
}

#[test]
fn stop_reports_launchds_words_when_the_bootout_fails_for_another_reason() {
    let h = harness();
    let out = h.run_with_env(
        &["stop", "db"],
        &[("LAUNCHCTL_BOOTOUT_FAILS", "Operation not permitted")],
    );
    assert_ne!(out.status.code(), Some(0), "{}", text(&out.stdout));
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("launchctl bootout failed: Operation not permitted"),
        "{stderr}"
    );
}

/// One `tools/call` of the MCP server, the `structuredContent` of its answer
fn mcp_status(h: &Harness, envs: &[(&str, &str)]) -> serde_json::Value {
    use std::io::Write;
    use std::process::Stdio;
    let call = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": "gtunnel_get_status", "arguments": {"name": "db"}},
    });
    let mut child = h
        .command(&["mcp"], envs)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gtunnel mcp");
    writeln!(child.stdin.take().unwrap(), "{call}").unwrap();
    let out = child.wait_with_output().expect("wait on mcp");
    let line = text(&out.stdout);
    let answer: serde_json::Value = serde_json::from_str(line.lines().next().unwrap_or("{}"))
        .unwrap_or_else(|e| panic!("{e}: {line}{}", text(&out.stderr)));
    answer["result"]["structuredContent"].clone()
}

#[test]
fn a_running_job_reports_its_pid_and_how_often_launchd_restarted_it() {
    let h = harness();
    let status = mcp_status(&h, &[("LAUNCHCTL_PRINT", "running")]);
    assert_eq!(status["status"], "running", "{status}");
    assert_eq!(status["pid"], 4242, "{status}");
    // Three runs is two restarts
    assert_eq!(status["restarts"], 2, "{status}");
}

#[test]
fn a_job_launchd_does_not_hold_has_no_pid_and_no_restarts() {
    let h = harness();
    let status = mcp_status(&h, &[]);
    assert_eq!(status["status"], "stopped", "{status}");
    assert!(status["pid"].is_null(), "{status}");
    assert_eq!(status["restarts"], 0, "{status}");
}

// Auto-start is the login copy in ~/Library/LaunchAgents: `--on` writes it,
// `--off` removes it, and neither loads or unloads the job
#[test]
fn autostart_writes_the_login_copy_and_off_removes_it() {
    let h = harness();
    let [_, agent] = db_plists(&h);

    let out = h.run(&["autostart", "db", "--on"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(text(&out.stdout).contains("db auto-start is on"));
    let body =
        std::fs::read_to_string(&agent).unwrap_or_else(|e| panic!("{}: {e}", agent.display()));
    assert!(body.contains(&format!("<string>{DB}</string>")), "{body}");

    let out = h.run(&["autostart", "db", "--off"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(text(&out.stdout).contains("db auto-start is off"));
    assert!(!agent.exists(), "the login copy is gone");

    let acted = calls(&h)
        .into_iter()
        .filter(|c| !c.starts_with("print"))
        .collect::<Vec<_>>();
    assert!(
        acted.is_empty(),
        "auto-start never loads or unloads: {acted:?}"
    );
}
