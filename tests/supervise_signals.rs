// `__supervise` driven through the real binary. What these prove is what the
// service manager sees: a stop is answered at once wherever the supervisor
// is, and a gcloud that dies leaves nothing holding the port.
//
// Every wait is a bounded poll on the condition; a sleep never stands in for
// one, so a slow machine costs time and not a flake.

mod common;

use common::{alive, poll};
use std::fs;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(15);

struct Supervisor {
    child: Child,
    _dir: Option<tempfile::TempDir>,
    dir: std::path::PathBuf,
}

impl Supervisor {
    // The draw is pinned to 0, so the first start and every backoff are
    // instant, unless the test is about the wait itself
    fn start(script: &str, extra: &[&str]) -> Self {
        Self::start_pinned(script, extra, "0")
    }

    fn start_pinned(script: &str, extra: &[&str], jitter: &str) -> Self {
        Self::start_env(script, extra, jitter, &[])
    }

    fn start_env(script: &str, extra: &[&str], jitter: &str, env: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().to_path_buf();
        let mut sup = Self::spawn(&path, script, extra, jitter, env, &[]);
        sup._dir = Some(dir);
        sup
    }

    // A supervisor whose gcloud fails the way an offline one does, started as
    // `gtunnel start` would (the asked marker excuses it from the start
    // spread)
    fn start_offline(jitter: &str, env: &[(&str, &str)]) -> Self {
        Self::start_offline_with(jitter, env, |_| {})
    }

