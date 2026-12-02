// The refresh that runs before a command, end to end against a stub
// `launchctl`: an installed definition that is behind is rewritten, the job is
// restarted or left alone, and the line a person reads on stderr says which.
//
// `refresh_installed` returns at once when GTUNNEL_CONFIG_DIR is set, which the
// harness always does, so these runs unset it and let the binary find its
// configuration the way an installed one does: `$HOME/.gtunnel`, with HOME the
// harness root. Nothing here reaches the real `~/.gtunnel`,
// `~/Library/LaunchAgents` or launchd: the stub `launchctl` is first on PATH
// and every test asserts through its record, which would be empty if the real
// one had run.
#![cfg(target_os = "macos")]

mod common;

use std::path::PathBuf;
use std::process::Output;

use common::{text, Harness, CONFIG, LOGGED_IN_STUB, TUNNELS};

/// An account of its own, so a tunnel label is unlikely to be one a real
/// launchd domain holds: `daemon::platform_label("refresh", "db")`. The
/// watchdog's label is fixed, so for it the stub on PATH is the only guard.
const LABEL: &str = "com.gtunnel.refresh.db";
const WATCHDOG: &str = "com.gtunnel.watchdog";
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Records every call. `print` answers `state = running` when the test asks
/// through LAUNCHCTL_PRINT, and a start can be made to fail through
/// LAUNCHCTL_KICKSTART_FAILS, the call whose status `start` reports.
const LAUNCHCTL: &str = r#"#!/bin/sh
echo "$@" >> "$STUB_DIR/launchctl.argv"
case "$1" in
  print)
    if [ "$LAUNCHCTL_PRINT" = running ]; then
      printf '\tstate = running\n\tpid = 4242\n'
      exit 0
    fi
    echo "Could not find service" >&2
    exit 113
    ;;
  kickstart)
    if [ -n "$LAUNCHCTL_KICKSTART_FAILS" ]; then
      echo "Kickstart failed: 5" >&2
      exit 5
    fi
    ;;
esac
exit 0
"#;

/// One client connected to the tunnel's local port when LSOF_BUSY is set, none
/// otherwise, in the shape `lsof -nP -iTCP:<port> -sTCP:ESTABLISHED` prints
const LSOF: &str = r#"#!/bin/sh
if [ -n "$LSOF_BUSY" ]; then
  echo "COMMAND PID USER FD TYPE DEVICE SIZE/OFF NODE NAME"
  echo "ssh 4242 you 5u IPv4 0x1 0t0 TCP 127.0.0.1:15432->127.0.0.1:50000 (ESTABLISHED)"
fi
exit 0
"#;

fn harness() -> Harness {
    let h = Harness::build(
        &[
            ("gcloud", LOGGED_IN_STUB),
            ("launchctl", LAUNCHCTL),
            ("lsof", LSOF),
        ],
        &CONFIG.replace("demo", "refresh"),
        Some(&TUNNELS.replace("demo", "refresh")),
    );
    // Where the binary looks once GTUNNEL_CONFIG_DIR is unset
    let dir = h.root().join(".gtunnel");
    std::fs::create_dir_all(&dir).unwrap();
    for file in ["config.toml", "tunnels.toml", "update-check.json"] {
        std::fs::copy(h.config_path(file), dir.join(file)).unwrap();
    }
    h
}

fn gtunnel_dir(h: &Harness) -> PathBuf {
    h.root().join(".gtunnel")
}

fn plist(h: &Harness, label: &str) -> PathBuf {
    gtunnel_dir(h).join(format!("agents/{label}.plist"))
}

fn marker(h: &Harness, label: &str) -> PathBuf {
    gtunnel_dir(h).join(format!("run/{label}.restart-pending"))
}

fn exe() -> String {
    env!("CARGO_BIN_EXE_gtunnel").to_string()
}

/// What an older gtunnel wrote: the right program, and none of the flags this
/// one adds
fn stale(label: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n<dict>\n\
         <key>Label</key>\n<string>{label}</string>\n<key>ProgramArguments</key>\n<array>\n\
         <string>{}</string>\n<string>__supervise</string>\n</array>\n</dict>\n</plist>\n",
        exe()
    )
}

/// The same definition with a stamp from another gtunnel
fn stamped_by(version: &str, label: &str) -> String {
    stale(label).replace(
        "</array>\n</dict>",
        &format!(
            "</array>\n<key>EnvironmentVariables</key>\n<dict>\n\
             <key>GTUNNEL_DEFINITION_VERSION</key>\n<string>{version}</string>\n</dict>\n</dict>"
        ),
    )
}

