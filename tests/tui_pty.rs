//! The TUI driven the way a person drives it: the real `gtunnel demo` binary
//! in a pseudo-terminal, keys typed, the screen read back.
//!
//! The render tests in `src/tui/ui/tests.rs` draw `App` onto a `TestBackend`,
//! so they cannot see a key that never reaches the app, a panic on resize, or
//! a terminal left on the alternate screen after `q`. These tests exist for
//! exactly those, and for nothing about layout.

mod common;

use common::{Harness, CONFIG, LOGGED_IN_STUB, TUNNELS};
use portable_pty::{native_pty_system, CommandBuilder, ExitStatus, MasterPty, PtySize};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Generous on purpose: a bound is only reached when something is wrong, so a
/// slow CI runner costs nothing and a tight one makes the suite flaky.
const BOUND: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(20);

/// `Index(236)`, the selected row's background in `src/tui/theme.rs`. The only
/// thing on screen that marks the cursor row, so it is read from the cells.
const SELECTED_BG: u8 = 236;

/// A lock that survives another thread's panic. One failed assertion must show
/// as itself, not as a `PoisonError` in the reader thread that hides the screen.
fn relock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn nz(n: u16) -> std::num::NonZeroU16 {
    std::num::NonZeroU16::new(n).expect("a screen has at least one row and column")
}

struct Screen {
    master: Box<dyn MasterPty + Send>,
    /// Shared with the reader thread, which answers the terminal's queries
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    parser: Arc<Mutex<vt100::Parser>>,
    /// Every byte the child wrote, so the terminal-restore sequences can be
    /// checked even after the parser has acted on them.
    raw: Arc<Mutex<Vec<u8>>>,
    /// The demo's own root; a harness-backed screen's root is the harness's
    _home: Option<tempfile::TempDir>,
}

impl Screen {
    fn demo() -> Screen {
        let home = tempfile::tempdir().expect("temp dir");
        // `demo` needs no gcloud; an empty bin directory means a stray call
        // fails loudly instead of reaching a real one.
        let bin = home.path().join("bin");
        std::fs::create_dir(&bin).expect("bin dir");
        let envs = [
            ("HOME", home.path().display().to_string()),
            ("GTUNNEL_CONFIG_DIR", home.path().display().to_string()),
            ("GTUNNEL_NO_NOTIFY", "1".to_string()),
            ("PATH", bin.display().to_string()),
            ("TERM", "xterm-256color".to_string()),
        ];
        Screen::spawn(&["demo"], &envs, Some(home))
    }

    /// `gtunnel <args>` in a fresh pseudo-terminal with exactly `envs`, and
    /// the coverage profile path when the test process has one, so an
    /// instrumented child that quits through `main` is counted.
    fn spawn(args: &[&str], envs: &[(&str, String)], home: Option<tempfile::TempDir>) -> Screen {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 30,
                cols: 100,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open a pty");
        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_gtunnel"));
        cmd.args(args);
        cmd.env_clear();
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            cmd.env("LLVM_PROFILE_FILE", profile);
        }
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let child = pair.slave.spawn_command(cmd).expect("spawn gtunnel");
        drop(pair.slave);