    fn start_offline_with(
        jitter: &str,
        env: &[(&str, &str)],
        prepare: impl FnOnce(&std::path::Path),
    ) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        initialized(dir.path());
        fs::write(dir.path().join("run/t.asked"), "").unwrap();
        prepare(dir.path());
        let path = dir.path().to_path_buf();
        let mut sup = Self::spawn(
            &path,
            "echo 'Could not resolve host: tunnel.cloudproxy.app' >&2; exit 1",
            &[
                "--crash-marker",
                "{dir}/run/crash",
                "--ready-file",
                "{dir}/run/t.ready",
            ],
            jitter,
            env,
            &[],
        );
        sup._dir = Some(dir);
        sup
    }

    // The child gets the words a direct tunnel's gcloud would, so `$@` in the
    // script is the argv the supervisor chose.
    fn start_listener_in(dir: &std::path::Path, script: &str, extra: &[&str]) -> Self {
        Self::start_listener_env(dir, script, extra, &[])
    }

    fn start_listener_env(
        dir: &std::path::Path,
        script: &str,
        extra: &[&str],
        env: &[(&str, &str)],
    ) -> Self {
        Self::spawn(dir, script, extra, "0", env, LISTENER_WORDS)
    }

    fn spawn(
        path: &std::path::Path,
        script: &str,
        extra: &[&str],
        jitter: &str,
        env: &[(&str, &str)],
        words: &[&str],
    ) -> Self {
        let path = path.to_path_buf();
        // Every supervisor's stderr is kept in {dir}/supervisor.err
        let stderr: Stdio = fs::File::create(path.join("supervisor.err"))
            .expect("stderr file")
            .into();
        let child = Command::new(env!("CARGO_BIN_EXE_gtunnel"))
            .arg("__supervise")
            .args(
                extra
                    .iter()
                    .map(|a| a.replace("{dir}", path.to_str().unwrap())),
            )
            .args([
                "--",
                "sh",
                "-c",
                &script.replace("{dir}", path.to_str().unwrap()),
            ])
            .args(if words.is_empty() {
                &[][..]
            } else {
                &["sh"][..]
            })
            .args(words)
            .env("GTUNNEL_CONFIG_DIR", path.join("config"))
            .env("GTUNNEL_NO_NOTIFY", "1")
            .env("GTUNNEL_TEST_JITTER", jitter)
            .envs(env.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .expect("spawn gtunnel");
        Self {
            child,
            dir: path,
            _dir: None,
        }
    }

    /// What the supervisor logged; complete once it has exited
    fn stderr(&self) -> String {
        fs::read_to_string(self.dir.join("supervisor.err")).unwrap_or_default()
    }

    fn term(&self) {
        // SAFETY: the pid is our own live child's.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_stop_during_the_restart_backoff_is_answered_at_once() {
    // exit 1 inside min_uptime spends the budget, and the first backoff is 10s:
    // pinned to the top of the draw, so it is not a wait of 0.2 s by chance
    let mut sup = Supervisor::start_pinned(
        "exit 1",
        &["--crash-marker", "{dir}/run/com.gtunnel.dev.db.crash"],
        "1",
    );
    // Past the child's exit and into the sleep
    assert!(
        poll(BOUND, || sup
            .dir
            .join("run/com.gtunnel.dev.db.restarts")
            .exists()),
        "the run was judged"
    );
    std::thread::sleep(Duration::from_millis(500));
    assert!(sup.child.try_wait().unwrap().is_none(), "backing off");
    let sent = Instant::now();
    sup.term();
    assert!(
        poll(Duration::from_secs(1), || sup
            .child
            .try_wait()
            .unwrap()
            .is_some()),
        "still alive {:?} after SIGTERM",
        sent.elapsed()
    );
}

#[test]
fn a_group_member_that_outlives_gcloud_is_swept_within_the_grace() {
    let mut sup = Supervisor::start("sleep 30 >/dev/null & echo $! > {dir}/member; exit 3", &[]);
    assert!(poll(BOUND, || fs::read_to_string(sup.dir.join("member"))
        .is_ok_and(|t| t.ends_with('\n'))));
    let sleeper: i32 = fs::read_to_string(sup.dir.join("member"))
        .expect("member")
        .trim()
        .parse()
        .expect("the member's pid");
    let began = Instant::now();
    let bound = Duration::from_secs(2) + Duration::from_secs(1);
    assert!(
        poll(bound, || sup.child.try_wait().unwrap().is_some()),
        "the supervisor waited on a lingering member"
    );
    assert!(began.elapsed() <= bound);
    assert!(
        poll(Duration::from_secs(1), || !alive(sleeper)),
        "the member was left holding the group"
    );
}

#[test]
fn a_group_left_by_a_killed_supervisor_is_swept_before_the_next_spawn() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ready = dir.path().join("com.gtunnel.dev.db.ready");
    // A leader that exits and leaves a member in its group: what a
    // SIGKILLed supervisor leaves, whose sweep never ran
    let mut leader = {
        use std::os::unix::process::CommandExt;
        Command::new("sh")
            .args(["-c", "sleep 30 >/dev/null & echo $!"])
            .process_group(0)
            .stdout(Stdio::piped())
            .spawn()
            .expect("leader")
    };
    let mut text = String::new();
    leader
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut text)
        .expect("read");
    leader.wait().expect("reap");
    let stale: i32 = text.trim().parse().expect("pid");
    assert!(alive(stale));
    fs::write(
        dir.path().join("com.gtunnel.dev.db.pgid"),
        format!("{} 0.000000\n", leader.id()),
    )
    .unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_gtunnel"))
        .arg("__supervise")
        .arg("--ready-file")
        .arg(&ready)
        .args(["--", "true"])
        .env("GTUNNEL_CONFIG_DIR", dir.path().join("config"))
        .env("GTUNNEL_NO_NOTIFY", "1")
        .env("GTUNNEL_TEST_JITTER", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run");
    // `true` quit by itself, which the supervisor reports as a failure so the
    // service manager starts it again
    assert_eq!(status.code(), Some(1));
    assert!(
        poll(Duration::from_secs(1), || !alive(stale)),
        "the stale group's member survived the next supervisor"
    );
    assert!(!dir.path().join("com.gtunnel.dev.db.pgid").exists());
}

/// A process group the test leaves for a supervisor to find, killed when the
/// test ends whatever it saw: a supervisor that mishandles the sweep must cost
/// a failed assertion, not a sleeper left running on the machine.
struct Stale(i32);

impl Drop for Stale {
    fn drop(&mut self) {
        // SAFETY: the id names a group this test made; a gone group is ESRCH.
        unsafe { libc::kill(-self.0, libc::SIGKILL) };
    }
}