fn install(h: &Harness, label: &str, body: &str) {
    let path = plist(h, label);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

/// Every command refreshes first; `list` is the cheapest one that does
fn list(h: &Harness, envs: &[(&str, &str)]) -> Output {
    let out = h
        .command(&["list"], envs)
        .env_remove("GTUNNEL_CONFIG_DIR")
        .output()
        .expect("run gtunnel");
    // `list` always asks launchd about the tunnel, so a run with no `print`
    // in the stub's record is a run the real launchctl answered
    let record = std::fs::read_to_string(h.root().join("stub/launchctl.argv")).unwrap_or_default();
    assert!(
        record.lines().any(|l| l.starts_with("print")),
        "the stub launchctl was not the one called: {record:?}"
    );
    out
}

fn running() -> [(&'static str, &'static str); 1] {
    [("LAUNCHCTL_PRINT", "running")]
}

/// The service-manager calls that act, not the ones that only ask
fn actions(h: &Harness) -> Vec<String> {
    std::fs::read_to_string(h.root().join("stub/launchctl.argv"))
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.starts_with("print"))
        .map(str::to_string)
        .collect()
}

fn verbs(calls: &[String]) -> Vec<&str> {
    calls
        .iter()
        .map(|c| c.split_whitespace().next().unwrap_or_default())
        .collect()
}

fn reinstalled(out: &Output) -> bool {
    text(&out.stderr).contains("reinstalled")
}

#[test]
fn a_stale_definition_is_rewritten_restarted_and_reported_once() {
    let h = harness();
    install(&h, LABEL, &stale(LABEL));
    let out = list(&h, &running());
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "gtunnel: reinstalled {LABEL} to match this version"
        )),
        "{stderr}"
    );
    let rewritten = std::fs::read_to_string(plist(&h, LABEL)).unwrap();
    assert!(rewritten.contains("--crash-marker"), "{rewritten}");
    assert!(rewritten.contains(VERSION), "{rewritten}");
    // The new argv is only read after an unload and a load
    let calls = actions(&h);
    assert_eq!(
        verbs(&calls),
        ["bootout", "bootstrap", "kickstart"],
        "{calls:?}"
    );
    assert!(calls[0].ends_with(LABEL), "{calls:?}");
    assert!(
        calls[1].ends_with(&format!("agents/{LABEL}.plist")),
        "{calls:?}"
    );
    assert!(
        !marker(&h, LABEL).exists(),
        "a restart that went through leaves no marker"
    );

    // The next command has nothing left to do and says nothing
    let again = list(&h, &running());
    assert!(!reinstalled(&again), "{}", text(&again.stderr));
    assert_eq!(actions(&h), calls, "no second restart");
    assert_eq!(
        std::fs::read_to_string(plist(&h, LABEL)).unwrap(),
        rewritten
    );
}

#[test]
fn a_stopped_tunnel_is_rewritten_and_stays_stopped() {
    let h = harness();
    install(&h, LABEL, &stale(LABEL));
    let out = list(&h, &[]);
    assert!(reinstalled(&out), "{}", text(&out.stderr));
    let rewritten = std::fs::read_to_string(plist(&h, LABEL)).unwrap();
    assert!(rewritten.contains("--crash-marker"), "{rewritten}");
    assert!(actions(&h).is_empty(), "{:?}", actions(&h));
}

#[test]
fn a_tunnel_with_a_client_connected_is_rewritten_but_not_restarted() {
    let h = harness();
    install(&h, LABEL, &stale(LABEL));
    let out = list(&h, &[("LAUNCHCTL_PRINT", "running"), ("LSOF_BUSY", "1")]);
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains("gtunnel: db was rewritten but not restarted, it has 1 open connection;"),
        "{stderr}"
    );
    assert!(stderr.contains("`gtunnel restart db`"), "{stderr}");
    let rewritten = std::fs::read_to_string(plist(&h, LABEL)).unwrap();
    assert!(rewritten.contains("--crash-marker"), "{rewritten}");
    assert!(actions(&h).is_empty(), "{:?}", actions(&h));
    assert!(!marker(&h, LABEL).exists());
}

#[test]
fn a_restart_that_fails_is_reported_and_the_next_command_finishes_it() {
    let h = harness();
    install(&h, LABEL, &stale(LABEL));
    let out = list(
        &h,
        &[
            ("LAUNCHCTL_PRINT", "running"),
            ("LAUNCHCTL_KICKSTART_FAILS", "1"),
        ],
    );
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains(&format!(
            "gtunnel: reinstalled {LABEL} but could not restart it:"
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains("`gtunnel restart db` retries it"),
        "{stderr}"
    );
    // The file is current, so only the marker remembers the unfinished work
    assert!(marker(&h, LABEL).exists());
    let written = std::fs::read_to_string(plist(&h, LABEL)).unwrap();
    assert!(written.contains("--crash-marker"), "{written}");
    let before = actions(&h).len();

    let next = list(&h, &running());
    let stderr = text(&next.stderr);
    assert!(
        stderr.contains(&format!(
            "gtunnel: reinstalled {LABEL} to match this version"
        )),
        "{stderr}"
    );
    assert!(!marker(&h, LABEL).exists());
    let calls = actions(&h);
    assert_eq!(
        verbs(&calls[before..]),
        ["bootout", "bootstrap", "kickstart"],
        "{calls:?}"
    );
    assert_eq!(
        std::fs::read_to_string(plist(&h, LABEL)).unwrap(),
        written,
        "the retry does not write again"
    );
}

#[test]
fn a_marker_left_by_a_tunnel_that_is_not_installed_is_dropped() {
    let h = harness();
    let path = marker(&h, LABEL);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "").unwrap();
    let out = list(&h, &running());
    assert!(!reinstalled(&out), "{}", text(&out.stderr));
    assert!(
        !path.exists(),
        "it would restart whichever tunnel took the name"
    );
    assert!(actions(&h).is_empty(), "{:?}", actions(&h));
    assert!(!plist(&h, LABEL).exists(), "nothing was installed for it");
}

