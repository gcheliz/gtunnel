// `update` where the network is not: a check that cannot reach GitHub, the
// background check a command starts when the cache is old, and the way back to
// the previous binary. Every request goes through a proxy that refuses at
// once, so no test reaches GitHub; the rollback runs on a copy of the binary
// in a directory of its own, so the binary cargo built is never replaced.
#![cfg(target_os = "linux")]

mod common;

use common::{poll, text, Harness, BOUND, LOGGED_IN_STUB};
use std::process::Output;

/// A loopback port nothing listens on, as a proxy that refuses every request
fn refusing_proxy() -> String {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    format!("http://127.0.0.1:{port}")
}

fn offline() -> Harness {
    let proxy = refusing_proxy();
    Harness::with_stub(LOGGED_IN_STUB)
        .with_env("HTTPS_PROXY", &proxy)
        .with_env("https_proxy", &proxy)
        .with_env("ALL_PROXY", &proxy)
        .with_env("NO_PROXY", "")
        .with_env("no_proxy", "")
}

fn cache(h: &Harness) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(h.config_path("update-check.json")).unwrap())
        .unwrap()
}

fn all_output(out: &Output) -> String {
    format!(
        "stdout: {}\nstderr: {}",
        text(&out.stdout),
        text(&out.stderr)
    )
}

#[test]
fn a_check_that_cannot_reach_github_fails_and_is_remembered_beside_what_was_known() {
    let h = offline();
    std::fs::write(
        h.config_path("update-check.json"),
        r#"{"latest_version":"99.0.0","checked_at":1000}"#,
    )
    .unwrap();
    let out = h.run(&["update", "--check"]);
    assert_ne!(out.status.code(), Some(0), "{}", all_output(&out));
    let stderr = text(&out.stderr);
    assert!(stderr.contains("Checking for updates..."), "{stderr}");
    assert!(
        stderr.contains("Failed to reach the GitHub API"),
        "{stderr}"
    );

    let known = cache(&h);
    assert_eq!(known["latest_version"], "99.0.0", "{known}");
    assert_eq!(known["checked_at"], 1000, "{known}");
    assert!(known["failed_at"].as_u64().unwrap() > 1000, "{known}");
}

#[test]
fn a_failed_first_check_leaves_a_cache_that_knows_no_release() {
    let h = offline();
    std::fs::remove_file(h.config_path("update-check.json")).unwrap();
    let out = h.run(&["update", "--check"]);
    assert_ne!(out.status.code(), Some(0), "{}", all_output(&out));
    let known = cache(&h);
    assert_eq!(known["latest_version"], "", "{known}");
    assert_eq!(known["checked_at"], 0, "{known}");
    assert!(known["failed_at"].as_u64().unwrap() > 0, "{known}");
}

#[test]
fn a_command_starts_a_check_in_the_background_when_the_cache_is_old() {
    let h = offline();
    std::fs::write(
        h.config_path("update-check.json"),
        r#"{"latest_version":"0.0.1","checked_at":1000}"#,
    )
    .unwrap();
    let out = h.run(&["list"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    // The detached check fails against the refusing proxy and says so in the cache
    assert!(
        poll(BOUND, || cache(&h)["failed_at"].is_u64()),
        "no background check ran: {}",
        cache(&h)
    );
}

#[test]
fn a_fresh_cache_starts_no_check() {
    let h = offline();
    let out = h.run(&["list"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert!(cache(&h)["failed_at"].is_null(), "{}", cache(&h));
}

// ---- the way back ----

/// A copy of the binary in a directory of its own, run with the harness's
/// environment
fn copy_of_binary(h: &Harness, beneath: &str) -> std::path::PathBuf {
    let dir = h.root().join(beneath);
    std::fs::create_dir_all(&dir).unwrap();
    let copy = dir.join("gtunnel");
    std::fs::copy(env!("CARGO_BIN_EXE_gtunnel"), &copy).unwrap();
    copy
}

fn run_copy(h: &Harness, exe: &std::path::Path, args: &[&str]) -> Output {
    let mut cmd = std::process::Command::new(exe);
    cmd.args(args).stdin(std::process::Stdio::null());
    for (k, v) in h.env_pairs() {
        cmd.env(k, v);
    }
    // A binary written a moment ago can still be open for writing in a child
    // another test forked, and exec says "text file busy" until that child execs
    for _ in 0..50 {
        match cmd.output() {
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            other => return other.unwrap(),
        }
    }
    cmd.output().unwrap()
}

#[test]
fn a_rollback_puts_the_previous_binary_back_once() {
    let h = Harness::with_stub(LOGGED_IN_STUB);
    let exe = copy_of_binary(&h, "install");
    let backup = exe.with_file_name("gtunnel.old");
    std::fs::write(&backup, "the previous version").unwrap();

    let out = run_copy(&h, &exe, &["update", "--rollback"]);
    assert_eq!(out.status.code(), Some(0), "{}", all_output(&out));
    assert!(
        text(&out.stderr).contains("Restored the previous version at"),
        "{}",
        all_output(&out)
    );
    assert_eq!(
        std::fs::read_to_string(&exe).unwrap(),
        "the previous version"
    );
    assert!(!backup.exists(), "the backup was not spent");

    // The restored file is not a program, so a second rollback is the copy's
    // own refusal: run it from another copy that has no backup
    let other = copy_of_binary(&h, "other");
    let out = run_copy(&h, &other, &["update", "--rollback"]);
    assert_ne!(out.status.code(), Some(0), "{}", all_output(&out));
    assert!(
        text(&out.stderr).contains("There is no previous version to restore"),
        "{}",
        all_output(&out)
    );
}

#[test]
fn a_homebrew_install_is_sent_to_brew_instead_of_rolled_back() {
    let h = Harness::with_stub(LOGGED_IN_STUB);
    let exe = copy_of_binary(&h, "Cellar/gtunnel/0.0.1/bin");
    let out = run_copy(&h, &exe, &["update", "--rollback"]);
    assert_ne!(out.status.code(), Some(0), "{}", all_output(&out));
    assert!(
        text(&out.stderr).contains("brew upgrade gtunnel"),
        "{}",
        all_output(&out)
    );
}