/// What a SIGKILLed supervisor leaves behind: a leader that is gone and one
/// member of its group, running `member`. Returns the group and the member's
/// pid once the member says it is ready, with the group written down beside
/// the ready file as the supervisor writes it. A leader that is gone has no
/// start token to check, so the entry carries a placeholder like the sweep
/// reads for one.
fn leave_member(dir: &std::path::Path, member: &str) -> (Stale, i32) {
    use std::os::unix::process::CommandExt;
    let script = dir.join("member.sh");
    fs::write(&script, member.replace("{dir}", dir.to_str().unwrap())).unwrap();
    // The member's output is redirected so it does not hold the leader's pipe
    // open, which would keep the read below from ever seeing the end
    let mut leader = Command::new("sh")
        .arg("-c")
        .arg(format!("sh {} >/dev/null 2>&1 & echo $!", script.display()))
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .expect("leader");
    let mut text = String::new();
    leader
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut text)
        .expect("read");
    leader.wait().expect("reap");
    let member: i32 = text.trim().parse().expect("the member's pid");
    let group = Stale(leader.id() as i32);
    assert!(
        poll(BOUND, || dir.join("member.ready").exists()),
        "the member never got as far as its trap"
    );
    fs::write(
        dir.join("run/t.pgid"),
        format!("{} 0.000000\n", leader.id()),
    )
    .unwrap();
    (group, member)
}

#[test]
fn the_group_of_a_running_child_is_written_down_with_its_leaders_start_token() {
    let (_keep, dir) = run_dir();
    let mut sup = Supervisor::start_listener_in(
        &dir,
        "echo $$ > {dir}/leader; exec sleep 30",
        LISTENER_FLAGS,
    );
    assert!(
        poll(BOUND, || dir.join("run/t.pgid").exists()
            && fs::read_to_string(dir.join("leader"))
                .is_ok_and(|t| t.ends_with('\n'))),
        "no group was recorded while the child ran"
    );
    let leader = fs::read_to_string(dir.join("leader")).unwrap();
    let recorded = fs::read_to_string(dir.join("run/t.pgid")).unwrap();
    let mut words = recorded.split_whitespace();
    // The child leads its own group, so its pid is the group's id
    assert_eq!(words.next(), Some(leader.trim()), "{recorded:?}");
    assert!(
        words.next().is_some_and(|token| !token.is_empty()),
        "without the leader's start token a later sweep cannot tell a reused id: {recorded:?}"
    );
    sup.term();
    exits(&mut sup);
    assert!(
        !dir.join("run/t.pgid").exists(),
        "a group that was swept is forgotten"
    );
}