        let parser = Arc::new(Mutex::new(vt100::Parser::new(nz(30), nz(100), 0)));
        let raw = Arc::new(Mutex::new(Vec::new()));
        let mut reader = pair.master.try_clone_reader().expect("pty reader");
        let writer: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(pair.master.take_writer().expect("pty writer")));
        {
            let (parser, raw, writer) = (parser.clone(), raw.clone(), writer.clone());
            thread::spawn(move || {
                let mut buf = [0u8; 4096];
                // Ends on EOF or on the EIO a closed pty gives on Linux
                while let Ok(n) = reader.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let asked = {
                        let mut raw = relock(&raw);
                        // A query split across two reads is still one query
                        let from = raw.len().saturating_sub(3);
                        raw.extend_from_slice(&buf[..n]);
                        raw[from..].windows(4).filter(|w| w == b"\x1b[6n").count()
                    };
                    relock(&parser).process(&buf[..n]);
                    // A terminal answers a cursor position query, and ratatui's
                    // `clear` waits for that answer; without one the app gives up
                    for _ in 0..asked {
                        let (row, col) = relock(&parser).screen().cursor_position();
                        let mut w = relock(&writer);
                        let _ = write!(w, "\x1b[{};{}R", row + 1, col + 1);
                        let _ = w.flush();
                    }
                }
            });
        }
        Screen {
            master: pair.master,
            writer,
            child,
            parser,
            raw,
            _home: home,
        }
    }

    /// The real TUI, `gtunnel` with no subcommand, run the way the harness
    /// runs any command, with discovery off so no stranger tunnel on the
    /// machine that runs the test reaches the list.
    fn tui(h: &Harness) -> Screen {
        let mut owned = h.env_pairs();
        owned.push(("GTUNNEL_NO_DISCOVERY".into(), "1".into()));
        owned.push(("TERM".into(), "xterm-256color".into()));
        let envs: Vec<(&str, String)> =
            owned.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
        Screen::spawn(&[], &envs, None)
    }

    fn press(&mut self, keys: &str) {
        let mut w = relock(&self.writer);
        w.write_all(keys.as_bytes()).expect("write keys");
        w.flush().expect("flush keys");
    }

    fn contents(&self) -> String {
        relock(&self.parser).screen().contents()
    }

    /// Polls the parsed screen until `text` is on it. A bounded poll, never a
    /// sleep standing in for synchronisation.
    fn wait_for(&self, text: &str) {
        self.wait_until(&format!("the text {text:?}"), |s| {
            s.contents().contains(text)
        });
    }

    fn wait_gone(&self, text: &str) {
        self.wait_until(&format!("{text:?} to leave the screen"), |s| {
            !s.contents().contains(text)
        });
    }

    fn wait_until(&self, what: &str, ok: impl Fn(&vt100::Screen) -> bool) {
        let start = Instant::now();
        loop {
            if ok(relock(&self.parser).screen()) {
                return;
            }
            assert!(
                start.elapsed() < BOUND,
                "waited {BOUND:?} for {what}; the screen was:\n{}",
                self.contents()
            );
            thread::sleep(POLL);
        }
    }

    /// The 1-based screen row of the first row holding `needle`, as an SGR mouse
    /// report counts, once it is there.
    fn row_of(&self, needle: &str) -> usize {
        self.wait_for(needle);
        row_with(relock(&self.parser).screen(), needle).expect("the text was just on screen")
    }

    fn resize(&self, rows: u16, cols: u16) {
        // The parser first: the app redraws the moment the pty changes size, and
        // bytes laid out for the new size must not be parsed at the old one
        relock(&self.parser)
            .screen_mut()
            .set_size(nz(rows), nz(cols));
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("resize the pty");
    }

    fn wait_exit(&mut self) -> ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().expect("poll the child") {
                return status;
            }
            assert!(
                start.elapsed() < BOUND,
                "gtunnel still running {BOUND:?} after the key; the screen was:\n{}",
                self.contents()
            );
            thread::sleep(POLL);
        }
    }

    fn raw_contains(&self, seq: &[u8]) -> bool {
        relock(&self.raw).windows(seq.len()).any(|w| w == seq)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        // The polite way out first, so an instrumented child leaves through
        // `main` and writes its coverage profile; the kill is the last resort,
        // so a failed assertion still leaves no TUI behind the test
        if matches!(self.child.try_wait(), Ok(None)) {
            {
                let mut w = relock(&self.writer);
                let _ = w.write_all(b"q");
                let _ = w.flush();
            }
            let start = Instant::now();
            while matches!(self.child.try_wait(), Ok(None))
                && start.elapsed() < Duration::from_secs(2)
            {
                thread::sleep(POLL);
            }
        }
        let _ = self.child.kill();
    }
}

/// A bounded poll on the raw stream: the reader thread may still be draining
/// when the child has already exited.
fn wait_raw(screen: &Screen, seq: &[u8], what: &str) {
    let start = Instant::now();
    while !screen.raw_contains(seq) {
        assert!(
            start.elapsed() < BOUND,
            "waited {BOUND:?} for {what} ({:?}) in the output",
            String::from_utf8_lossy(seq)
        );
        thread::sleep(POLL);
    }
}