#[test]
fn a_definition_written_by_a_newer_gtunnel_is_left_alone_and_said_once() {
    let h = harness();
    let newer = stamped_by("999.0.0", LABEL);
    install(&h, LABEL, &newer);
    let out = list(&h, &running());
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains(&format!(
            "gtunnel: services were written by gtunnel 999.0.0; this is {VERSION}"
        )),
        "{stderr}"
    );
    assert!(!reinstalled(&out), "{stderr}");
    assert_eq!(std::fs::read_to_string(plist(&h, LABEL)).unwrap(), newer);
    assert!(actions(&h).is_empty(), "{:?}", actions(&h));
    let told = gtunnel_dir(&h).join("run/definitions-newer");
    assert_eq!(std::fs::read_to_string(&told).unwrap().trim(), "999.0.0");

    let again = list(&h, &running());
    assert!(
        !text(&again.stderr).contains("services were written by"),
        "said once per version: {}",
        text(&again.stderr)
    );

    // Once nothing newer is installed the memory goes, so a later downgrade is news
    install(&h, LABEL, &stamped_by(VERSION, LABEL));
    list(&h, &[]);
    assert!(!told.exists());
}

#[test]
fn a_command_that_cannot_take_the_refresh_lock_leaves_the_definitions_alone() {
    let h = harness();
    install(&h, LABEL, &stale(LABEL));
    let lock_path = gtunnel_dir(&h).join("refresh.lock");
    let held = std::fs::File::create(&lock_path).unwrap();
    held.lock().unwrap();
    let out = list(&h, &running());
    assert!(!reinstalled(&out), "{}", text(&out.stderr));
    assert_eq!(
        std::fs::read_to_string(plist(&h, LABEL)).unwrap(),
        stale(LABEL)
    );
    assert!(actions(&h).is_empty(), "{:?}", actions(&h));

    // The lock was the only thing in the way
    drop(held);
    let out = list(&h, &running());
    assert!(reinstalled(&out), "{}", text(&out.stderr));
}

#[test]
fn a_definition_naming_a_program_that_is_gone_is_rewritten() {
    let h = harness();
    install(&h, LABEL, &stale(LABEL));
    list(&h, &[]);
    let current = std::fs::read_to_string(plist(&h, LABEL)).unwrap();
    assert!(current.contains(&exe()), "{current}");
    let moved = current.replace(&exe(), "/nonexistent/gtunnel-moved");
    std::fs::write(plist(&h, LABEL), &moved).unwrap();

    let out = list(&h, &[]);
    assert!(reinstalled(&out), "{}", text(&out.stderr));
    let repaired = std::fs::read_to_string(plist(&h, LABEL)).unwrap();
    assert!(!repaired.contains("nonexistent"), "{repaired}");
    assert!(repaired.contains(&exe()), "{repaired}");
}

#[test]
fn a_stale_watchdog_is_rewritten_reloaded_and_then_left_alone() {
    let h = harness();
    let old = stale(WATCHDOG);
    install(&h, WATCHDOG, &old);
    let out = list(&h, &[]);
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains(&format!(
            "gtunnel: reinstalled {WATCHDOG} to match this version"
        )),
        "{stderr}"
    );
    // Both copies, as `watch install` writes them
    for path in [
        plist(&h, WATCHDOG),
        h.root()
            .join(format!("Library/LaunchAgents/{WATCHDOG}.plist")),
    ] {
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("--once"), "{}: {body}", path.display());
    }
    let calls = actions(&h);
    assert_eq!(verbs(&calls), ["bootout", "bootstrap"], "{calls:?}");
    assert!(
        calls[1].ends_with(&format!("agents/{WATCHDOG}.plist")),
        "{calls:?}"
    );

    let again = list(&h, &[]);
    assert!(!reinstalled(&again), "{}", text(&again.stderr));
    assert_eq!(actions(&h), calls, "no second reload");
}

#[test]
fn a_watchdog_that_was_never_installed_is_not_installed_by_a_command() {
    let h = harness();
    let out = list(&h, &[]);
    assert!(!reinstalled(&out), "{}", text(&out.stderr));
    assert!(!plist(&h, WATCHDOG).exists());
    assert!(!h
        .root()
        .join(format!("Library/LaunchAgents/{WATCHDOG}.plist"))
        .exists());
    assert!(actions(&h).is_empty(), "{:?}", actions(&h));
}