#[test]
fn a_group_recorded_by_a_supervisor_that_was_killed_is_swept_by_the_next_one() {
    // The record is the only thing that lets the next supervisor find the
    // group, so this runs the whole path: written by one, read by the other
    let (_keep, dir) = run_dir();
    let mut first = Supervisor::start_listener_in(
        &dir,
        "sleep 30 >/dev/null & echo $! > {dir}/member; wait",
        LISTENER_FLAGS,
    );
    assert!(
        poll(BOUND, || dir.join("run/t.pgid").exists()
            && fs::read_to_string(dir.join("member"))
                .is_ok_and(|t| t.ends_with('\n'))),
        "the first supervisor never got its child running"
    );
    let member: i32 = fs::read_to_string(dir.join("member"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let recorded = fs::read_to_string(dir.join("run/t.pgid")).unwrap();
    let _group = Stale(recorded.split_whitespace().next().unwrap().parse().unwrap());
    first.child.kill().expect("SIGKILL");
    first.child.wait().expect("reap");
    assert!(alive(member), "SIGKILL of the supervisor leaves its group");

    let mut second = Supervisor::start_listener_in(&dir, "exit 1", LISTENER_FLAGS);
    assert_eq!(exits(&mut second), Some(1));
    assert!(
        poll(Duration::from_secs(2), || !alive(member)),
        "the stale group's member survived the next supervisor"
    );
}

#[test]
fn a_group_whose_leader_is_not_the_recorded_process_is_left_alone() {
    // The id alone proves nothing: after a reboot the number may name anyone's
    // process, and signalling it would kill something that is not ours
    use std::os::unix::process::CommandExt;
    let (_keep, dir) = run_dir();
    let mut stranger = Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .expect("stranger");
    let _group = Stale(stranger.id() as i32);
    fs::write(
        dir.join("run/t.pgid"),
        format!("{} not-this-leaders-start-token\n", stranger.id()),
    )
    .unwrap();
    let mut sup = Supervisor::start_listener_in(&dir, "exit 1", LISTENER_FLAGS);
    assert_eq!(exits(&mut sup), Some(1));
    assert!(
        stranger.try_wait().unwrap().is_none(),
        "a process the record does not name was signalled"
    );
    assert!(
        !dir.join("run/t.pgid").exists(),
        "the record is spent either way"
    );
}

#[test]
fn a_stale_member_that_needs_time_to_wind_down_gets_the_grace_before_sigkill() {
    // gcloud releases its port in the TERM handler, so a KILL sent at once
    // leaves the port to the server's idle timeout
    let (_keep, dir) = run_dir();
    let (_group, member) = leave_member(
        &dir,
        "trap 'sleep 0.4; echo done > {dir}/wound-down; exit 0' TERM\n\
         echo ready > {dir}/member.ready\n\
         while :; do sleep 1; done\n",
    );
    let mut sup = Supervisor::start_listener_in(&dir, "exit 1", LISTENER_FLAGS);
    assert_eq!(exits(&mut sup), Some(1));
    assert!(
        dir.join("wound-down").exists(),
        "the member was killed before its handler finished"
    );
    assert!(poll(Duration::from_secs(1), || !alive(member)));
}

#[test]
fn a_stale_member_that_ignores_term_is_killed_when_the_grace_runs_out() {
    // Bounded by `exits`: a sweep that waits for the group to leave on its own
    // never returns, and the tunnel never starts again
    let (_keep, dir) = run_dir();
    let (_group, member) = leave_member(
        &dir,
        "trap '' TERM\necho ready > {dir}/member.ready\nwhile :; do sleep 1; done\n",
    );
    let began = Instant::now();
    let mut sup = Supervisor::start_listener_in(&dir, "exit 1", LISTENER_FLAGS);
    assert_eq!(exits(&mut sup), Some(1), "{}", sup.stderr());
    assert!(
        began.elapsed() >= Duration::from_secs(2),
        "killed before the grace ran out: {:?}",
        began.elapsed()
    );
    assert!(
        poll(Duration::from_secs(1), || !alive(member)),
        "a member that ignores TERM was left holding the port"
    );
}

#[test]
fn the_probe_ledger_is_opened_beside_the_ready_file_while_the_child_runs() {
    // Found by what the installer wrote down, not by the supervisor's own
    // environment: the two differ when a service manager starts it
    let (_keep, dir) = run_dir();
    let mut sup = Supervisor::start_listener_in(&dir, "exec sleep 30", LISTENER_FLAGS);
    assert!(
        poll(BOUND, || dir.join("run/probes/15001").exists()),
        "no ledger for port 15001 beside the ready file"
    );
    assert!(
        !dir.join("config/run/probes/15001").exists(),
        "the ledger followed the environment, not the ready file"
    );
    sup.term();
    exits(&mut sup);
    assert!(
        !dir.join("run/probes/15001").exists(),
        "closed with the supervisor"
    );
}

#[test]
fn without_a_ready_file_the_probe_ledger_is_opened_in_the_config_directory() {
    let (_keep, dir) = run_dir();
    let mut sup = Supervisor::start_listener_in(&dir, "exec sleep 30", &["--port", "15001"]);
    assert!(
        poll(BOUND, || dir.join("config/run/probes/15001").exists()),
        "no ledger for port 15001 in the config directory"
    );
    sup.term();
    exits(&mut sup);
}

// gcloud's own account of a session IAP would not resume: one refusal, and then
// nothing but retries for as long as it is left alone
const REFUSED: &str = "echo \"WARNING: [3] Error while connecting [4077: 'takeover']\" >&2; \
                       sleep 60 >/dev/null & echo $! > {dir}/member; wait";

#[test]
fn a_session_iap_would_not_resume_is_restarted_when_asked_and_costs_no_budget() {
    let mut sup = Supervisor::start_env(
        REFUSED,
        &["--crash-marker", "{dir}/run/crash"],
        "0",
        &[
            ("GTUNNEL_RESTART_TAKEOVER_FAILED", "true"),
            ("GTUNNEL_TEST_TAKEOVER_GRACE_MS", "400"),
        ],
    );
    assert!(poll(BOUND, || fs::read_to_string(sup.dir.join("member"))
        .is_ok_and(|t| t.ends_with('\n'))));
    let member: i32 = fs::read_to_string(sup.dir.join("member"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let began = Instant::now();
    assert!(
        poll(BOUND, || sup.child.try_wait().unwrap().is_some()),
        "the supervisor left a stalled session alone"
    );
    assert!(
        began.elapsed() >= Duration::from_millis(300),
        "before the grace"
    );
    // A non-zero exit that is not the park code: the service manager starts it again
    assert_eq!(sup.child.wait().unwrap().code(), Some(1));
    assert!(
        poll(Duration::from_secs(2), || !alive(member)),
        "gcloud's group was left holding the port"
    );
    // Not a failure of the tunnel: nothing parked, nothing counted
    assert!(!sup.dir.join("run/crash").exists());
    assert!(!sup.dir.join("run/crash.restarts").exists());
}

#[test]
fn a_session_iap_would_not_resume_is_left_to_gcloud_unless_asked() {
    // Off, as it is by default: the refusal is only a line in the log
    let mut sup = Supervisor::start_env(
        REFUSED,
        &[],
        "0",
        &[("GTUNNEL_TEST_TAKEOVER_GRACE_MS", "300")],
    );
    assert!(poll(BOUND, || fs::read_to_string(sup.dir.join("member"))
        .is_ok_and(|t| t.ends_with('\n'))));
    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        sup.child.try_wait().unwrap().is_none(),
        "the supervisor ended gcloud without being asked to"
    );
    sup.term();
    assert!(poll(BOUND, || sup.child.try_wait().unwrap().is_some()));
}

/// A config directory that `gtunnel init` would have made. Without a
/// `config.toml` the supervisor takes the default budget and every
/// `GTUNNEL_RESTART_*` override is ignored.
fn initialized(dir: &std::path::Path) {
    fs::create_dir_all(dir.join("run")).unwrap();
    fs::create_dir_all(dir.join("config")).unwrap();
    fs::write(dir.join("config/config.toml"), "config_version = 2\n").unwrap();
}

/// Something that answers where IAP would, so the gate passes without the
/// network. Held for the test; the gate only needs the connect to succeed.
fn fake_iap() -> (std::net::TcpListener, String) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    (listener, addr)
}

const CHANGED: &str = "the network changed and IAP is reachable: retrying now";

// The base backoff is 30 s, so a wait that ends early is far from one that
// ran its course even on a slow runner
const BASE_30S: (&str, &str) = ("GTUNNEL_RESTART_BASE_BACKOFF", "30s");

#[test]
fn a_network_change_ends_the_outage_wait_early() {
    let (_iap, addr) = fake_iap();
    let began = Instant::now();
    // Pinned to the top of the draw: the network wait is its full 30 s, and
    // the spread after the change its full 5 s
    let mut sup = Supervisor::start_offline(
        "1",
        &[
            ("GTUNNEL_TEST_IAP_ENDPOINT", &addr),
            ("GTUNNEL_TEST_NETWORK_CHANGE_MS", "200"),
            BASE_30S,
        ],
    );
    assert!(
        poll(BOUND, || sup.child.try_wait().unwrap().is_some()),
        "the supervisor never ended its wait"
    );
    let took = began.elapsed();
    // 0.2 s to the change, 2 s to settle, 5 s of spread: far before the 30 s
    assert!(took >= Duration::from_millis(6_900), "too soon: {took:?}");
    assert!(
        took < Duration::from_secs(20),
        "the full wait ran: {took:?}"
    );
    assert_eq!(sup.child.wait().unwrap().code(), Some(1));
    assert!(sup.stderr().contains(CHANGED));
    assert!(
        !sup.stderr().contains("did not hold"),
        "the first early end has no earlier one to blame"
    );
    // Counted as it always was, and never a failure of the tunnel
    assert_eq!(
        fs::read_to_string(sup.dir.join("run/crash.netfails")).unwrap(),
        "1\n"
    );
    assert!(!sup.dir.join("run/crash").exists());
    // The next wait must not end early again unless this run lives
    assert!(sup.dir.join("run/crash.netearly").exists());
}

/// What the supervisor that follows an early end gets: the same outage, the
/// change hook armed, and the marker the early end left
fn after_an_early_end(env: &[(&str, &str)]) -> (Supervisor, Instant) {
    let began = Instant::now();
    let sup = Supervisor::start_offline_with("1", env, |dir| {
        fs::write(dir.join("run/crash.netearly"), "").unwrap();
    });
    (sup, began)
}

#[test]
fn a_wait_after_an_early_end_runs_in_full() {
    // A captive portal passes the gate, and a noisy routing socket would
    // otherwise end every wait early: the backoff would never grow
    let (_iap, addr) = fake_iap();
    let (mut sup, began) = after_an_early_end(&[
        ("GTUNNEL_TEST_IAP_ENDPOINT", &addr),
        ("GTUNNEL_TEST_NETWORK_CHANGE_MS", "200"),
        ("GTUNNEL_RESTART_BASE_BACKOFF", "9s"),
    ]);
    assert!(poll(BOUND, || sup.child.try_wait().unwrap().is_some()));
    assert!(
        began.elapsed() >= Duration::from_secs(9),
        "{:?}",
        began.elapsed()
    );
    let err = sup.stderr();
    assert!(!err.contains("network changed"), "{err}");
    assert!(
        err.contains("the last early retry did not hold: waiting the full time"),
        "a person who changes the network again must be told why it did not help\n{err}"
    );
    // Used up: the wait after this one may end early again
    assert!(!sup.dir.join("run/crash.netearly").exists());
}

#[test]
fn the_switch_off_keeps_the_full_wait() {
    let (_iap, addr) = fake_iap();
    let began = Instant::now();
    // A 9 s wait, so an early end (at about 7.2 s) would show in the time too
    let mut sup = Supervisor::start_offline(
        "1",
        &[
            ("GTUNNEL_TEST_IAP_ENDPOINT", &addr),
            ("GTUNNEL_TEST_NETWORK_CHANGE_MS", "200"),
            ("GTUNNEL_RESTART_BASE_BACKOFF", "9s"),
            ("GTUNNEL_RESTART_NETWORK_CHANGE", "off"),
        ],
    );
    assert!(poll(BOUND, || sup.child.try_wait().unwrap().is_some()));
    assert!(
        began.elapsed() >= Duration::from_secs(9),
        "{:?}",
        began.elapsed()
    );
    assert!(!sup.stderr().contains("network changed"));
}

#[test]
fn a_switched_off_watch_does_not_blame_an_early_retry_it_never_made() {
    // The marker is spent either way, but the line tells a person to expect a
    // watch that is off, so it would send them to the wrong setting
    let mut sup = Supervisor::start_offline_with(
        "1",
        &[
            ("GTUNNEL_RESTART_BASE_BACKOFF", "1s"),
            ("GTUNNEL_RESTART_NETWORK_CHANGE", "off"),
        ],
        |dir| fs::write(dir.join("run/crash.netearly"), "").unwrap(),
    );
    assert_eq!(exits(&mut sup), Some(1));
    let err = sup.stderr();
    assert!(!err.contains("did not hold"), "{err}");
    assert!(!sup.dir.join("run/crash.netearly").exists(), "{err}");
}

#[test]
fn a_run_that_lived_forgets_an_early_end_whatever_ended_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    initialized(dir.path());
    fs::write(dir.path().join("run/crash.netearly"), "").unwrap();
    // Lives past a 1 s min_uptime, then fails for a reason that is not the network
    let mut sup = Supervisor::spawn(
        dir.path(),
        "sleep 2; exit 3",
        &["--crash-marker", "{dir}/run/crash"],
        "0",
        &[("GTUNNEL_RESTART_MIN_UPTIME", "1s")],
        &[],
    );
    assert!(poll(BOUND, || sup.child.try_wait().unwrap().is_some()));
    assert!(
        !sup.dir.join("run/crash.netearly").exists(),
        "a later outage would read the early end as one that did not hold"
    );
}

// What `access_argv` gives gcloud for a direct tunnel, minus the program
const LISTENER_WORDS: &[&str] = &[
    "compute",
    "start-iap-tunnel",
    "bastion",
    "22",
    "--local-host-port=localhost:15001",
];
const LISTENER_FLAGS: &[&str] = &["--ready-file", "{dir}/run/t.ready", "--port", "15001"];
const LISTENING: &str = "echo 'Listening on port [15001].' >&2";
const SKIP_FLAG: &str = "--iap-tunnel-disable-connection-check";
// What gcloud prints when a client connection finds the login expired, and
// when IAP refuses the backend port, once the check is off
const REAUTH_TRACE: &str = "google.auth.exceptions.RefreshError: Reauthentication failed. cannot prompt during non-interactive execution.";
const REFUSED_TRACE: &str = "googlecloudsdk.api_lib.compute.iap_tunnel_websocket.ConnectionCreationError: Error while connecting [4003: 'failed to connect to backend']. (Failed to connect to port 22)";

fn run_dir() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().to_path_buf();
    fs::create_dir_all(path.join("run")).expect("run dir");
    (dir, path)
}