/// The name on the row that carries the selection background, which is the
/// only thing on screen that marks the cursor row. Takes the parsed screen so a
/// `wait_until` predicate can call it while the parser is locked, so it never
/// panics: nothing may assert under that lock. The third
/// word is the name: the first two are the frame's border and the status dot.
fn selected_name(screen: &vt100::Screen) -> String {
    let rows: Vec<u16> = (0..screen.size().0.get())
        .filter(|&y| {
            screen
                .cell(y, 2)
                .is_some_and(|c| c.bgcolor() == vt100::Color::Idx(SELECTED_BG))
        })
        .collect();
    rows.first()
        .and_then(|&y| screen.rows(0, screen.size().1.get()).nth(y as usize))
        .and_then(|row| row.split_whitespace().nth(2).map(str::to_string))
        .unwrap_or_default()
}

#[test]
fn the_list_draws_with_the_demo_tunnels() {
    let s = Screen::demo();
    s.wait_for("TUNNELS (7)");
    for name in ["db", "redis", "pg-hosts"] {
        s.wait_for(name);
    }
    // A frame can arrive in more than one read, so the highlight is waited for
    s.wait_until("db to be the selected row", |screen| {
        selected_name(screen) == "db"
    });
}

#[test]
fn j_and_k_move_the_selection_between_rows() {
    let mut s = Screen::demo();
    s.wait_for("TUNNELS (7)");
    s.press("j");
    s.wait_until("redis to be the selected row", |screen| {
        selected_name(screen) == "redis"
    });
    s.press("j");
    s.wait_until("pg-hosts to be the selected row", |screen| {
        selected_name(screen) == "pg-hosts"
    });
    s.press("k");
    s.wait_until("redis to be the selected row again", |screen| {
        selected_name(screen) == "redis"
    });
}

#[test]
fn the_keymap_opens_on_question_mark_and_closes_on_escape() {
    let mut s = Screen::demo();
    s.wait_for("TUNNELS (7)");
    s.press("?");
    s.wait_for("Keys - gtunnel");
    s.press("\x1b");
    s.wait_gone("Keys - gtunnel");
    s.wait_for("TUNNELS (7)");
}

#[test]
fn the_add_chooser_opens_on_a_and_escape_cancels_it() {
    let mut s = Screen::demo();
    s.wait_for("TUNNELS (7)");
    s.press("a");
    s.wait_for("New tunnel");
    s.press("\x1b");
    s.wait_gone("New tunnel");
    s.wait_for("TUNNELS (7)");
}

#[test]
fn a_resize_redraws_and_the_app_keeps_answering() {
    let mut s = Screen::demo();
    s.wait_for("TUNNELS (7)");
    s.resize(40, 120);
    // The list's frame spans the whole new width only once it has redrawn
    s.wait_until("the list frame to span 120 columns", |screen| {
        screen
            .rows(0, 120)
            .any(|r| r.starts_with("\u{256d}") && r.chars().count() == 120)
    });
    s.resize(20, 70);
    s.wait_until("a redraw at 70 columns", |screen| {
        screen
            .rows(0, 120)
            .any(|r| r.starts_with("\u{256d}") && r.chars().count() == 70)
    });
    assert!(
        s.child.try_wait().expect("poll").is_none(),
        "the app died on resize"
    );
    s.press("?");
    s.wait_for("Keys - gtunnel");
}

#[test]
fn q_exits_zero_and_restores_the_terminal() {
    let mut s = Screen::demo();
    s.wait_for("TUNNELS (7)");
    // ratatui writes the hide-cursor sequence after the frame, so the frame can
    // be on screen a read before the cursor is hidden
    s.wait_until("the alternate screen with the cursor hidden", |screen| {
        screen.alternate_screen() && screen.hide_cursor()
    });
    s.press("q");
    let status = s.wait_exit();
    assert!(status.success(), "exit status {status:?}");
    wait_raw(&s, b"\x1b[?1049l", "leave-alternate-screen");
    wait_raw(&s, b"\x1b[?25h", "show-cursor");
    // The reader appends to the raw bytes before it parses them, so the parser
    // is waited on too, never read once
    s.wait_until("the main screen with the cursor shown", |screen| {
        !screen.alternate_screen() && !screen.hide_cursor()
    });
}

