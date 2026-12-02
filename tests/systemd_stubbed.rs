// The systemd glue against a stub `systemctl`, so the unit files and the verbs
// that follow them run as a person runs them and never reach the real service
// manager. HOME is the harness root, so units land in
// `<root>/.config/systemd/user/`, never in the developer's own. The stub
// records every call to `$STUB_DIR/systemctl.argv` and answers as the test
// asks through SYSTEMCTL_SHOW, SYSTEMCTL_ACTIVE, SYSTEMCTL_FAIL and
// SYSTEMCTL_MSG. The launchd twin is `launchd_stubbed.rs`.
#![cfg(target_os = "linux")]

mod common;

use common::{text, Harness, CONFIG, LOGGED_IN_STUB, TUNNELS};
use std::io::Write;
use std::process::{Command, Output, Stdio};

/// `systemd::WATCHDOG_LABEL`
const WATCHDOG: &str = "gtunnel-watchdog";

/// `daemon::platform_label("demo", "db")` for the tunnel TUNNELS holds
const DB: &str = "gtunnel-demo-db.service";

/// A gcloud that is not logged in. An `add` that names its zone then settles
/// for a warning instead of asking the Compute API, so no test reaches the
/// network.
const LOGGED_OUT: &str = "#!/bin/sh\necho 'ERROR: not logged in' >&2\nexit 1\n";

// `$2` is the verb: `$1` is always `--user`. A verb named by SYSTEMCTL_FAIL
// exits 1 with SYSTEMCTL_MSG on stderr; `show` and `is-active` answer from
// the environment, and every other verb succeeds quietly.
const SYSTEMCTL: &str = r#"#!/bin/sh
echo "$@" >> "$STUB_DIR/systemctl.argv"
verb="$2"
if [ -n "$SYSTEMCTL_FAIL" ] && [ "$SYSTEMCTL_FAIL" = "$verb" ]; then
  echo "${SYSTEMCTL_MSG:-stub refused}" >&2
  exit 1
fi
case "$verb" in
  show)
    if [ -n "$SYSTEMCTL_SHOW" ]; then
      printf '%s\n' "$SYSTEMCTL_SHOW"
    else
      echo "ActiveState=inactive"
    fi
    ;;
  is-active)
    if [ -n "$SYSTEMCTL_ACTIVE" ]; then
      echo active
    else
      echo inactive
      exit 3
    fi
    ;;
esac
exit 0
"#;

/// What `systemctl --user show` prints for a unit that is up, with a pid and
/// a restart count a person can read back
const SHOW_ACTIVE: &str = "ActiveState=active\nMainPID=4242\nNRestarts=3";

fn harness_with(gcloud: &str) -> Harness {
    Harness::build(
        &[("gcloud", gcloud), ("systemctl", SYSTEMCTL)],
        CONFIG,
        Some(TUNNELS),
    )
    .with_env("GTUNNEL_NO_DISCOVERY", "1")
}

fn harness() -> Harness {
    harness_with(LOGGED_IN_STUB)
}

fn units_dir(h: &Harness) -> std::path::PathBuf {
    h.root().join(".config/systemd/user")
}

fn unit(h: &Harness, name: &str) -> std::path::PathBuf {
    units_dir(h).join(name)
}