fn exits(sup: &mut Supervisor) -> Option<i32> {
    assert!(
        poll(BOUND, || sup.child.try_wait().unwrap().is_some()),
        "the supervisor did not exit"
    );
    sup.child.wait().unwrap().code()
}

fn argv_seen(dir: &std::path::Path) -> String {
    fs::read_to_string(dir.join("argv")).expect("the child wrote its argv")
}

const WRITE_ARGV: &str = "echo \"$@\" > {dir}/argv; exit 1";

#[test]
fn a_restart_after_listening_skips_the_connection_check() {
    let (_keep, dir) = run_dir();
    let mut first =
        Supervisor::start_listener_in(&dir, &format!("{LISTENING}; exit 1"), LISTENER_FLAGS);
    assert_eq!(exits(&mut first), Some(1));
    assert!(dir.join("run/t.listened").exists(), "the run listened");

    let mut second = Supervisor::start_listener_in(&dir, WRITE_ARGV, LISTENER_FLAGS);
    assert_eq!(exits(&mut second), Some(1));
    assert!(
        argv_seen(&dir).trim_end().ends_with(SKIP_FLAG),
        "{}",
        argv_seen(&dir)
    );
    assert!(!dir.join("run/t.listened").exists(), "consumed");
    let err = fs::read_to_string(dir.join("supervisor.err")).unwrap();
    assert!(
        err.contains("skipping gcloud's connection check: the last run was listening"),
        "{err}"
    );
}

