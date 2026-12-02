//! What the dispatcher says around a command, beyond the command's own output:
//! the update hint after it, the note about a migrated config before it, and
//! the refusal of a bad `GTUNNEL_*` value by name.

mod common;

use common::{Harness, LOGGED_IN_STUB};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use std::fs;
use std::io::Read;
use std::process::Output;

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A cache that says a far newer release exists, fresh enough that no check is
/// started to refresh it.
fn announce_a_release(h: &Harness) {
    fs::write(
        h.config_path("update-check.json"),
        r#"{"latest_version":"99.0.0","checked_at":99999999999}"#,
    )
    .unwrap();
}

#[test]
fn a_command_that_ran_is_followed_by_the_hint_that_a_release_exists() {
    let h = Harness::with_stub(LOGGED_IN_STUB);
    announce_a_release(&h);
    let out = h.run(&["list"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("gtunnel v99.0.0 is available"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn the_completion_script_leaves_the_hint_out() {
    let h = Harness::with_stub(LOGGED_IN_STUB);
    announce_a_release(&h);
    let out = h.run(&["completions", "bash"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!stderr(&out).contains("is available"), "{}", stderr(&out));
}

#[test]
fn a_bad_value_in_the_environment_is_refused_by_name_before_the_command_runs() {
    let h = Harness::with_stub(LOGGED_IN_STUB);
    let out = h.run_with_env(&["list"], &[("GTUNNEL_START_DEADLINE", "soon-ish")]);
    assert!(!out.status.success(), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("GTUNNEL_START_DEADLINE"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn a_config_migrated_by_this_run_is_announced_to_a_terminal_and_only_to_one() {
    let h = Harness::with_stub(LOGGED_IN_STUB);
    // Written before the version marker, so loading it migrates it
    let piped = h.run(&["account", "list"]);
    assert!(piped.status.success(), "{}", stderr(&piped));
    assert!(
        !stderr(&piped).contains("notifications are now off by default"),
        "a pipe is a log, not a person: {}",
        stderr(&piped)
    );

    // The first run saved the file at the current version, so write it old again
    fs::write(h.config_path("config.toml"), common::CONFIG).unwrap();
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 30,
            cols: 200,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open a pty");
    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_gtunnel"));
    cmd.args(["account", "list"]);
    cmd.env_clear();
    for (k, v) in h.env_pairs() {
        cmd.env(k, v);
    }
    let mut child = pair.slave.spawn_command(cmd).expect("spawn in the pty");
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().expect("reader");
    let mut screen = String::new();
    let mut buf = [0u8; 4096];
    // The read ends with an error once the child is gone and the slave closed
    while let Ok(n) = reader.read(&mut buf) {
        if n == 0 {
            break;
        }
        screen.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
    let status = child.wait().expect("wait");
    assert!(status.success(), "{screen}");
    assert!(
        screen.contains("notifications are now off by default"),
        "{screen}"
    );
}
