// One watch pass over a tunnel the service manager says is running, against a
// stub `systemctl` that records every call: what the pass sends to the manager
// (stop, start, nothing), and what it leaves for a person to read. The network
// gate dials a listener of the test's own, so the verdict never depends on the
// network of the machine that runs it.
#![cfg(target_os = "linux")]

mod common;

use common::{text, Harness, CONFIG, LOGGED_IN_STUB, SYSTEMCTL_STUB, TUNNELS};
use std::io::Write;
use std::net::TcpListener;

const DB: &str = "gtunnel-demo-db.service";
const RUNNING: &str = "ActiveState=active\nMainPID=4242\nNRestarts=0";

/// The `db` tunnel of `TUNNELS`, bound to a port the test chose
fn tunnels_on(port: u16) -> String {
    TUNNELS.replace("local_port = 15432", &format!("local_port = {port}"))
}

fn listener() -> (TcpListener, u16) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    (l, port)
}

/// The recording stub, except that a `stop` is also a person saying no: the
/// ledger gets their row, newer than anything the pass has seen
fn stub_with_a_person() -> String {
    format!(
        r#"#!/bin/sh
if [ "$2" = "stop" ] && [ -n "$PERSON_STOPS" ]; then
  printf '{{"demo/db": {{"state": "stopped", "at": %s, "user": true}}}}' "$(( $(date +%s) + 3600 ))" > "$GTUNNEL_CONFIG_DIR/lifecycle.json"
fi
{}"#,
        SYSTEMCTL_STUB.trim_start_matches("#!/bin/sh\n")
    )
}

/// An `lsof` that lists two clients of the port in `LSOF_PORT` and nothing
/// otherwise, so the process a pass names as the holder is the test's own
const LSOF_STUB: &str = r#"#!/bin/sh
[ -n "$LSOF_PORT" ] || exit 1
for client in 55555 55556; do
  echo "cursor 4242 you 5u IPv4 1 0t0 TCP 127.0.0.1:$client->127.0.0.1:$LSOF_PORT (ESTABLISHED)"
done
"#;

fn harness(gate_port: u16, db_port: u16) -> Harness {
    harness_with(gate_port, CONFIG, &tunnels_on(db_port))
}

fn harness_with(gate_port: u16, config: &str, tunnels: &str) -> Harness {
    Harness::build(
        &[
            ("gcloud", LOGGED_IN_STUB),
            ("systemctl", &stub_with_a_person()),
            ("lsof", LSOF_STUB),
        ],
        config,
        Some(tunnels),
    )
    .with_env("GTUNNEL_TEST_JITTER", "0")
    .with_env("GTUNNEL_NO_DISCOVERY", "1")
    .with_env(
        "GTUNNEL_TEST_IAP_ENDPOINT",
        &format!("127.0.0.1:{gate_port}"),
    )
}

fn pass(h: &Harness, extra: &[(&str, &str)]) -> String {
    let mut env = vec![("SYSTEMCTL_SHOW", RUNNING), ("SYSTEMCTL_ACTIVE", "1")];
    env.extend_from_slice(extra);
    let out = h.run_with_env(&["watch", "--once", "--verbose"], &env);
    let stdout = text(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {}",
        text(&out.stderr)
    );
    stdout
}

fn calls(h: &Harness) -> Vec<String> {
    std::fs::read_to_string(h.root().join("stub/systemctl.argv"))
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.contains(" show ") && !l.contains("is-active"))
        .map(str::to_string)
        .collect()
}

fn log_of(h: &Harness) -> String {
    std::fs::read_to_string(h.config_path("logs/demo-db.log")).unwrap_or_default()
}