#[test]
fn an_asked_start_keeps_the_connection_check() {
    let (_keep, dir) = run_dir();
    fs::write(dir.join("run/t.listened"), "").unwrap();
    fs::write(dir.join("run/t.asked"), "").unwrap();
    let mut sup = Supervisor::start_listener_in(&dir, WRITE_ARGV, LISTENER_FLAGS);
    assert_eq!(exits(&mut sup), Some(1));
    assert!(!argv_seen(&dir).contains(SKIP_FLAG), "{}", argv_seen(&dir));
    assert!(!dir.join("run/t.listened").exists());
    assert!(!dir.join("run/t.asked").exists());
}

#[test]
fn a_switched_off_setting_keeps_the_connection_check() {
    let (_keep, dir) = run_dir();
    fs::write(dir.join("run/t.listened"), "").unwrap();
    fs::create_dir_all(dir.join("config")).unwrap();
    fs::write(
        dir.join("config/config.toml"),
        "[restart]\nskip_connection_check = false\n",
    )
    .unwrap();
    let mut sup = Supervisor::start_listener_in(&dir, WRITE_ARGV, LISTENER_FLAGS);
    assert_eq!(exits(&mut sup), Some(1));
    assert!(!argv_seen(&dir).contains(SKIP_FLAG), "{}", argv_seen(&dir));
}