/// The 1-based row of the first screen row holding `needle`, as the SGR mouse
/// report counts it. Takes the parsed screen so a `wait_until` predicate can
/// call it under the lock.
fn row_with(screen: &vt100::Screen, needle: &str) -> Option<usize> {
    screen
        .rows(0, screen.size().1.get())
        .position(|r| r.contains(needle))
        .map(|i| i + 1)
}

/// An SGR (1006) mouse report. `64` is the wheel turning up, `65` down; the
/// column and row are 1-based, as a terminal writes them.
fn wheel(s: &mut Screen, button: u8, column: usize, row: usize) {
    s.press(&format!("\x1b[<{button};{column};{row}M"));
}

/// 80x24 is where the stacked layout starts to hide lines, and the one the
/// issue names: the demo's log for `db` is longer than the pane there.
fn at_80x24() -> Screen {
    let mut s = Screen::demo();
    s.wait_for("TUNNELS (7)");
    s.resize(24, 80);
    // Only an 80-column screen closes a pane in column 79: at 100 columns
    // "LOGS: DB" is already within the first 80, so waiting for it let a key
    // reach the app before it had laid out, and scrolled, the new size
    s.wait_until("a redraw at 80 columns", |screen| {
        (0..24).any(|y| {
            screen
                .cell(y, 79)
                .is_some_and(|c| c.contents() == "\u{256e}")
        }) && screen.rows(0, 80).any(|r| r.contains("LOGS: DB"))
    });
    // a Logs pane scrolled by nothing says nothing about newer lines
    s.press("\x1b[5~");
    s.wait_for("newer");
    s.press("\x1b[F");
    s.wait_gone("newer");
    s
}

#[test]
fn page_up_scrolls_logs_back_and_end_follows_the_newest_line_again() {
    let mut s = at_80x24();
    s.press("\x1b[5~");
    s.wait_until("the Logs title to count newer lines", |screen| {
        screen.contents().contains("\u{2193}") && screen.contents().contains("newer")
    });
    s.press("\x1b[6~");
    s.wait_gone("newer");
    s.press("\x1b[5~");
    s.wait_for("newer");
    // `G` is the other way home
    s.press("G");
    s.wait_gone("newer");
}

#[test]
fn the_wheel_over_logs_scrolls_it_and_over_the_list_moves_the_selection() {
    let mut s = at_80x24();
    let logs_row = s.row_of("LOGS: DB");
    // two rows under the title is inside the pane
    wheel(&mut s, 64, 10, logs_row + 2);
    s.wait_for("newer");
    wheel(&mut s, 65, 10, logs_row + 2);
    wheel(&mut s, 65, 10, logs_row + 2);
    s.wait_gone("newer");

    // the list: a notch down moves the selection like `j`
    let list_row = s.row_of("NAME");
    wheel(&mut s, 65, 10, list_row + 1);
    s.wait_until("redis to be the selected row", |screen| {
        selected_name(screen) == "redis"
    });
    wheel(&mut s, 64, 10, list_row + 1);
    s.wait_until("db to be the selected row", |screen| {
        selected_name(screen) == "db"
    });
}

#[test]
fn the_list_draws_a_scrollbar_at_80x24_with_the_demos_seven_tunnels() {
    let s = at_80x24();
    s.wait_until("the list scrollbar on the right border", |screen| {
        let column: String = (3..11)
            .filter_map(|y| screen.cell(y, 79).map(|c| c.contents().to_string()))
            .collect();
        column.contains('\u{25b2}') && column.contains('\u{25bc}')
    });
}

