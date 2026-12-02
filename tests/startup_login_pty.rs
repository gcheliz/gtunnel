//! The startup login where it needs a terminal: the real binary in a
//! pseudo-terminal with a stub `gcloud`, so the prompt is asked and answered
//! the way a person meets it.
//!
//! `startup_login.rs` has no terminal and covers the paths that must hold
//! without one. Here are the three the harness cannot reach: a terminal on both
//! ends that offers a login, and a terminal on only one end, which must not.

mod common;

use common::{Harness, CONFIG};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Reached only when something is wrong, so a slow runner costs nothing.
const BOUND: Duration = Duration::from_secs(20);

/// Logged out until `auth login` runs, which logs in.
const STUB: &str = r#"#!/bin/sh
dir="$(dirname "$0")/../stub"
echo "$@" >> "$dir/calls"
case "$1 $2" in
  "auth print-access-token")
    if [ -f "$dir/logged-in" ]; then echo stub-token; exit 0; fi
    echo "ERROR: you do not currently have an active account selected" >&2
    exit 1
    ;;
  "auth login")
    touch "$dir/login-ran" "$dir/logged-in"
    exit 0
    ;;
esac
exit 0
"#;

struct Session {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    seen: Arc<Mutex<Vec<u8>>>,
    // Held so the pty outlives the child
    _master: Box<dyn portable_pty::MasterPty + Send>,
}

impl Session {
    /// `sh -c <script>` in a fresh pseudo-terminal with the harness's
    /// environment. The script decides which of stdin and stdout stay on it.
    fn start(h: &Harness, script: &str) -> Session {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 30,
                cols: 100,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open a pty");
        let mut cmd = CommandBuilder::new("sh");
        cmd.args(["-c", script]);
        cmd.env_clear();
        for (k, v) in h.env_pairs() {
            cmd.env(k, v);
        }
        cmd.env("GTUNNEL_BIN", env!("CARGO_BIN_EXE_gtunnel"));
        cmd.env("GTUNNEL_NO_DISCOVERY", "1");
        cmd.env("TERM", "xterm-256color");
        let child = pair.slave.spawn_command(cmd).expect("spawn");
        drop(pair.slave);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut reader = pair.master.try_clone_reader().expect("reader");
        let sink = seen.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                sink.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(&buf[..n]);
            }
        });
        Session {
            child,
            writer: pair.master.take_writer().expect("writer"),
            seen,
            _master: pair.master,
        }
    }

    fn screen(&self) -> String {
        let bytes = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn wait_for(&self, text: &str) {
        let start = Instant::now();
        while !self.screen().contains(text) {
            assert!(
                start.elapsed() < BOUND,
                "waited for {text:?}; the terminal showed:\n{}",
                self.screen()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn type_line(&mut self, line: &str) {
        self.writer.write_all(line.as_bytes()).expect("type");
        self.writer.flush().expect("flush");
    }

    /// The exit code, once the child has ended; a child still running at the
    /// bound is killed and fails the test with what it printed.
    fn exit_code(&mut self) -> u32 {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().expect("wait") {
                return status.exit_code();
            }
            if start.elapsed() >= BOUND {
                let _ = self.child.kill();
                panic!(
                    "still running after {BOUND:?}; the terminal showed:\n{}",
                    self.screen()
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn harness() -> Harness {
    Harness::build(&[("gcloud", STUB)], CONFIG, None)
}

fn logged_in(h: &Harness) -> bool {
    h.root().join("stub/login-ran").exists()
}

// `start nope` is past the gate once a token is minted, and then not found (3)
const BOTH_ON_A_TERMINAL: &str = r#"exec "$GTUNNEL_BIN" start nope"#;

#[test]
fn a_terminal_on_both_ends_offers_the_login_and_a_yes_runs_it() {
    let h = harness();
    let mut s = Session::start(&h, BOTH_ON_A_TERMINAL);
    s.wait_for("Do you want to log in now?");
    s.type_line("y\n");
    assert_eq!(
        s.exit_code(),
        3,
        "past the gate, then not found:\n{}",
        s.screen()
    );
    assert!(
        s.screen().contains("Starting `gcloud auth login`."),
        "{}",
        s.screen()
    );
    assert!(logged_in(&h), "the login never ran");
}

#[test]
fn a_no_to_the_login_prompt_ends_at_the_gate_without_a_login() {
    let h = harness();
    let mut s = Session::start(&h, BOTH_ON_A_TERMINAL);
    s.wait_for("Do you want to log in now?");
    s.type_line("n\n");
    assert_eq!(s.exit_code(), 4, "{}", s.screen());
    assert!(!logged_in(&h), "a no must not start a login");
    assert!(
        s.screen().contains("needs a logged-in Google account"),
        "{}",
        s.screen()
    );
}

#[test]
fn a_terminal_on_stdin_alone_is_not_a_place_to_log_in() {
    let h = harness();
    // The login prints a URL to read, so a redirected stdout is not a terminal
    let mut s = Session::start(&h, r#""$GTUNNEL_BIN" start nope > /dev/null 2>"$HOME/err""#);
    assert_eq!(s.exit_code(), 4, "{}", s.screen());
    assert!(!logged_in(&h));
    let err = std::fs::read_to_string(h.root().join("err")).unwrap_or_default();
    assert!(err.contains("needs a logged-in Google account"), "{err}");
    assert!(!s.screen().contains("Do you want to log in now?"));
}

#[test]
fn a_terminal_on_stdout_alone_is_not_a_place_to_log_in() {
    let h = harness();
    // The code is typed back, so a stdin that is not a terminal cannot answer
    let mut s = Session::start(&h, r#""$GTUNNEL_BIN" start nope < /dev/null"#);
    assert_eq!(s.exit_code(), 4, "{}", s.screen());
    assert!(!logged_in(&h));
    assert!(
        !s.screen().contains("Do you want to log in now?"),
        "{}",
        s.screen()
    );
}