fn append_log(h: &Harness, text: &str) {
    let path = h.config_path("logs/demo-db.log");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

/// A port whose far end answers: every connection is accepted and closed,
/// which the probe counts as an answer while the log gains no refusal. The
/// thread ends with the test process.
fn answering_port() -> u16 {
    let (l, port) = listener();
    std::thread::spawn(move || {
        for stream in l.incoming() {
            drop(stream);
        }
    });
    port
}

/// A port nothing listens on: the probe is refused
fn closed_port() -> u16 {
    listener().1
}

#[test]
fn a_running_tunnel_that_logs_a_descriptor_exhaustion_is_stopped_then_started() {
    let (_gate, gate_port) = listener();
    let h = harness(gate_port, closed_port());
    // The first refusal is only counted, and the first sighting seeds the row
    // at the end of the log: what is there is history, not news
    let first = pass(&h, &[]);
    assert!(
        first.contains("demo.db: Failed(ProbeRefused) -> Nothing"),
        "{first}"
    );
    assert!(calls(&h).is_empty(), "{:?}", calls(&h));

    // The second trips the breaker and the third finds it due
    let second = pass(&h, &[]);
    assert!(
        second.contains("demo.db: Failed(ProbeRefused) -> Nothing"),
        "{second}"
    );
    assert!(calls(&h).is_empty(), "{:?}", calls(&h));

    append_log(&h, "ERROR: Too many open files\n");
    let stdout = pass(&h, &[]);

    assert!(
        stdout.contains("demo.db: Failed(DescriptorsExhausted) -> Restart"),
        "{stdout}"
    );
    let calls = calls(&h);
    let stop = calls.iter().position(|c| c == &format!("--user stop {DB}"));
    let start = calls
        .iter()
        .position(|c| c == &format!("--user start {DB}"));
    assert!(
        matches!((stop, start), (Some(a), Some(b)) if a < b),
        "stop, then start: {calls:?}"
    );
    assert!(log_of(&h).contains("restarting"), "{}", log_of(&h));
}

#[test]
fn a_descriptor_exhaustion_already_in_the_log_is_history_on_the_first_pass() {
    let (_gate, gate_port) = listener();
    let h = harness(gate_port, closed_port());
    append_log(&h, "ERROR: Too many open files\n");
    let stdout = pass(&h, &[]);
    assert!(
        stdout.contains("demo.db: Failed(ProbeRefused) -> Nothing"),
        "{stdout}"
    );
    assert!(calls(&h).is_empty(), "{:?}", calls(&h));
}

#[test]
fn a_tunnel_parked_by_the_supervisor_is_not_judged_or_touched() {
    let (_gate, gate_port) = listener();
    let h = harness(gate_port, closed_port());
    let crash = h.config_path("run").join(format!("{DB}.crash"));
    std::fs::create_dir_all(crash.parent().unwrap()).unwrap();
    std::fs::write(&crash, "1\n").unwrap();
    append_log(&h, "ERROR: Too many open files\n");
    let stdout = pass(&h, &[]);
    assert!(!stdout.contains("demo.db:"), "{stdout}");
    assert!(calls(&h).is_empty(), "{:?}", calls(&h));
}

#[test]
fn a_tunnel_stopped_on_an_expired_login_is_resumed_by_a_pass_that_can_reach_the_network() {
    let (_gate, gate_port) = listener();
    let h = harness(gate_port, closed_port());
    let auth = h.config_path("run").join(format!("{DB}.auth"));
    std::fs::create_dir_all(auth.parent().unwrap()).unwrap();
    std::fs::write(&auth, "login-expired\n").unwrap();
    let out = h.run_with_env(
        &["watch", "--once", "--verbose"],
        &[("SYSTEMCTL_READY", "1")],
    );
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}{}", text(&out.stderr));
    assert!(stdout.contains("started demo.db"), "{stdout}");
    assert!(!auth.exists(), "the marker outlived the resume");
    assert!(
        calls(&h).iter().any(|c| c == &format!("--user start {DB}")),
        "{:?}",
        calls(&h)
    );
}

#[test]
fn an_offline_pass_resumes_nothing() {
    let (gate, gate_port) = listener();
    drop(gate);
    let h = harness(gate_port, closed_port());
    let auth = h.config_path("run").join(format!("{DB}.auth"));
    std::fs::create_dir_all(auth.parent().unwrap()).unwrap();
    std::fs::write(&auth, "login-expired\n").unwrap();
    let stdout = pass(&h, &[]);
    assert!(stdout.contains("the network is unreachable"), "{stdout}");
    assert!(
        auth.exists(),
        "a token fetch offline fails for the wrong reason"
    );
    assert!(calls(&h).is_empty(), "{:?}", calls(&h));
}

#[test]
fn a_person_acting_during_the_restart_means_the_tunnel_is_not_started_again() {
    let (_gate, gate_port) = listener();
    let h = harness(gate_port, closed_port());
    pass(&h, &[]);
    pass(&h, &[]);
    let stdout = pass(&h, &[("PERSON_STOPS", "1")]);
    assert!(
        stdout.contains("demo.db: Failed(ProbeRefused) -> Restart"),
        "{stdout}"
    );
    let calls = calls(&h);
    assert!(
        calls.iter().any(|c| c == &format!("--user stop {DB}")),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c == &format!("--user start {DB}")),
        "{calls:?}"
    );
    assert!(
        log_of(&h).contains("stopped or started by a person"),
        "{}",
        log_of(&h)
    );
}