#[test]
fn the_mouse_is_captured_while_the_tui_runs_and_released_on_quit() {
    let mut s = Screen::demo();
    s.wait_for("TUNNELS (7)");
    wait_raw(&s, b"\x1b[?1000h", "enable-mouse-capture");
    wait_raw(&s, b"\x1b[?1006h", "enable-sgr-mouse");
    assert!(
        !s.raw_contains(b"\x1b[?1000l"),
        "capture was released while the TUI still runs"
    );
    // Any-motion tracking floods the input with reports, and a report split
    // across two reads is typed into the app as Esc and characters (issue 362)
    for motion in ["?1002h", "?1003h", "?1015h"] {
        assert!(
            !s.raw_contains(format!("\x1b[{motion}").as_bytes()),
            "{motion} asks the terminal to report mouse moves"
        );
    }
    s.press("q");
    let status = s.wait_exit();
    assert!(status.success(), "exit status {status:?}");
    wait_raw(&s, b"\x1b[?1000l", "disable-mouse-capture");
    wait_raw(&s, b"\x1b[?1006l", "disable-sgr-mouse");
    wait_raw(&s, b"\x1b[?1049l", "leave-alternate-screen");
    // The mouse goes before the screen does, so no report reaches a shell
    let raw = relock(&s.raw).clone();
    let at = |seq: &[u8]| raw.windows(seq.len()).rposition(|w| w == seq).unwrap();
    assert!(
        at(b"\x1b[?1000l") < at(b"\x1b[?1049l"),
        "capture released before the alternate screen is left"
    );
}

// A plain status was stored and drawn nowhere, so `s` on a running tunnel
// looked like a dead key. The pane block upper-cases its title.
#[test]
fn starting_a_running_tunnel_says_so_in_the_logs_title() {
    let mut s = Screen::demo();
    s.wait_for("TUNNELS (7)");
    s.wait_until("db to be the selected row", |screen| {
        selected_name(screen) == "db"
    });
    s.press("s");
    s.wait_for("DB IS ALREADY RUNNING");
}

/// Whether `pid` is gone within `bound`. Signal 0 sends nothing.
fn poll_gone(pid: i32, bound: Duration) -> bool {
    let start = Instant::now();
    loop {
        // SAFETY: signal 0 sends nothing; the pid is a child this test spawned.
        if unsafe { libc::kill(pid, 0) } != 0 {
            return true;
        }
        if start.elapsed() >= bound {
            return false;
        }
        thread::sleep(POLL);
    }
}

// A dropped screen ends its child: the polite `q` first, the kill after
#[test]
fn dropping_a_screen_leaves_no_gtunnel_behind() {
    let s = Screen::demo();
    s.wait_for("db");
    let pid = s.child.process_id().expect("a pid") as i32;
    drop(s);
    assert!(
        poll_gone(pid, BOUND),
        "gtunnel demo {pid} outlived its Screen"
    );
}

/// A launchd that knows no job, so every saved tunnel reads stopped
const EMPTY_LAUNCHD: &str = r#"#!/bin/sh
if [ "$1" = "print" ]; then
  echo "Could not find service" >&2
  exit 113
fi
exit 0
"#;

/// A systemd that runs no unit
const INACTIVE_SYSTEMD: &str = r#"#!/bin/sh
if [ "$1" = "show" ] || [ "$2" = "show" ]; then
  echo "ActiveState=inactive"
  echo "MainPID=0"
  echo "NRestarts=0"
fi
exit 0
"#;

/// The real TUI's harness: logged in, `db` saved, no service manager running
/// anything. `launchctl` and `systemctl` are the caller's, so a test can make
/// one refuse.
fn tui_harness(launchctl: &str, systemctl: &str) -> Harness {
    Harness::build(
        &[
            ("gcloud", LOGGED_IN_STUB),
            ("launchctl", launchctl),
            ("systemctl", systemctl),
        ],
        CONFIG,
        Some(TUNNELS),
    )
}

fn write_db_log(h: &Harness, text: &str) -> std::path::PathBuf {
    let logs = h.config_path("logs");
    std::fs::create_dir_all(&logs).expect("logs dir");
    let path = logs.join("demo-db.log");
    std::fs::write(&path, format!("{text}\n")).expect("write the log");
    path
}

#[test]
fn the_real_tui_lists_the_saved_tunnel_and_quits_zero() {
    let h = tui_harness(EMPTY_LAUNCHD, INACTIVE_SYSTEMD);
    let mut s = Screen::tui(&h);
    s.wait_for("TUNNELS (1)");
    s.wait_for("db");
    s.press("q");
    let status = s.wait_exit();
    assert!(status.success(), "exit status {status:?}");
    wait_raw(&s, b"\x1b[?1049l", "leave-alternate-screen");
}