#[test]
fn a_run_that_never_listened_leaves_no_marker() {
    let (_keep, dir) = run_dir();
    let mut sup = Supervisor::start_listener_in(&dir, "exit 1", LISTENER_FLAGS);
    assert_eq!(exits(&mut sup), Some(1));
    assert!(!dir.join("run/t.listened").exists());
}

#[test]
fn a_stopped_tunnel_leaves_no_marker() {
    let (_keep, dir) = run_dir();
    let mut sup =
        Supervisor::start_listener_in(&dir, &format!("{LISTENING}; exec sleep 30"), LISTENER_FLAGS);
    assert!(
        poll(BOUND, || dir.join("run/t.ready").exists()),
        "listening"
    );
    sup.term();
    exits(&mut sup);
    assert!(!dir.join("run/t.listened").exists());
}

#[test]
fn an_expired_login_after_a_skipped_check_parks_the_tunnel() {
    let (_keep, dir) = run_dir();
    fs::write(dir.join("run/t.listened"), "").unwrap();
    let flags = [LISTENER_FLAGS, &["--auth-marker", "{dir}/run/t.auth"]].concat();
    let script = format!(
        "{LISTENING}; sleep 30 >/dev/null & echo $! > {{dir}}/member; \
         echo 'ERROR:root:Error while receiving from client.' >&2; echo '{REAUTH_TRACE}' >&2; wait"
    );
    let mut sup = Supervisor::start_listener_in(&dir, &script, &flags);
    let park = if cfg!(target_os = "macos") { 0 } else { 78 };
    let code = exits(&mut sup);
    let err = fs::read_to_string(dir.join("supervisor.err")).unwrap_or_default();
    assert_eq!(code, Some(park), "{err}");
    assert_eq!(
        fs::read_to_string(dir.join("run/t.auth")).unwrap().trim(),
        "login-expired"
    );
    let member: i32 = fs::read_to_string(dir.join("member"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        poll(Duration::from_secs(2), || !alive(member)),
        "gcloud's group was left holding the port"
    );
    assert!(
        !dir.join("run/t.listened").exists(),
        "a parked run is not warm"
    );
}

#[test]
fn an_expired_login_parks_the_tunnel_when_gcloud_answers_the_stop_with_0() {
    // The supervisor stopped gcloud for the login: how gcloud took the TERM
    // says nothing about it, so a clean exit parks like any other
    let (_keep, dir) = run_dir();
    fs::write(dir.join("run/t.listened"), "").unwrap();
    let flags = [LISTENER_FLAGS, &["--auth-marker", "{dir}/run/t.auth"]].concat();
    let script = format!(
        "trap 'exit 0' TERM; {LISTENING}; sleep 30 >/dev/null & echo $! > {{dir}}/member; \
         echo 'ERROR:root:Error while receiving from client.' >&2; echo '{REAUTH_TRACE}' >&2; wait"
    );
    let mut sup = Supervisor::start_listener_in(&dir, &script, &flags);
    let park = if cfg!(target_os = "macos") { 0 } else { 78 };
    let code = exits(&mut sup);
    let err = fs::read_to_string(dir.join("supervisor.err")).unwrap_or_default();
    assert_eq!(code, Some(park), "{err}");
    assert!(!err.contains("on its own"), "{err}");
    assert_eq!(
        fs::read_to_string(dir.join("run/t.auth")).unwrap().trim(),
        "login-expired"
    );
    assert!(
        !dir.join("run/t.listened").exists(),
        "a parked run is not warm"
    );
}

#[test]
fn a_refused_port_after_a_skipped_check_is_left_to_the_watchdog() {
    let (_keep, dir) = run_dir();
    fs::write(dir.join("run/t.listened"), "").unwrap();
    let flags = [LISTENER_FLAGS, &["--auth-marker", "{dir}/run/t.auth"]].concat();
    let script = format!("{LISTENING}; echo \"{REFUSED_TRACE}\" >&2; exec sleep 30");
    let mut sup = Supervisor::start_listener_in(&dir, &script, &flags);
    assert!(
        poll(BOUND, || dir.join("run/t.ready").exists()),
        "listening"
    );
    assert!(
        !poll(Duration::from_secs(2), || sup
            .child
            .try_wait()
            .unwrap()
            .is_some()),
        "a refusal is not a reason to stop"
    );
    assert!(!dir.join("run/t.auth").exists());
    sup.term();
    exits(&mut sup);
}

#[test]
fn an_expired_login_after_a_skipped_check_parks_whatever_the_auth_exit_window() {
    // The window bounds how close to gcloud's own exit a line must be; here
    // the supervisor ends gcloud, seconds after the line, and must still park
    let (_keep, dir) = run_dir();
    fs::write(dir.join("run/t.listened"), "").unwrap();
    let flags = [LISTENER_FLAGS, &["--auth-marker", "{dir}/run/t.auth"]].concat();
    let script = format!("{LISTENING}; echo '{REAUTH_TRACE}' >&2; exec sleep 30");
    let mut sup = Supervisor::start_listener_env(
        &dir,
        &script,
        &flags,
        &[("GTUNNEL_LOGS_AUTH_EXIT_WINDOW", "1ms")],
    );
    let park = if cfg!(target_os = "macos") { 0 } else { 78 };
    assert_eq!(exits(&mut sup), Some(park));
    assert_eq!(
        fs::read_to_string(dir.join("run/t.auth")).unwrap().trim(),
        "login-expired"
    );
    assert!(
        !dir.join("run/t.listened").exists(),
        "a parked run is not warm"
    );
}

#[test]
fn a_stop_during_the_restart_backoff_leaves_no_marker() {
    // The run listened and died fast, so the supervisor backs off before
    // exiting; a stop there is a user stop like any other
    let (_keep, dir) = run_dir();
    let flags = [LISTENER_FLAGS, &["--crash-marker", "{dir}/run/t.crash"]].concat();
    let mut sup = Supervisor::spawn(
        &dir,
        &format!("{LISTENING}; exit 1"),
        &flags,
        "1",
        &[],
        LISTENER_WORDS,
    );
    assert!(
        poll(BOUND, || dir.join("run/t.restarts").exists()),
        "the run was judged"
    );
    assert!(sup.child.try_wait().unwrap().is_none(), "backing off");
    sup.term();
    exits(&mut sup);
    assert!(!dir.join("run/t.listened").exists());
}