/// The default settings, with gcloud's own reconnects not counted against a
/// tunnel and a start grace too long for a slow machine to outlast
fn config_with_reconnect_grace() -> String {
    format!("start_deadline = \"1h\"\n{CONFIG}\n[watch]\nreconnect_grace = true\n")
}

/// `run/<unit>.pgid` written just now, with no ready file beside it: a
/// supervisor that spawned gcloud a moment ago and has not seen it listen
fn spawned_just_now(h: &Harness) {
    let run = h.config_path("run");
    std::fs::create_dir_all(&run).unwrap();
    std::fs::write(run.join(format!("{DB}.pgid")), "1 0\n").unwrap();
}

/// Three recent attempts to resume the IAP session, stamped as gcloud does
fn reconnecting_log() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    (0..3u64)
        .map(|i| {
            let at = now - 10 + i * 3;
            let (days, secs) = (at / 86_400, at % 86_400);
            // Days since 1970-01-01 to a civil date (Hinnant's algorithm)
            let z = days as i64 + 719_468;
            let era = z.div_euclid(146_097);
            let doe = z.rem_euclid(146_097);
            let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let day = doy - (153 * mp + 2) / 5 + 1;
            let month = if mp < 10 { mp + 3 } else { mp - 9 };
            let year = yoe + era * 400 + i64::from(month <= 2);
            format!(
                "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z Reconnecting with URL wss://tunnel.example.invalid/\n",
                secs / 3_600,
                secs % 3_600 / 60,
                secs % 60
            )
        })
        .collect()
}

const NOT_COUNTED: &str = "probe failed, not counted: gcloud has been reconnecting since";

#[test]
fn a_refused_tunnel_inside_its_start_grace_is_not_judged() {
    let (_gate, gate_port) = listener();
    let config = format!("start_deadline = \"1h\"\n{CONFIG}");
    let h = harness_with(gate_port, &config, &tunnels_on(closed_port()));
    spawned_just_now(&h);
    let stdout = pass(&h, &[]);
    assert!(
        stdout.contains("demo.db: Unknown -> Nothing"),
        "a tunnel gcloud was just spawned for is still starting: {stdout}"
    );
}

#[test]
fn a_refused_tunnel_that_was_once_ready_has_no_start_grace() {
    let (_gate, gate_port) = listener();
    let config = format!("start_deadline = \"1h\"\n{CONFIG}");
    let h = harness_with(gate_port, &config, &tunnels_on(closed_port()));
    spawned_just_now(&h);
    std::fs::write(h.config_path("run").join(format!("{DB}.ready")), "").unwrap();
    let stdout = pass(&h, &[]);
    assert!(
        stdout.contains("demo.db: Failed(ProbeRefused) -> Nothing"),
        "{stdout}"
    );
}

#[test]
fn a_reconnecting_tunnel_is_not_counted_and_says_so() {
    let (_gate, gate_port) = listener();
    let h = harness_with(
        gate_port,
        &config_with_reconnect_grace(),
        &tunnels_on(closed_port()),
    );
    append_log(&h, &reconnecting_log());
    let stdout = pass(&h, &[]);
    assert!(stdout.contains("demo.db: Unknown -> Nothing"), "{stdout}");
    assert!(log_of(&h).contains(NOT_COUNTED), "{}", log_of(&h));
}

#[test]
fn a_tunnel_both_starting_and_reconnecting_is_not_judged_and_says_nothing() {
    let (_gate, gate_port) = listener();
    let h = harness_with(
        gate_port,
        &config_with_reconnect_grace(),
        &tunnels_on(closed_port()),
    );
    append_log(&h, &reconnecting_log());
    spawned_just_now(&h);
    let stdout = pass(&h, &[]);
    assert!(stdout.contains("demo.db: Unknown -> Nothing"), "{stdout}");
    assert!(
        !log_of(&h).contains(NOT_COUNTED),
        "the start grace explains it already: {}",
        log_of(&h)
    );
}