#[test]
fn the_selected_tunnels_log_reaches_the_pane() {
    let h = tui_harness(EMPTY_LAUNCHD, INACTIVE_SYSTEMD);
    write_db_log(&h, "marker-line-7f3a");
    let s = Screen::tui(&h);
    s.wait_for("marker-line-7f3a");
}

#[test]
fn clearing_a_log_reports_in_the_status_line_and_empties_the_file() {
    let h = tui_harness(EMPTY_LAUNCHD, INACTIVE_SYSTEMD);
    let log = write_db_log(&h, "marker-line-7f3a");
    let mut s = Screen::tui(&h);
    s.wait_for("marker-line-7f3a");
    s.press("L");
    // A plain status is the Logs title's for its first seconds, upper-cased
    s.wait_for("DB LOG CLEARED");
    let after = std::fs::read_to_string(&log).expect("the log is still there");
    assert!(after.contains("log cleared"), "{after}");
    assert!(!after.contains("marker-line-7f3a"), "{after}");
}

#[test]
fn a_start_the_service_manager_refuses_lands_in_the_status_line() {
    let launchctl = r#"#!/bin/sh
case "$1" in
  print) echo "Could not find service" >&2; exit 113 ;;
  kickstart) echo "boom-kickstart" >&2; exit 1 ;;
esac
exit 0
"#;
    let systemctl = r#"#!/bin/sh
for a in "$@"; do
  case "$a" in
    start) echo "boom-kickstart" >&2; exit 1 ;;
    show) echo "ActiveState=inactive"; echo "MainPID=0"; echo "NRestarts=0"; exit 0 ;;
  esac
done
exit 0
"#;
    let h = tui_harness(launchctl, systemctl);
    let mut s = Screen::tui(&h);
    s.wait_for("TUNNELS (1)");
    s.wait_until("db to be the selected row", |screen| {
        selected_name(screen) == "db"
    });
    s.press("s");
    // The status is drawn in the Logs pane's title, which upper-cases it
    s.wait_for("BOOM-KICKSTART");
    s.press("?");
    s.wait_for("Keys - gtunnel");
}

/// `a`, the access mode, a name, then Enter: the add dialog's instance step,
/// the key path the render tests in `src/tui/tests.rs` take to `want_instances`
fn walk_to_the_instance_step(s: &mut Screen) {
    s.wait_for("TUNNELS (1)");
    s.press("a");
    s.wait_for("New tunnel");
    s.press("1");
    s.press("pg");
    s.press("\r");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_add_dialogs_instance_picker_lists_what_the_api_returns() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/projects/example-dev-1a2b/aggregated/instances"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "items": {"zones/europe-west1-b": {"instances": [{
                "name": "bastion",
                "status": "RUNNING",
                "zone": "https://www.googleapis.com/compute/v1/projects/example-dev-1a2b/zones/europe-west1-b",
            }]}}
        })))
        .mount(&server)
        .await;
    let h = tui_harness(EMPTY_LAUNCHD, INACTIVE_SYSTEMD).with_gcp(&server);
    let mut s = Screen::tui(&h);
    walk_to_the_instance_step(&mut s);
    s.wait_for("bastion");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_instance_list_the_api_refuses_says_so_in_the_dialog() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/projects/example-dev-1a2b/aggregated/instances"))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "error": {"code": 403, "message": "denied-7c1e", "status": "PERMISSION_DENIED"}
        })))
        .mount(&server)
        .await;
    let h = tui_harness(EMPTY_LAUNCHD, INACTIVE_SYSTEMD).with_gcp(&server);
    let mut s = Screen::tui(&h);
    walk_to_the_instance_step(&mut s);
    // `instances_failed`: the list's failure, and the way on without it
    // The dialog wraps the text, so its words are waited for one by one
    s.wait_for("Could not list instances");
    s.wait_for("denied-7c1e");
    s.wait_for("Type the instance");
}
