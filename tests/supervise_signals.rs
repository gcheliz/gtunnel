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
    _dir: tempfile::TempDir,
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
        Self::spawn(dir, script, extra, jitter, env, Stdio::null())
    }

    // A supervisor whose gcloud fails the way an offline one does, started as
    // `gtunnel start` would (the asked marker excuses it from the start
    // spread), with its stderr kept so the test can read what it logged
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
        Self::spawn(
            dir,
            "echo 'Could not resolve host: tunnel.cloudproxy.app' >&2; exit 1",
            &[
                "--crash-marker",
                "{dir}/run/crash",
                "--ready-file",
                "{dir}/run/t.ready",
            ],
            jitter,
            env,
            Stdio::piped(),
        )
    }

    fn spawn(
        dir: tempfile::TempDir,
        script: &str,
        extra: &[&str],
        jitter: &str,
        env: &[(&str, &str)],
        stderr: Stdio,
    ) -> Self {
        let path = dir.path().to_path_buf();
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
            _dir: dir,
        }
    }

    fn stderr(&mut self) -> String {
        let mut text = String::new();
        if let Some(mut err) = self.child.stderr.take() {
            let _ = err.read_to_string(&mut text);
        }
        text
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
fn a_run_that_lived_forgets_an_early_end_whatever_ended_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    initialized(dir.path());
    fs::write(dir.path().join("run/crash.netearly"), "").unwrap();
    // Lives past a 1 s min_uptime, then fails for a reason that is not the network
    let mut sup = Supervisor::spawn(
        dir,
        "sleep 2; exit 3",
        &["--crash-marker", "{dir}/run/crash"],
        "0",
        &[("GTUNNEL_RESTART_MIN_UPTIME", "1s")],
        Stdio::null(),
    );
    assert!(poll(BOUND, || sup.child.try_wait().unwrap().is_some()));
    assert!(
        !sup.dir.join("run/crash.netearly").exists(),
        "a later outage would read the early end as one that did not hold"
    );
}