/// Every systemctl call so far, one line each, `--user` included
fn calls(h: &Harness) -> Vec<String> {
    std::fs::read_to_string(h.root().join("stub/systemctl.argv"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn index_of(calls: &[String], line: &str) -> usize {
    calls
        .iter()
        .position(|c| c == line)
        .unwrap_or_else(|| panic!("no call `{line}` in {calls:?}"))
}

fn read(path: &std::path::Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn all_output(out: &Output) -> String {
    format!(
        "stdout: {}\nstderr: {}",
        text(&out.stdout),
        text(&out.stderr)
    )
}

fn add_pg(h: &Harness) -> Output {
    h.run(&[
        "add",
        "pg",
        "10.0.0.10:5432",
        "--via",
        "bastion",
        "--zone",
        "europe-west1-b",
    ])
}

// ---- add, delete, stop, auto-start ----

#[test]
fn add_writes_the_unit_where_systemd_looks_and_reloads_before_it_enables() {
    let h = harness_with(LOGGED_OUT);
    let out = add_pg(&h);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));

    let body = read(&unit(&h, "gtunnel-demo-pg.service"));
    assert!(body.contains("ExecStart="), "{body}");
    let log = format!(
        "StandardOutput=append:{}",
        h.config_path("logs/demo-pg.log").display()
    );
    assert!(body.contains(&log), "{body}");
    assert_eq!(
        calls(&h),
        [
            "--user daemon-reload",
            "--user disable gtunnel-demo-pg.service"
        ],
        "a new tunnel does not start at login, and the reload comes first"
    );
}

#[test]
fn delete_stops_disables_and_removes_the_unit_then_reloads() {
    let h = harness_with(LOGGED_OUT);
    let out = add_pg(&h);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    let path = unit(&h, "gtunnel-demo-pg.service");
    assert!(path.exists());
    std::fs::remove_file(h.root().join("stub/systemctl.argv")).unwrap();

    let out = h.run(&["delete", "pg"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert!(!path.exists(), "the unit file outlived the tunnel");

    let calls = calls(&h);
    let stop = index_of(&calls, "--user stop gtunnel-demo-pg.service");
    let disable = index_of(&calls, "--user disable gtunnel-demo-pg.service");
    let reload = index_of(&calls, "--user daemon-reload");
    assert!(stop < disable, "{calls:?}");
    assert!(
        disable < reload,
        "the reload comes after the file is gone: {calls:?}"
    );
    let saved = std::fs::read_to_string(h.config_path("tunnels.toml")).unwrap();
    assert!(!saved.contains("name = \"pg\""), "{saved}");
}

#[test]
fn stop_asks_systemd_to_stop_the_unit_and_says_so() {
    let h = harness();
    let out = h.run(&["stop", "db"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert!(
        text(&out.stdout).contains("db stopped"),
        "{}",
        all_output(&out)
    );
    assert_eq!(calls(&h), [format!("--user stop {DB}")]);
}

#[test]
fn stopping_a_unit_that_is_not_loaded_counts_as_stopped() {
    let h = harness();
    let out = h.run_with_env(
        &["stop", "db"],
        &[
            ("SYSTEMCTL_FAIL", "stop"),
            (
                "SYSTEMCTL_MSG",
                "Failed to stop x.service: Unit x.service not loaded.",
            ),
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert!(
        text(&out.stdout).contains("db stopped"),
        "{}",
        all_output(&out)
    );
}

#[test]
fn a_stop_systemd_refuses_for_another_reason_fails_with_its_words() {
    let h = harness();
    let out = h.run_with_env(
        &["stop", "db"],
        &[
            ("SYSTEMCTL_FAIL", "stop"),
            ("SYSTEMCTL_MSG", "Failed to stop x.service: Access denied"),
        ],
    );
    assert_ne!(out.status.code(), Some(0), "{}", all_output(&out));
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("systemctl stop failed: Failed to stop x.service: Access denied"),
        "{stderr}"
    );
    assert!(
        !text(&out.stdout).contains("db stopped"),
        "{}",
        all_output(&out)
    );
}

#[test]
fn autostart_on_enables_the_unit_and_off_disables_it() {
    let h = harness();
    let out = h.run(&["autostart", "db", "--on"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert!(
        text(&out.stdout).contains("db auto-start is on"),
        "{}",
        all_output(&out)
    );
    assert_eq!(calls(&h), [format!("--user enable {DB}")]);

    let out = h.run(&["autostart", "db", "--off"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert!(
        text(&out.stdout).contains("db auto-start is off"),
        "{}",
        all_output(&out)
    );
    assert_eq!(
        calls(&h),
        [
            format!("--user enable {DB}"),
            format!("--user disable {DB}")
        ]
    );
}

// ---- runtime facts ----

/// One `tools/call` through `gtunnel mcp`, the surface that shows a pid and a
/// restart count from the service manager's own answer
fn mcp_status(h: &Harness, show: &str) -> serde_json::Value {
    let call = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": "gtunnel_get_status", "arguments": {"name": "db"}},
    });
    let mut child = h
        .command(&["mcp"], &[("SYSTEMCTL_SHOW", show)])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gtunnel mcp");
    {
        let mut stdin = child.stdin.take().expect("piped stdin");
        writeln!(stdin, "{call}").unwrap();
    }
    let out = child.wait_with_output().expect("wait on mcp");
    let line = text(&out.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    let reply: serde_json::Value =
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {}", all_output(&out)));
    reply["result"]["structuredContent"].clone()
}

#[test]
fn a_running_unit_reports_the_pid_and_restart_count_systemd_gives() {
    let h = harness();
    let status = mcp_status(&h, SHOW_ACTIVE);
    assert_eq!(status["status"], "running", "{status}");
    assert_eq!(status["pid"], 4242, "{status}");
    assert_eq!(status["restarts"], 3, "{status}");
    assert!(
        calls(&h).contains(&format!(
            "--user show -p ActiveState,MainPID,NRestarts {DB}"
        )),
        "{:?}",
        calls(&h)
    );
}

#[test]
fn a_stopped_unit_has_no_pid_and_no_restarts() {
    let h = harness();
    let status = mcp_status(&h, "ActiveState=inactive\nMainPID=0\nNRestarts=0");
    assert_eq!(status["status"], "stopped", "{status}");
    assert!(status["pid"].is_null(), "{status}");
    assert_eq!(status["restarts"], 0, "{status}");
}

// ---- the watchdog ----

#[test]
fn watch_install_writes_both_units_and_enables_the_timer_after_a_reload() {
    let h = harness();
    let out = h.run(&["watch", "install"]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert!(stdout.contains("Watchdog installed:"), "{stdout}");
    let log = h.config_path("logs/watchdog.log");
    assert!(
        stdout.contains(&format!("Log: {}", log.display())),
        "{stdout}"
    );

    let service = read(&unit(&h, &format!("{WATCHDOG}.service")));
    let timer = read(&unit(&h, &format!("{WATCHDOG}.timer")));
    let binary = std::fs::canonicalize(env!("CARGO_BIN_EXE_gtunnel")).unwrap();
    let names = service.contains(&*binary.to_string_lossy())
        || service.contains(env!("CARGO_BIN_EXE_gtunnel"));
    assert!(
        names,
        "the service does not run the test binary:\n{service}"
    );
    assert!(
        service.contains(&format!("StandardOutput=append:{}", log.display())),
        "{service}"
    );
    assert!(
        timer.contains(&format!("Unit={WATCHDOG}.service")),
        "{timer}"
    );

    let calls = calls(&h);
    let reload = index_of(&calls, "--user daemon-reload");
    let enable = index_of(&calls, &format!("--user enable --now {WATCHDOG}.timer"));
    assert!(reload < enable, "{calls:?}");
    assert!(
        !calls
            .iter()
            .any(|c| c.contains(&format!("{WATCHDOG}.service"))),
        "only the timer is enabled: {calls:?}"
    );
}

#[test]
fn a_refused_enable_fails_the_watchdog_install_with_systemds_words() {
    let h = harness();
    let out = h.run_with_env(
        &["watch", "install"],
        &[
            ("SYSTEMCTL_FAIL", "enable"),
            ("SYSTEMCTL_MSG", "Failed to enable unit: boom"),
        ],
    );
    assert_ne!(out.status.code(), Some(0), "{}", all_output(&out));
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("systemctl enable failed: Failed to enable unit: boom"),
        "{stderr}"
    );
    assert!(
        !text(&out.stdout).contains("Watchdog installed:"),
        "{}",
        all_output(&out)
    );
}

#[test]
fn watch_uninstall_disables_the_timer_and_removes_both_units() {
    let h = harness();
    let out = h.run(&["watch", "install"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    let service = unit(&h, &format!("{WATCHDOG}.service"));
    let timer = unit(&h, &format!("{WATCHDOG}.timer"));
    assert!(service.exists() && timer.exists());
    std::fs::remove_file(h.root().join("stub/systemctl.argv")).unwrap();

    let out = h.run(&["watch", "uninstall"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert!(
        text(&out.stdout).contains("Watchdog removed"),
        "{}",
        all_output(&out)
    );
    assert!(!service.exists(), "the service unit was left behind");
    assert!(!timer.exists(), "the timer unit was left behind");

    let calls = calls(&h);
    let disable = index_of(&calls, &format!("--user disable --now {WATCHDOG}.timer"));
    let reload = index_of(&calls, "--user daemon-reload");
    assert!(disable < reload, "{calls:?}");
}

#[test]
fn watch_status_reads_whether_the_timer_is_active() {
    let h = harness();
    let out = h.run_with_env(&["watch", "status"], &[("SYSTEMCTL_ACTIVE", "1")]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert!(
        stdout.contains("Watchdog installed, looking at every tunnel"),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!(
            "Log: {}",
            h.config_path("logs/watchdog.log").display()
        )),
        "{stdout}"
    );
    assert_eq!(calls(&h), [format!("--user is-active {WATCHDOG}.timer")]);

    let out = h.run(&["watch", "status"]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert!(stdout.contains("Watchdog not installed"), "{stdout}");
    assert!(!stdout.contains("Watchdog installed"), "{stdout}");
}

// ---- a definition behind this binary ----

/// A command run with no GTUNNEL_CONFIG_DIR, because the pass that rewrites a
/// stale definition skips itself for a throwaway one. The configuration is
/// the default `~/.gtunnel`, which is inside the harness root with the HOME
/// the harness sets, and XDG_CONFIG_HOME is pinned there too so a developer's
/// own never decides it.
fn run_default_config(h: &Harness, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd: Command = h.command(args, envs);
    cmd.env_remove("GTUNNEL_CONFIG_DIR")
        .env("XDG_CONFIG_HOME", h.root().join(".config"));
    cmd.output().expect("run gtunnel")
}

/// The `demo` account and its tunnel in `~/.gtunnel`, and a unit for it that
/// names a program that does not exist: behind whatever this binary writes
fn with_stale_unit(h: &Harness) -> std::path::PathBuf {
    let dir = h.root().join(".gtunnel");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), CONFIG).unwrap();
    std::fs::write(dir.join("tunnels.toml"), TUNNELS).unwrap();
    std::fs::create_dir_all(units_dir(h)).unwrap();
    let path = unit(h, DB);
    std::fs::write(
        &path,
        "[Service]\nExecStart=/nonexistent/gtunnel __supervise\n",
    )
    .unwrap();
    path
}

#[test]
fn a_running_tunnel_behind_this_version_is_rewritten_then_restarted() {
    let h = harness();
    let path = with_stale_unit(&h);
    let out = run_default_config(&h, &["list"], &[("SYSTEMCTL_SHOW", SHOW_ACTIVE)]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains(&format!("gtunnel: reinstalled {DB} to match this version")),
        "{stderr}"
    );

    let body = read(&path);
    assert!(
        body.contains("Restart=on-failure"),
        "the unit was not rewritten:\n{body}"
    );
    assert!(!body.contains("/nonexistent/gtunnel"), "{body}");

    let calls = calls(&h);
    let reload = index_of(&calls, "--user daemon-reload");
    let disable = index_of(&calls, &format!("--user disable {DB}"));
    let restart = index_of(&calls, &format!("--user restart {DB}"));
    assert!(reload < disable, "{calls:?}");
    assert!(
        disable < restart,
        "the restart comes after the rewrite: {calls:?}"
    );
}

#[test]
fn a_restart_systemd_refuses_is_reported_with_its_words() {
    let h = harness();
    with_stale_unit(&h);
    let out = run_default_config(
        &h,
        &["list"],
        &[
            ("SYSTEMCTL_SHOW", SHOW_ACTIVE),
            ("SYSTEMCTL_FAIL", "restart"),
            ("SYSTEMCTL_MSG", "Job for x.service failed"),
        ],
    );
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("could not restart it: systemctl restart failed: Job for x.service failed"),
        "{stderr}"
    );
    assert!(
        stderr.contains("`gtunnel restart db` retries it"),
        "{stderr}"
    );
}

#[test]
fn a_restart_systemd_accepts_is_not_reported_as_a_failure() {
    let h = harness();
    with_stale_unit(&h);
    let out = run_default_config(&h, &["list"], &[("SYSTEMCTL_SHOW", SHOW_ACTIVE)]);
    let stderr = text(&out.stderr);
    assert!(!stderr.contains("could not restart"), "{stderr}");
    assert!(!stderr.contains("restart failed"), "{stderr}");
}