#[test]
fn reconnect_lines_are_not_grace_for_a_tunnel_that_answers() {
    let (_gate, gate_port) = listener();
    let h = harness_with(
        gate_port,
        &config_with_reconnect_grace(),
        &tunnels_on(answering_port()),
    );
    append_log(&h, &reconnecting_log());
    let stdout = pass(&h, &[]);
    assert!(!stdout.contains("Failed"), "{stdout}");
    assert!(!log_of(&h).contains(NOT_COUNTED), "{}", log_of(&h));
}

#[test]
fn reconnect_lines_are_not_grace_unless_asked_for() {
    let (_gate, gate_port) = listener();
    let h = harness(gate_port, closed_port());
    append_log(&h, &reconnecting_log());
    let stdout = pass(&h, &[]);
    assert!(
        stdout.contains("demo.db: Failed(ProbeRefused) -> Nothing"),
        "{stdout}"
    );
    assert!(!log_of(&h).contains(NOT_COUNTED), "{}", log_of(&h));
}

#[test]
fn reconnect_lines_are_not_grace_for_a_stopped_tunnel() {
    let (_gate, gate_port) = listener();
    let h = harness_with(
        gate_port,
        &config_with_reconnect_grace(),
        &tunnels_on(closed_port()),
    );
    append_log(&h, &reconnecting_log());
    // The service manager answers "inactive": nothing is reconnecting
    let out = h.run_with_env(&["watch", "--once", "--verbose"], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(!log_of(&h).contains(NOT_COUNTED), "{}", log_of(&h));
}

#[test]
fn a_tunnel_that_answers_is_recorded_as_up() {
    let (_gate, gate_port) = listener();
    let h = harness(gate_port, answering_port());
    pass(&h, &[]);
    let ledger = std::fs::read_to_string(h.config_path("lifecycle.json")).unwrap_or_default();
    assert!(
        ledger.contains("\"state\":\"up\"") || ledger.contains("\"state\": \"up\""),
        "a healthy running tunnel is up: {ledger}"
    );
}

/// The three tunnels of `TUNNELS`' shape, each on its own port
fn three_tunnels(ports: [u16; 3]) -> String {
    ["db", "cache", "queue"]
        .iter()
        .zip(ports)
        .map(|(name, port)| {
            TUNNELS
                .replace("name = \"db\"", &format!("name = \"{name}\""))
                .replace("local_port = 15432", &format!("local_port = {port}"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn most_tunnels_failing_at_once_are_still_judged_when_the_outage_check_is_off() {
    let (_gate, gate_port) = listener();
    let ports = [closed_port(), closed_port(), closed_port()];
    let h = harness_with(gate_port, CONFIG, &three_tunnels(ports));
    let stdout = pass(&h, &[]);
    for name in ["db", "cache", "queue"] {
        assert!(
            stdout.contains(&format!("demo.{name}: Failed(ProbeRefused)")),
            "{name} is judged on its own: {stdout}"
        );
    }
    assert!(!stdout.contains("no tunnel is judged"), "{stdout}");
}

#[test]
fn a_tunnel_that_keeps_failing_is_stopped_and_named_at_the_end_of_the_ladder() {
    let (_gate, gate_port) = listener();
    let db_port = closed_port();
    let h = harness(gate_port, db_port);
    let env = [("LSOF_PORT", db_port.to_string())];
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let ledger =
        |h: &Harness| std::fs::read_to_string(h.config_path("lifecycle.json")).unwrap_or_default();

    // A first refusal is only counted: nothing is stopped, so nothing failed
    pass(&h, &env);
    assert!(!ledger(&h).contains("failed"), "{}", ledger(&h));

    // The second trips the breaker, the third restarts and says why
    pass(&h, &env);
    pass(&h, &env);
    assert!(
        log_of(&h).contains("restarting it: it is running but refusing connections"),
        "{}",
        log_of(&h)
    );

    // Each restart that does not hold costs two passes more
    for _ in 0..12 {
        if log_of(&h).contains("stopped after") {
            break;
        }
        pass(&h, &env);
    }
    let log = log_of(&h);
    assert!(
        log.contains(
            "stopped after 4 restarts that did not hold: it is running but refusing connections. cursor (pid 4242) holds 2 of its connections."
        ),
        "{log}"
    );
    assert!(
        calls(&h)
            .iter()
            .filter(|c| c.contains("--user stop"))
            .count()
            >= 5,
        "four restarts and the final stop: {:?}",
        calls(&h)
    );
    // Stopped on purpose for a reason it logged: a failure, not a mystery
    assert!(ledger(&h).contains("failed"), "{}", ledger(&h));
}
