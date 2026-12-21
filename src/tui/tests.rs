//! Tests for the event loop in `mod.rs`: pollers, timers, lifecycle
//! announcements and the way messages land on the app. Kept beside the module
//! and not inside it so `super::*` still reaches its private items while the
//! file stays short enough to read.

use super::app::*;
use super::*;
use crate::state::{AccessTarget, PersistentTunnel, TunnelSpec, TunnelStatus};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

pub(super) fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[test]
fn a_poller_in_flight_is_not_due() {
    let mut p = Poller::due_now();
    assert!(p.due(Duration::from_secs(5)));
    let g = p.begin();
    assert!(!p.due(Duration::ZERO));
    assert!(p.finish(g));
    p.last = Instant::now() - Duration::from_secs(6);
    assert!(p.due(Duration::from_secs(5)));
}

#[test]
fn a_result_from_an_older_round_is_dropped() {
    let mut p = Poller::due_now();
    let old = p.begin();
    p.invalidate();
    assert!(!p.finish(old));
    let new = p.begin();
    assert!(
        !p.finish(old),
        "the old round must not free the new one's slot"
    );
    assert!(p.in_flight);
    assert!(p.finish(new));
}

#[test]
fn forcing_the_timers_leaves_a_round_in_flight_alone() {
    let mut timers = Timers::due();
    let g = timers.entries.begin();
    timers.force();
    assert!(
        !timers.entries.due(Duration::ZERO),
        "a second round started"
    );
    assert!(timers.entries.finish(g));
    assert!(
        timers.entries.due(app::DISCOVERY_EVERY),
        "the force was lost"
    );
}

#[test]
fn a_round_for_the_previous_account_is_dropped() {
    let mut app = App::new("dev");
    let mut timers = Timers::due();
    let old = timers.entries.begin();
    // What an account switch does when its op completes
    timers.account_changed();
    let stale = vec![TunnelEntry::new(
        access("db", 15432),
        TunnelStatus::Running,
        TunnelKind::Managed,
    )];
    apply_polled(
        &mut app,
        &mut timers,
        Msg::Entries("dev".to_string(), old, stale, HashSet::new()),
    );
    assert!(app.entries.is_empty(), "the old account's rows landed");

    let new = timers.entries.begin();
    apply_polled(
        &mut app,
        &mut timers,
        Msg::Entries("dev".to_string(), new, Vec::new(), HashSet::new()),
    );
    assert!(app.loaded, "the current round was refused");
}

#[test]
fn a_metrics_round_in_flight_is_not_started_twice() {
    let mut app = app_with_two();
    let mut timers = Timers::due();
    assert!(metrics_round(&mut app, &mut timers).is_some());
    timers.metrics.last = Instant::now() - app::METRICS_EVERY;
    assert!(metrics_round(&mut app, &mut timers).is_none());
}

// The sampler spawns a process ten times per round, so it only runs while
// there is a port for the count to be about
#[test]
fn nothing_listening_means_nothing_to_sample() {
    let mut app = app_with_two();
    assert!(ports_worth_sampling(&app));
    app.entries[0].status = TunnelStatus::Stopped;
    assert!(
        !ports_worth_sampling(&app),
        "a stopped tunnel has no clients to count, and the expose row has no local port"
    );
}

// What the round reports is the sampler's window, and reporting it ends
// it: carried over, a burst would be re-reported every five seconds until
// a larger one replaced it
#[test]
fn a_metrics_round_carries_the_peaks_and_starts_the_window_again() {
    let mut app = app_with_two();
    app.record_samples(std::collections::HashMap::from([(15432u16, 3u64)]));
    let mut timers = Timers::due();

    let round = metrics_round(&mut app, &mut timers).expect("every timer starts due");
    assert_eq!(round.peaks.get(&15432).copied(), Some(3));
    assert!(
        app.take_peaks().is_empty(),
        "the window still holds a count the round has already reported"
    );
    assert!(
        metrics_round(&mut app, &mut timers).is_none(),
        "the round did not reset its own clock"
    );
}

// Starting a tunnel empties its log, but the count measured during the
// run before it survives in memory. Without this, a restart writes
// `connections: 2 -> 0` into a fresh log, which reads as two clients
// having been here on this run and left.
#[test]
fn the_ops_that_empty_a_log_also_drop_the_count_it_belonged_to() {
    assert_eq!(empties_the_log(&Op::Start("db".to_string())), Some("db"));
    assert_eq!(empties_the_log(&Op::Restart("db".to_string())), Some("db"));
    assert_eq!(empties_the_log(&Op::ClearLog("db".to_string())), Some("db"));
    assert_eq!(
        empties_the_log(&Op::Stop("db".to_string())),
        None,
        "a stop leaves the log alone, and its clients really did go"
    );
}

#[test]
fn a_forgotten_count_makes_the_next_one_a_first_sight() {
    let mut app = app_with_two();
    app.entries[0].metrics = Some(crate::probe::TunnelMetrics {
        active_connections: 2,
        ..Default::default()
    });
    app.forget_metrics("db");
    assert!(
        app.entries[0].metrics.is_none(),
        "the count from the run before belongs to a log that is gone"
    );
}

pub(super) fn access(name: &str, local_port: u16) -> PersistentTunnel {
    PersistentTunnel {
        name: name.to_string(),
        account_name: "dev".to_string(),
        auto_start: false,
        spec: TunnelSpec::Access {
            target: AccessTarget::Instance {
                instance: "bastion".to_string(),
                zone: "europe-west1-b".to_string(),
            },
            remote_port: 5432,
            local_port,
        },
    }
}

pub(super) fn expose(name: &str, hostname: &str) -> PersistentTunnel {
    PersistentTunnel {
        name: name.to_string(),
        account_name: "dev".to_string(),
        auto_start: false,
        spec: TunnelSpec::Expose {
            local_target: "localhost:3000".to_string(),
            domain: "example.com".to_string(),
            hostname: hostname.to_string(),
            relay_port: 30001,
            private: false,
        },
    }
}

pub(super) fn app_with_two() -> App {
    let mut app = App::new("dev");
    app.entries = vec![
        TunnelEntry::new(
            access("db", 15432),
            TunnelStatus::Running,
            TunnelKind::Managed,
        ),
        TunnelEntry::new(
            expose("api", "api.example.com"),
            TunnelStatus::Running,
            TunnelKind::Managed,
        ),
    ];
    app
}

struct Said(std::cell::RefCell<Vec<String>>);

impl crate::notify::Notifier for Said {
    fn send(&self, n: &crate::notify::Notification) {
        self.0.borrow_mut().push(n.body.clone());
    }
}

// Both rows were last seen Up, then the world changed under them
pub(super) fn seeded(dir: &std::path::Path) {
    use crate::lifecycle::{transition_in, Cause, State};
    for name in ["db", "api"] {
        transition_in(dir, "dev", name, State::Up, Cause::Observed).expect("seed");
    }
}

fn observe_with(dir: &std::path::Path, fresh: bool, app: &App) -> Vec<String> {
    let said = Said(Default::default());
    observe_lifecycle(
        &Observer {
            dir,
            notifier: &said,
            cfg: crate::config::NotifyConfig::default(),
            watchdog_fresh: fresh,
            threshold: THRESHOLD,
        },
        &app.account,
        &app.entries,
    );
    said.0.into_inner()
}

#[test]
fn the_tui_stays_quiet_while_the_watchdog_heartbeat_is_fresh() {
    let dir = tempfile::tempdir().expect("tempdir");
    seeded(dir.path());
    let mut app = app_with_two();
    app.entries[0].status = TunnelStatus::Error;

    assert!(observe_with(dir.path(), true, &app).is_empty());
    assert_eq!(
        crate::lifecycle::stored_in(dir.path(), "dev", "db"),
        Some(crate::lifecycle::State::Up),
        "the ledger is the watchdog's to move while it is watching"
    );
}

#[test]
fn without_a_watchdog_the_tui_announces_a_tunnel_that_died() {
    let dir = tempfile::tempdir().expect("tempdir");
    seeded(dir.path());
    let mut app = app_with_two();
    app.entries[0].status = TunnelStatus::Error;

    let said = observe_with(dir.path(), false, &app);
    assert_eq!(said, ["db (dev) failed"]);
    assert!(
        observe_with(dir.path(), false, &app).is_empty(),
        "the next round finds the change already stored"
    );
}

#[test]
fn a_tunnel_that_goes_unhealthy_while_running_is_announced_by_the_tui() {
    let dir = tempfile::tempdir().expect("tempdir");
    seeded(dir.path());
    let mut app = app_with_two();
    app.entries[1].health = HealthStatus::Unhealthy;
    app.entries[1].health_failures = THRESHOLD;

    assert_eq!(
        observe_with(dir.path(), false, &app),
        ["api (dev) is unhealthy"]
    );
}

#[test]
fn two_changes_in_one_health_round_are_one_notification() {
    let dir = tempfile::tempdir().expect("tempdir");
    seeded(dir.path());
    let mut app = app_with_two();
    for entry in &mut app.entries {
        entry.health = HealthStatus::Unhealthy;
        entry.health_failures = THRESHOLD;
    }

    assert_eq!(
        observe_with(dir.path(), false, &app),
        ["2 tunnels: 2 unhealthy"]
    );
}

// The watchdog's default: a probe has to fail this many rounds in a row
const THRESHOLD: u32 = 2;

fn round(app: &mut App, timers: &mut Timers, round: HealthRound) {
    let generation = timers.health.begin();
    apply_polled(
        app,
        timers,
        Msg::Health("dev".to_string(), generation, round),
    );
}

fn api_is(health: HealthStatus) -> HealthRound {
    vec![("api".to_string(), health)].into()
}

#[test]
fn one_failed_probe_followed_by_a_healthy_one_is_never_announced() {
    let dir = tempfile::tempdir().expect("tempdir");
    seeded(dir.path());
    let mut app = app_with_two();
    let mut timers = Timers::due();

    round(&mut app, &mut timers, api_is(HealthStatus::Unhealthy));
    assert!(observe_with(dir.path(), false, &app).is_empty());
    round(&mut app, &mut timers, api_is(HealthStatus::Healthy));
    assert!(observe_with(dir.path(), false, &app).is_empty());
    assert_eq!(app.entries[1].health_failures, 0, "a pass clears the run");
}

#[test]
fn failed_probes_in_a_row_are_announced_once_at_the_threshold() {
    let dir = tempfile::tempdir().expect("tempdir");
    seeded(dir.path());
    let mut app = app_with_two();
    let mut timers = Timers::due();

    round(&mut app, &mut timers, api_is(HealthStatus::Unhealthy));
    assert!(observe_with(dir.path(), false, &app).is_empty());
    round(&mut app, &mut timers, api_is(HealthStatus::Unhealthy));
    assert_eq!(
        observe_with(dir.path(), false, &app),
        ["api (dev) is unhealthy"]
    );
    round(&mut app, &mut timers, api_is(HealthStatus::Unhealthy));
    assert!(observe_with(dir.path(), false, &app).is_empty());
}

#[test]
fn a_round_that_could_not_judge_shows_the_failure_but_does_not_count_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    seeded(dir.path());
    let mut app = app_with_two();
    let mut timers = Timers::due();

    for _ in 0..3 {
        let mut offline = api_is(HealthStatus::Unhealthy);
        offline.judged = false;
        round(&mut app, &mut timers, offline);
        assert!(observe_with(dir.path(), false, &app).is_empty());
    }
    assert_eq!(app.entries[1].health, HealthStatus::Unhealthy);
    assert_eq!(app.entries[1].health_failures, 0);
}

#[test]
fn a_probe_that_failed_while_gcloud_reconnects_is_not_counted() {
    let dir = tempfile::tempdir().expect("tempdir");
    seeded(dir.path());
    let mut app = app_with_two();
    let mut timers = Timers::due();

    for _ in 0..3 {
        let mut reconnecting = api_is(HealthStatus::Unhealthy);
        reconnecting.uncounted = vec!["api".to_string()];
        round(&mut app, &mut timers, reconnecting);
        assert!(observe_with(dir.path(), false, &app).is_empty());
    }
    assert_eq!(app.entries[1].health_failures, 0);
}

#[test]
fn a_reload_between_rounds_keeps_the_run_of_failures() {
    let mut app = app_with_two();
    let mut timers = Timers::due();

    round(&mut app, &mut timers, api_is(HealthStatus::Unhealthy));
    let fresh = app_with_two().entries;
    app.replace_entries(fresh, HashSet::new());
    assert_eq!(app.entries[1].health_failures, 1);

    let mut stopped = app_with_two().entries;
    stopped[1].status = TunnelStatus::Stopped;
    app.replace_entries(stopped, HashSet::new());
    assert_eq!(
        app.entries[1].health_failures, 0,
        "a stop ends the run, as it ends the verdict"
    );
}

#[test]
fn expired_credentials_are_announced_on_the_first_round() {
    let dir = tempfile::tempdir().expect("tempdir");
    seeded(dir.path());
    let mut app = app_with_two();
    let mut timers = Timers::due();

    round(&mut app, &mut timers, api_is(HealthStatus::AuthExpired));
    assert_eq!(observe_with(dir.path(), false, &app).len(), 1);
}

// Three running access tunnels, probed with these verdicts
fn probed(verdicts: [HealthStatus; 3]) -> Vec<(String, PersistentTunnel, HealthStatus)> {
    ["db", "cache", "queue"]
        .into_iter()
        .zip(verdicts)
        .enumerate()
        .map(|(i, (name, h))| (name.to_string(), access(name, 15432 + i as u16), h))
        .collect()
}

#[tokio::test]
async fn a_healthy_round_never_asks_the_network() {
    use HealthStatus::Healthy;
    let asked = std::cell::Cell::new(false);
    let round = gate_round_with(
        probed([Healthy, Healthy, Healthy]),
        false,
        false,
        || {
            asked.set(true);
            async { false }
        },
        |_| false,
    )
    .await;
    assert!(!asked.get());
    assert!(round.judged);
}

#[tokio::test]
async fn a_failure_with_the_network_down_is_not_judged() {
    use HealthStatus::{Healthy, Unhealthy};
    let round = gate_round_with(
        probed([Unhealthy, Healthy, Healthy]),
        false,
        false,
        || async { false },
        |_| false,
    )
    .await;
    assert!(!round.judged);
}

#[tokio::test]
async fn only_a_failed_tunnel_with_the_grace_on_is_excused_for_reconnecting() {
    use HealthStatus::{Healthy, Unhealthy};
    let gcloud_reconnecting = |_: &PersistentTunnel| true;
    let grace_off = gate_round_with(
        probed([Unhealthy, Healthy, Healthy]),
        false,
        false,
        || async { true },
        gcloud_reconnecting,
    )
    .await;
    assert!(grace_off.uncounted.is_empty(), "the grace is a setting");

    let grace_on = gate_round_with(
        probed([Unhealthy, Healthy, Healthy]),
        false,
        true,
        || async { true },
        gcloud_reconnecting,
    )
    .await;
    assert_eq!(
        grace_on.uncounted,
        ["db"],
        "a passing probe needs no excuse"
    );
}

#[test]
fn a_round_is_not_judged_offline_or_in_a_partial_outage() {
    // Nothing failed: there is nothing to excuse
    assert!(round_judged(0, 3, false, true));
    // The network is down and something failed
    assert!(!round_judged(1, 3, false, false));
    // Reachable, but most tunnels failed together
    assert!(!round_judged(2, 3, true, true));
    assert!(
        round_judged(2, 3, true, false),
        "only when the setting is on"
    );
    // Reachable and only one tunnel failed
    assert!(round_judged(1, 3, true, true));
}

#[test]
fn a_row_with_an_operation_in_flight_is_not_judged() {
    let dir = tempfile::tempdir().expect("tempdir");
    seeded(dir.path());
    let mut app = app_with_two();
    app.entries[0].status = TunnelStatus::Stopped;
    app.entries[0].pending = Some(PendingOp {
        verb: "start",
        since: Instant::now(),
    });

    assert!(observe_with(dir.path(), false, &app).is_empty());
}

#[test]
fn a_tunnel_the_user_stopped_is_not_announced_by_the_tui() {
    let dir = tempfile::tempdir().expect("tempdir");
    seeded(dir.path());
    crate::lifecycle::transition_in(
        dir.path(),
        "dev",
        "db",
        crate::lifecycle::State::Stopped,
        crate::lifecycle::Cause::User,
    )
    .expect("record");
    let mut app = app_with_two();
    app.entries[0].status = TunnelStatus::Stopped;

    assert!(observe_with(dir.path(), false, &app).is_empty());
}

// Every timer starts due, but entries arrive asynchronously, so the first
// tick finds no entries at all. Spending the health slot there left every
// row reading `?` for a full period, while latency — on a five-second
// period — filled in almost at once.
#[test]
fn an_empty_list_does_not_spend_the_health_slot() {
    let mut app = App::new("dev");
    let mut timers = Timers::due();
    assert!(health_round(&mut app, &mut timers).is_empty());

    app.entries = vec![TunnelEntry::new(
        access("db", 15432),
        TunnelStatus::Running,
        TunnelKind::Managed,
    )];
    let targets = health_round(&mut app, &mut timers);
    assert_eq!(
        targets.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
        ["db"],
        "the slot was still there when the entries arrived"
    );
}

// A round in flight is not a round with nothing to say: `?` means the probe
// found nothing to measure, so a row still waiting for its first answer
// says `…` instead, and a verdict already on screen stays until the next
// one lands.
#[test]
fn a_first_round_says_checking_and_a_later_one_leaves_the_verdict_alone() {
    let mut app = app_with_two();
    let mut timers = Timers::due();
    let _ = health_round(&mut app, &mut timers);
    assert!(
        app.entries
            .iter()
            .all(|e| e.health == HealthStatus::Checking),
        "{:?}",
        app.entries.iter().map(|e| e.health).collect::<Vec<_>>()
    );

    app.entries[0].health = HealthStatus::Healthy;
    timers.health.last = Instant::now() - app::HEALTH_EVERY;
    let _ = health_round(&mut app, &mut timers);
    assert_eq!(app.entries[0].health, HealthStatus::Healthy);
}

// `;` clears the list, so the next load is all new names with no health to
// carry. Without this the account just switched to reads `?` for a period.
#[test]
fn entries_that_bring_no_health_make_the_next_round_due() {
    let mut app = app_with_two();
    let mut timers = Timers::due();
    let _ = health_round(&mut app, &mut timers);
    assert!(
        health_round(&mut app, &mut timers).is_empty(),
        "a spent slot does not come back on its own"
    );

    app.replace_entries(
        vec![TunnelEntry::new(
            access("other", 15999),
            TunnelStatus::Running,
            TunnelKind::Managed,
        )],
        HashSet::new(),
    );
    assert_eq!(
        health_round(&mut app, &mut timers).len(),
        1,
        "a name with no carried health is probed at once"
    );
}

// Health carried across a stop meant the next start read as "healthy
// again" or "still unhealthy" by how the last run happened to end, not by
// what this one did
#[test]
fn health_resets_when_a_tunnel_stops() {
    let mut app = app_with_two();
    app.entries[0].health = HealthStatus::Unhealthy;
    app.entries[1].health = HealthStatus::Healthy;
    let round = |status| {
        vec![
            TunnelEntry::new(access("db", 15432), status, TunnelKind::Managed),
            TunnelEntry::new(
                expose("api", "api.example.com"),
                TunnelStatus::Running,
                TunnelKind::Managed,
            ),
        ]
    };

    app.replace_entries(round(TunnelStatus::Stopped), HashSet::new());
    assert_eq!(app.entries[0].health, HealthStatus::Unknown);
    assert_eq!(
        app.entries[1].health,
        HealthStatus::Healthy,
        "a tunnel that is still running keeps what it was last measured as"
    );

    app.entries[0].health = HealthStatus::Healthy;
    app.replace_entries(round(TunnelStatus::Error), HashSet::new());
    assert_eq!(app.entries[0].health, HealthStatus::Unknown);
}

#[test]
fn j_moves_down_and_stop_acts_on_the_selected_tunnel() {
    let mut app = app_with_two();
    assert_eq!(
        app.handle_key(key(KeyCode::Char('S'))),
        Some(Op::Stop("db".to_string()))
    );
    assert_eq!(app.handle_key(key(KeyCode::Char('j'))), None);
    assert_eq!(app.selected, 1);
    assert_eq!(
        app.handle_key(key(KeyCode::Char('S'))),
        Some(Op::Stop("api".to_string()))
    );
}

#[test]
fn a_start_or_stop_that_would_change_nothing_is_a_noop_that_says_why() {
    let rows = [
        (None, 's', "already running"),
        (Some(TunnelStatus::Stopped), 'S', "not running"),
    ];
    for (status, key_pressed, says) in rows {
        let mut app = app_with_two();
        if let Some(status) = status {
            app.entries[0].status = status;
        }
        assert_eq!(
            app.handle_key(key(KeyCode::Char(key_pressed))),
            None,
            "{key_pressed}"
        );
        let status = app
            .status
            .clone()
            .unwrap_or_else(|| panic!("{key_pressed}: no status message"));
        assert!(status.contains(says), "{key_pressed}: {status}");
    }
}

#[test]
fn s_lowercase_starts_a_stopped_tunnel() {
    let mut app = app_with_two();
    app.entries[0].status = TunnelStatus::Stopped;
    assert_eq!(
        app.handle_key(key(KeyCode::Char('s'))),
        Some(Op::Start("db".to_string()))
    );
}

// A log that filled with a previous run's gcloud tracebacks is noise the
// user can clear from the row it belongs to, and the panel empties with it
// rather than showing lines the file no longer holds
#[test]
fn l_clears_the_selected_tunnels_log_and_the_panel_with_it() {
    let mut app = app_with_two();
    app.logs = vec!["ERROR: [243] Connection reset by peer".to_string()];
    assert_eq!(
        app.handle_key(key(KeyCode::Char('L'))),
        Some(Op::ClearLog("db".to_string()))
    );
    assert!(app.logs.is_empty(), "{:?}", app.logs);
}

// Up on the first row keeps the row it is on, so the panel keeps the log it
// is already showing. Clearing it there emptied a pane the loop then had no
// reason to refill, because it refetches on a change of selected name and
// the name had not changed: the tunnel read as silent until the log timer
// came round. The last row is the same clamp at the other end.
#[test]
fn a_selection_that_cannot_move_keeps_the_log_on_screen() {
    let mut app = app_with_two();
    app.logs = vec!["2026-10-23T23:16:59Z gtunnel: starting".to_string()];
    app.handle_key(key(KeyCode::Up));
    assert_eq!(app.selected, 0);
    assert!(!app.logs.is_empty(), "{:?}", app.logs);

    app.selected = app.entries.len() - 1;
    app.handle_key(key(KeyCode::Down));
    assert_eq!(app.selected, app.entries.len() - 1);
    assert!(!app.logs.is_empty(), "{:?}", app.logs);

    // A move that does land on another tunnel still drops the stale pane
    app.selected = 0;
    app.handle_key(key(KeyCode::Down));
    assert!(app.logs.is_empty(), "{:?}", app.logs);
}

// An ephemeral run writes to the terminal that started it, so there is no
// file to clear and saying so beats a silent no-op
#[test]
fn clearing_the_log_of_a_run_says_it_has_none() {
    let mut app = app_with_two();
    app.entries[0].kind = TunnelKind::Ephemeral;
    assert_eq!(app.handle_key(key(KeyCode::Char('L'))), None);
    let status = app.status.clone().expect("a status message");
    assert!(status.contains("log"), "{status}");
}

#[test]
fn an_external_tunnel_refuses_every_action_and_says_why() {
    let mut app = app_with_two();
    app.entries[0].kind = TunnelKind::External;
    assert_eq!(app.handle_key(key(KeyCode::Char('s'))), None);
    let status = app.status.clone().expect("a status message");
    assert!(
        status.contains("not managed by gtunnel") && status.contains("start"),
        "{status}"
    );
}

// A failed operation and a successful one both end up on the status line,
// so the line has to say which one it is
#[test]
fn a_failed_operation_marks_the_status_line() {
    let mut app = app_with_two();
    app.apply(OpResult {
        message: "permission denied".to_string(),
        ok: false,
        zone_needed: None,
        reload: false,
        from_create: false,
        from_account: false,
        name: None,
        account: "dev".to_string(),
    });
    assert_eq!(app.status.as_deref(), Some("permission denied"));
    assert!(app.status_error, "a failure must be marked");

    app.apply(OpResult {
        message: "db starting".to_string(),
        ok: true,
        zone_needed: None,
        reload: true,
        from_create: false,
        from_account: false,
        name: None,
        account: "dev".to_string(),
    });
    assert!(!app.status_error, "success must clear the mark");
}

#[test]
fn the_demo_is_always_loaded() {
    let mut app = App::new_demo();
    assert!(app.loaded);
    app.handle_key(key(KeyCode::Char(';')));
    assert!(app.loaded, "the demo carries its own data across accounts");
}

// The demo has no gcloud behind it, so every list a form asks for is answered
// from placeholder data; otherwise its pickers never open and a recording of
// the forms shows only the text fields they fall back to
#[test]
fn the_demo_answers_every_list_a_form_asks_for() {
    let mut app = App::new_demo();
    app.handle_key(key(KeyCode::Char(':')));
    app.handle_key(key(KeyCode::Char('a')));
    app.answer_demo_lists();
    assert_eq!(app.input_mode, InputMode::AccountConfigurationPick);
    assert!(!app.want_configurations, "the request is answered once");
    let active = &app.filtered_configurations()[app.configuration_selected];
    assert_eq!(active.name, "demo");
    assert!(
        app.configurations_list.iter().any(|c| c.project.is_none()),
        "one row shows the refusal"
    );

    app.handle_key(key(KeyCode::Esc));
    app.handle_key(key(KeyCode::Char('e')));
    app.answer_demo_lists();
    assert_eq!(app.input_mode, InputMode::AccountProjectPick);
    app.handle_key(key(KeyCode::Enter));
    app.answer_demo_lists();
    assert_eq!(app.input_mode, InputMode::AccountZonePick);
    assert_eq!(app.filtered_zones()[app.zone_selected], "europe-west1-b");

    let mut app = App::new_demo();
    app.handle_key(key(KeyCode::Char('a')));
    app.handle_key(key(KeyCode::Char('1')));
    for c in "postgres".chars() {
        app.handle_key(key(KeyCode::Char(c)));
    }
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.input_mode, InputMode::AddInstance);
    app.answer_demo_lists();
    assert!(!app.instances.is_empty(), "the instance picker has rows");
}

#[test]
fn a_failed_load_reaches_the_status_line_and_leaves_the_list_loading() {
    let mut app = App::new("dev");
    app.load_failed("tunnels.toml is not valid");
    let status = app.status.clone().expect("a status message");
    assert!(status.contains("tunnels.toml is not valid"), "{status}");
    assert!(app.status_error, "a failure must be marked");
    assert!(!app.loaded, "a failed load is not an answer");
}

pub(super) fn keymap_fixture() -> App {
    let mut app = App::new("dev");
    app.accounts = vec!["dev".to_string(), "prod".to_string()];
    app.entries = vec![
        TunnelEntry::new(
            access("db", 15432),
            TunnelStatus::Running,
            TunnelKind::Managed,
        ),
        TunnelEntry::new(
            access("cache", 16379),
            TunnelStatus::Running,
            TunnelKind::Managed,
        ),
        TunnelEntry::new(
            access("queue", 15672),
            TunnelStatus::Running,
            TunnelKind::Managed,
        ),
    ];
    app.entries[1].health = HealthStatus::Healthy;
    app.selected = 1;
    app
}

// Stand-ins for the clipboard and the browser. `App::new` already refuses
// both under test, so a test that forgets to install these fails loudly
// instead of copying to the clipboard of the machine running it.
pub(super) fn copy_ok(_: &str) -> anyhow::Result<()> {
    Ok(())
}

pub(super) fn open_ok(_: &str) -> anyhow::Result<()> {
    Ok(())
}

fn copy_fails(_: &str) -> anyhow::Result<()> {
    anyhow::bail!("no clipboard")
}

fn open_fails(_: &str) -> anyhow::Result<()> {
    anyhow::bail!("no browser")
}

#[test]
fn c_and_o_report_a_clipboard_or_browser_that_failed() {
    let mut app = keymap_fixture();
    app.clipboard = copy_fails;
    app.opener = open_fails;
    app.logs = vec!["line 1".to_string()];
    app.handle_key(key(KeyCode::Char('c')));
    assert_eq!(app.status.as_deref(), Some("could not copy: no clipboard"));
    app.handle_key(key(KeyCode::Char('l')));
    assert_eq!(
        app.status.as_deref(),
        Some("could not copy log: no clipboard")
    );
    app.handle_key(key(KeyCode::Char('o')));
    assert_eq!(
        app.status.as_deref(),
        Some("could not open http://localhost:16379: no browser")
    );
}

#[test]
fn l_on_an_empty_log_says_so() {
    let mut app = keymap_fixture();
    app.clipboard = copy_ok;
    app.logs.clear();
    app.handle_key(key(KeyCode::Char('l')));
    assert_eq!(app.status.as_deref(), Some("log for cache is empty"));
}

#[test]
fn l_copies_the_log_and_triggers_a_flash_message() {
    let mut app = keymap_fixture();
    app.clipboard = copy_ok;
    app.logs = vec![
        "sample log line 1".to_string(),
        "sample log line 2".to_string(),
    ];
    app.handle_key(key(KeyCode::Char('l')));
    assert_eq!(app.status.as_deref(), Some("copied 2 log lines for cache"));
    assert_eq!(app.flash_message(), Some("copied 2 log lines for cache"));
}

#[test]
fn c_and_o_do_nothing_without_a_selected_tunnel() {
    let mut app = App::new("dev");
    app.clipboard = copy_ok;
    app.opener = open_ok;
    assert!(app.handle_key(key(KeyCode::Char('c'))).is_none());
    assert!(app.handle_key(key(KeyCode::Char('l'))).is_none());
    assert!(app.handle_key(key(KeyCode::Char('o'))).is_none());
    assert_eq!(app.status, None);
}

// The scroll keys are the help page's alone: in the list `j` and `k` move the
// selection and the rest are not bound, and none may leak a position into a
// page that is closed
#[test]
fn the_scroll_keys_leave_the_help_position_alone_outside_the_page() {
    let mut app = app_with_two();
    for code in [
        KeyCode::Char('j'),
        KeyCode::Char('k'),
        KeyCode::PageDown,
        KeyCode::PageUp,
        KeyCode::Char('g'),
        KeyCode::Char('G'),
    ] {
        app.handle_key(key(code));
        assert_eq!(app.help_scroll, 0, "{code:?}");
        assert_eq!(app.input_mode, InputMode::Normal, "{code:?}");
    }
}

#[test]
fn semicolon_cycles_to_the_next_account() {
    let mut app = app_with_two();
    app.accounts = vec!["dev".to_string(), "prod".to_string()];
    app.handle_key(key(KeyCode::Char(';')));
    assert_eq!(app.account, "prod");
    app.handle_key(key(KeyCode::Char(';')));
    assert_eq!(app.account, "dev");
}

// The subtitle under the account name is wrong the moment it lags the name,
// so both must come from the same switch.
#[test]
fn semicolon_carries_the_project_with_the_account() {
    let mut app = app_with_two();
    app.accounts = vec!["dev".to_string(), "prod".to_string()];
    app.projects = [
        ("dev".to_string(), "sample-dev-1".to_string()),
        ("prod".to_string(), "sample-prod-2".to_string()),
    ]
    .into();
    app.account = "dev".to_string();
    assert_eq!(app.project(), "sample-dev-1");
    app.handle_key(key(KeyCode::Char(';')));
    assert_eq!(app.account, "prod");
    assert_eq!(app.project(), "sample-prod-2");
    app.projects.clear();
    assert_eq!(app.project(), "", "an unknown account has no project");
}

// The relay was read once for the account on screen, so `;` left the next
// account with the first one's Public flow and domain picker.
#[test]
fn semicolon_carries_the_relay_with_the_account() {
    use crate::config::{Account, Config, DomainConfig, ExposeConfig};
    let account = |name: &str, expose: Option<ExposeConfig>| Account {
        name: name.to_string(),
        gcloud_configuration: name.to_string(),
        project: format!("sample-{name}"),
        default_zone: "europe-west1-b".to_string(),
        impersonate_service_account: None,
        credential_file: None,
        expose,
    };
    let relay = ExposeConfig {
        relay_instance: "relay".to_string(),
        relay_zone: "europe-west1-b".to_string(),
        network: "default".to_string(),
        default_domain: "app.example.test".to_string(),
        domains: vec![DomainConfig {
            domain: "app.example.test".to_string(),
            managed_zone: "app-zone".to_string(),
        }],
    };
    let config = Config {
        selected_account: "dev".to_string(),
        accounts: vec![account("dev", Some(relay)), account("prod", None)],
        ..Default::default()
    };
    let mut app = App::new("dev");
    app.reload_config(&config);
    assert!(app.has_relay, "dev has a relay");
    assert_eq!(app.domains, vec!["app.example.test".to_string()]);

    app.handle_key(key(KeyCode::Char(';')));
    assert_eq!(app.account, "prod");
    assert!(!app.has_relay, "prod has none, the name alone moved");
    assert!(app.domains.is_empty(), "{:?}", app.domains);
    assert_eq!(keys(&mut app, "a2"), None);
    let status = app.status.clone().expect("a status message");
    assert!(status.contains("relay up"), "{status}");

    app.input_mode = InputMode::Normal;
    app.handle_key(key(KeyCode::Char(';')));
    assert_eq!(app.account, "dev");
    assert!(app.has_relay, "coming back restores the relay");
    assert_eq!(app.domains, vec!["app.example.test".to_string()]);
}

// Cells, not text: the list is a table only if every row's columns start
// where the header's do, which a substring search cannot say
pub(super) fn screen(app: &App, width: u16, height: u16) -> ratatui::buffer::Buffer {
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|f| ui::render(f, app)).unwrap();
    terminal.backend().buffer().clone()
}

// Every cell's symbol with no separator, so a `contains` can match across a
// row boundary: use `screen_rows` when a row must stay a row
pub(super) fn screen_text(app: &App, width: u16, height: u16) -> String {
    screen(app, width, height)
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}

// Indexed by cell, never `content()`, so a wide glyph keeps the column the
// terminal gives it
pub(super) fn screen_rows(app: &App, width: u16, height: u16) -> Vec<String> {
    let buffer = screen(app, width, height);
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect()
}

pub(super) fn line_text(line: &ratatui::text::Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

pub(super) fn keys(app: &mut App, sequence: &str) -> Option<Op> {
    let mut last = None;
    for c in sequence.chars() {
        let code = match c {
            '\n' => KeyCode::Enter,
            '\u{2193}' => KeyCode::Down,
            other => KeyCode::Char(other),
        };
        if let Some(op) = app.handle_key(key(code)) {
            last = Some(op);
        }
    }
    last
}

pub(super) fn at_the_name_prompt() -> App {
    let mut app = app_with_two();
    keys(&mut app, "a1");
    assert_eq!(app.input_mode, InputMode::AddName);
    app
}

#[test]
fn a_name_the_dialog_cannot_take_is_refused_in_place_with_a_reason() {
    let rows = [("db", "'db'"), ("Db!", "lowercase")];
    for (typed, reason) in rows {
        let mut app = at_the_name_prompt();
        keys(&mut app, &format!("{typed}\n"));
        assert_eq!(
            app.input_mode,
            InputMode::AddName,
            "{typed}: advanced past the refusal"
        );
        assert_eq!(app.input, typed, "{typed}: the typed text was discarded");
        let error = app
            .draft_error
            .as_deref()
            .unwrap_or_else(|| panic!("{typed}: no message"));
        assert!(
            error.contains(reason),
            "{typed}: does not give the reason: {error}"
        );
    }
}

#[test]
fn a_name_that_collides_with_an_unmanaged_row_is_refused() {
    let mut app = at_the_name_prompt();
    app.entries.push(TunnelEntry::new(
        access("cache", 16379),
        TunnelStatus::Running,
        TunnelKind::External,
    ));
    keys(&mut app, "cache\n");
    assert_eq!(app.input_mode, InputMode::AddName);
}

#[test]
fn an_instance_list_that_could_not_be_read_says_so() {
    let mut app = at_the_name_prompt();
    keys(&mut app, "cache\n");
    assert_eq!(app.input_mode, InputMode::AddInstance);
    app.instances_failed("gcloud exited 1");
    assert!(app.status_error);
    let status = app.status.as_deref().expect("no status");
    assert!(status.contains("gcloud exited 1"), "no reason: {status}");
    let error = app
        .draft_error
        .as_deref()
        .expect("nothing inside the dialog");
    assert!(error.contains("gcloud exited 1"), "no reason: {error}");
}

#[test]
fn an_instance_the_picker_never_offered_can_still_be_typed() {
    let mut app = at_the_name_prompt();
    app.default_zone = "europe-west1-b".to_string();
    keys(&mut app, "cache\n");
    app.instances_failed("gcloud exited 1");
    assert!(app.instances.is_empty());
    keys(&mut app, "bastion\n");
    assert_eq!(app.input_mode, InputMode::AddJumpHost);
    assert_eq!(app.draft.instance, "bastion");
    assert_eq!(app.draft.zone, "", "left for the add to look up");
    assert!(app.draft_error.is_none(), "an accepted name kept the error");
}

#[test]
fn the_suggested_port_is_the_one_the_cli_would_allocate() {
    use crate::state::{allocate_port, ACCESS_PORT_BASE, ACCESS_PORT_SPAN};
    let mut app = app_with_two();
    let first = allocate_port(
        "cache",
        ACCESS_PORT_BASE,
        ACCESS_PORT_SPAN,
        &Default::default(),
        |_| true,
    )
    .expect("a free port");
    assert_eq!(app.suggested_local_port("cache"), first);

    // Another account holds the name's first choice, which `entries` (the
    // selected account only) cannot show
    app.used_ports = [first].into();
    let next = allocate_port(
        "cache",
        ACCESS_PORT_BASE,
        ACCESS_PORT_SPAN,
        &app.used_ports,
        |_| true,
    )
    .expect("a free port");
    assert_ne!(next, first);
    assert_eq!(app.suggested_local_port("cache"), next);
}

#[test]
fn a_typed_instance_leaves_the_zone_for_the_add_to_look_up() {
    let mut app = at_the_name_prompt();
    app.default_zone = "europe-west1-b".to_string();
    app.instances = vec![InstanceChoice {
        name: "my-instance".to_string(),
        zone: "europe-west4-a".to_string(),
        hidden: false,
        iap: false,
    }];
    keys(&mut app, "cache\nbastion\n");
    assert_eq!(app.input_mode, InputMode::AddJumpHost);
    assert_eq!(app.draft.instance, "bastion");
    assert_eq!(app.draft.zone, "", "the account default was assumed");
}

#[test]
fn a_typed_instance_needs_no_default_zone_to_go_on() {
    let mut app = at_the_name_prompt();
    app.default_zone = String::new();
    keys(&mut app, "cache\nbastion\n");
    assert_eq!(app.input_mode, InputMode::AddJumpHost);
    assert!(app.draft_error.is_none(), "{:?}", app.draft_error);
}

fn zone_unresolved(prefill: &str) -> OpResult {
    OpResult {
        zone_needed: Some(prefill.to_string()),
        message: "Instance 'bastion' exists in several zones".to_string(),
        ..failed("")
    }
}

fn submitted_with_a_typed_instance(default_zone: &str) -> App {
    let mut app = at_the_name_prompt();
    app.default_zone = default_zone.to_string();
    keys(&mut app, "cache\nbastion\n\n5432\n");
    assert_eq!(app.input_mode, InputMode::AddLocalPort);
    let op = keys(&mut app, "\n");
    assert!(matches!(op, Some(Op::Create(_))), "{op:?}");
    app
}

#[test]
fn a_create_that_cannot_find_the_zone_reopens_at_a_zone_step_prefilled() {
    let mut app = submitted_with_a_typed_instance("europe-west1-b");
    app.apply(zone_unresolved("europe-west1-b"));
    assert_eq!(app.input_mode, InputMode::AddZone);
    assert_eq!(app.input, "europe-west1-b", "the default is the prefill");
    assert!(app
        .draft_error
        .as_deref()
        .unwrap_or("")
        .contains("several zones"));
    assert_eq!(
        app.draft.instance, "bastion",
        "the rest of the draft stayed"
    );
}

#[test]
fn a_failed_lookup_reopens_at_the_zone_step_with_the_default_prefilled() {
    let mut app = submitted_with_a_typed_instance("europe-west4-a");
    app.apply(OpResult {
        message: "could not look up the zone of instance 'bastion': forbidden".to_string(),
        ..zone_unresolved("europe-west4-a")
    });
    assert_eq!(app.input_mode, InputMode::AddZone);
    assert_eq!(app.input, "europe-west4-a");
    let op = keys(&mut app, "\n");
    match op {
        Some(Op::Create(draft)) => assert_eq!(draft.zone, "europe-west4-a"),
        other => panic!("Enter should keep the default, got {other:?}"),
    }
}

#[test]
fn the_zone_step_is_blank_when_no_default_zone_is_known() {
    let mut app = submitted_with_a_typed_instance("");
    app.apply(zone_unresolved(""));
    assert_eq!(app.input_mode, InputMode::AddZone);
    assert_eq!(app.input, "");
    let op = keys(&mut app, "\n");
    assert!(op.is_none(), "an empty zone was submitted");
    assert_eq!(app.input_mode, InputMode::AddZone);
}

#[test]
fn a_zone_typed_at_the_zone_step_is_sent_with_the_resubmitted_create() {
    let mut app = submitted_with_a_typed_instance("");
    app.apply(zone_unresolved(""));
    let op = keys(&mut app, "us-central1-a\n");
    match op {
        Some(Op::Create(draft)) => {
            assert_eq!(draft.zone, "us-central1-a");
            assert_eq!(draft.instance, "bastion");
        }
        other => panic!("expected a create, got {other:?}"),
    }
    assert_eq!(app.input_mode, InputMode::Normal);
}

#[test]
fn the_zone_step_counts_as_an_extra_sixth_step() {
    assert_eq!(InputMode::AddZone.step(TunnelMode::Access), Some((6, 6)));
    assert_eq!(
        InputMode::AddLocalPort.step(TunnelMode::Access),
        Some((5, 5))
    );
}

#[test]
fn accepting_a_typed_instance_clears_the_failed_list_error_from_the_status_line() {
    let mut app = at_the_name_prompt();
    app.default_zone = "europe-west1-b".to_string();
    keys(&mut app, "cache\n");
    app.instances_failed("gcloud exited 1");
    keys(&mut app, "bastion\n");
    assert!(!app.status_error, "a standing error about the list");
    let status = app.status.as_deref().unwrap_or("");
    assert!(!status.contains("gcloud exited 1"), "{status}");
}

#[test]
fn a_failed_instance_list_becomes_a_message_carrying_the_reason() {
    let failed = instances_msg(Err(anyhow::anyhow!("gcloud exited 1")));
    match failed {
        Msg::InstancesFailed(reason) => assert_eq!(reason, "gcloud exited 1"),
        _ => panic!("the error was dropped"),
    }
    assert!(matches!(instances_msg(Ok(Vec::new())), Msg::Instances(_)));
}

#[test]
fn enter_on_an_empty_instance_step_asks_for_a_name_inside_the_dialog() {
    let mut app = at_the_name_prompt();
    keys(&mut app, "cache\n\n");
    assert_eq!(app.input_mode, InputMode::AddInstance);
    assert!(app.draft_error.is_some());
}

#[test]
fn a_valid_new_name_advances_to_the_instance_step() {
    let mut app = at_the_name_prompt();
    keys(&mut app, "cache\n");
    assert_eq!(app.input_mode, InputMode::AddInstance);
    assert_eq!(app.draft.name, "cache");
    assert!(app.draft_error.is_none());
}

#[test]
fn typing_again_clears_the_refusal() {
    let mut app = at_the_name_prompt();
    keys(&mut app, "db\n");
    keys(&mut app, "2");
    assert!(app.draft_error.is_none());
}

#[test]
fn adding_an_access_tunnel_walks_the_prompts_and_creates_it() {
    let mut app = app_with_two();
    app.instances = vec![InstanceChoice {
        name: "bastion".to_string(),
        zone: "europe-west1-b".to_string(),
        hidden: false,
        iap: false,
    }];

    // a, mode 1, name, instance, host (empty: the instance itself), ports
    let op = keys(&mut app, "a1cache\n\n\n5432\n\n");
    assert_eq!(
        op,
        Some(Op::Create(NewTunnel {
            account: "dev".to_string(),
            name: "cache".to_string(),
            mode: TunnelMode::Access,
            instance: "bastion".to_string(),
            zone: "europe-west1-b".to_string(),
            remote_port: 5432,
            local_port: 15870,
            ..NewTunnel::default()
        }))
    );
    assert_eq!(app.input_mode, InputMode::Normal);
}

pub(super) fn failed(message: &str) -> OpResult {
    OpResult {
        message: message.to_string(),
        ok: false,
        zone_needed: None,
        reload: false,
        from_create: true,
        from_account: false,
        name: None,
        account: "dev".to_string(),
    }
}

fn unrelated(ok: bool, message: &str) -> OpResult {
    OpResult {
        message: message.to_string(),
        ok,
        zone_needed: None,
        reload: false,
        from_create: false,
        from_account: false,
        name: None,
        account: "dev".to_string(),
    }
}

pub(super) fn a_stopped_app() -> App {
    let mut app = app_with_two();
    app.entries[0].status = TunnelStatus::Stopped;
    app
}

#[test]
fn a_second_start_on_a_pending_row_is_refused() {
    let mut app = a_stopped_app();
    assert!(app.handle_key(key(KeyCode::Char('s'))).is_some());
    for k in ['s', 'S', 'R', 'A', 'd'] {
        assert_eq!(app.handle_key(key(KeyCode::Char(k))), None, "{k}");
        assert_eq!(
            app.status.as_deref(),
            Some("db: start already in progress"),
            "{k}"
        );
    }
    assert_eq!(app.input_mode, InputMode::Normal);
}

#[test]
fn a_round_begun_before_an_op_finished_is_not_applied() {
    let mut app = a_stopped_app();
    let mut timers = Timers::due();
    let begun_before = timers.entries.begin();
    // What `OpDone` does before it applies the result
    timers.entries.invalidate();
    timers.entries.force();
    let stale = vec![TunnelEntry::new(
        access("db", 15432),
        TunnelStatus::Running,
        TunnelKind::Managed,
    )];
    apply_polled(
        &mut app,
        &mut timers,
        Msg::Entries("dev".to_string(), begun_before, stale, HashSet::new()),
    );
    assert_eq!(app.entries.len(), 2, "the stale round must not replace");
    assert_eq!(app.entries[0].status, TunnelStatus::Stopped);
    assert!(timers.entries.due(Duration::from_secs(5)));
}

#[test]
fn pending_clears_on_the_first_round_after_the_op() {
    let mut app = a_stopped_app();
    app.handle_key(key(KeyCode::Char('s')));
    let fresh = |status| {
        vec![TunnelEntry::new(
            access("db", 15432),
            status,
            TunnelKind::Managed,
        )]
    };
    // A round that lands while the op still runs keeps the row pending
    app.replace_entries(fresh(TunnelStatus::Stopped), HashSet::new());
    assert!(app.entries[0].pending.is_some());
    app.apply(OpResult {
        message: "db running".to_string(),
        ok: true,
        zone_needed: None,
        reload: true,
        from_create: false,
        from_account: false,
        name: Some("db".to_string()),
        account: "dev".to_string(),
    });
    assert!(app.entries[0].pending.is_some(), "not until a round lands");
    app.replace_entries(fresh(TunnelStatus::Running), HashSet::new());
    assert!(app.entries[0].pending.is_none());
    assert!(!app.entries[0].pending_settle);
}

pub(super) fn submitted_access_draft() -> App {
    let mut app = app_with_two();
    app.instances = vec![InstanceChoice {
        name: "bastion".to_string(),
        zone: "europe-west1-b".to_string(),
        hidden: false,
        iap: false,
    }];
    keys(&mut app, "a1cache\n\n\n5432\n\n");
    assert_eq!(app.input_mode, InputMode::Normal);
    app
}

#[test]
fn a_create_that_failed_brings_the_draft_back() {
    let mut app = submitted_access_draft();
    app.apply(failed("instance not found"));

    assert_eq!(app.input_mode, InputMode::AddLocalPort);
    assert_eq!(app.draft.name, "cache");
    assert_eq!(app.draft.instance, "bastion");
    assert_eq!(app.draft.remote_port, 5432);
    assert_eq!(app.draft.local_port, 15870);
    assert_eq!(app.input, "15870");
    assert_eq!(app.draft_error.as_deref(), Some("instance not found"));
}

#[test]
fn another_ops_failure_does_not_reopen_the_creates_draft() {
    let mut app = submitted_access_draft();
    app.apply(unrelated(false, "no such job"));
    assert_eq!(app.input_mode, InputMode::Normal);
    assert!(app.draft_error.is_none());
    app.apply(failed("instance not found"));
    assert_eq!(
        app.input_mode,
        InputMode::AddLocalPort,
        "the draft was lost"
    );
    assert_eq!(app.draft_error.as_deref(), Some("instance not found"));
}

#[test]
fn another_ops_success_does_not_swallow_the_creates_draft() {
    let mut app = submitted_access_draft();
    app.apply(unrelated(true, "db stopped"));
    app.apply(failed("instance not found"));
    assert_eq!(
        app.input_mode,
        InputMode::AddLocalPort,
        "the draft was lost"
    );
    assert_eq!(app.draft.name, "cache");
}

#[test]
fn a_failed_create_does_not_overwrite_a_second_add_in_progress() {
    let mut app = submitted_access_draft();
    keys(&mut app, "a1half");
    app.apply(failed("instance not found"));
    assert_eq!(app.input_mode, InputMode::AddName);
    assert_eq!(app.input, "half");
    assert!(app.draft_error.is_none());
    assert_eq!(app.status.as_deref(), Some("instance not found"));
}

#[test]
fn resubmitting_a_name_the_failed_create_already_saved_is_refused_in_the_dialog() {
    let mut app = submitted_access_draft();
    app.apply(OpResult {
        reload: true,
        ..failed("could not install the job")
    });
    assert!(app.force_refresh, "the saved record must be reloaded");
    // the reload brings in the record the failed create had saved
    let mut saved = app.entries[0].clone();
    saved.tunnel.name = "cache".to_string();
    app.entries.push(saved);
    let op = keys(&mut app, "\n");
    assert_eq!(op, None, "the clash went to the daemon");
    assert_eq!(app.input_mode, InputMode::AddLocalPort);
    let error = app.draft_error.clone().expect("a refusal");
    assert!(error.contains("already used"), "{error}");
}

#[test]
fn publishing_a_url_without_a_relay_says_to_run_relay_up() {
    let mut app = app_with_two();
    app.has_relay = false;
    assert_eq!(keys(&mut app, "a2"), None);
    assert_eq!(app.input_mode, InputMode::Normal);
    let status = app.status.clone().expect("a status message");
    assert!(status.contains("relay up"), "{status}");
}

#[test]
fn delete_asks_first_and_n_cancels() {
    let mut app = app_with_two();
    assert_eq!(keys(&mut app, "d"), None);
    assert_eq!(app.input_mode, InputMode::Confirm);
    assert_eq!(keys(&mut app, "n"), None);
    assert_eq!(app.input_mode, InputMode::Normal);

    assert_eq!(keys(&mut app, "d"), None);
    assert_eq!(keys(&mut app, "y"), Some(Op::Delete("db".to_string())));
}

// What the create op sends to `add`: a jump tunnel names the host as its
// target and the instance as the way to it, a plain one names the instance
#[test]
fn a_draft_with_a_host_is_created_through_its_instance() {
    let mut draft = NewTunnel {
        instance: "bastion".to_string(),
        remote_port: 443,
        ..Default::default()
    };
    assert_eq!(
        ops::add_arguments(&draft),
        ("bastion:443".to_string(), None)
    );
    draft.host = "10.0.0.10".to_string();
    assert_eq!(
        ops::add_arguments(&draft),
        ("10.0.0.10:443".to_string(), Some("bastion".to_string()))
    );
}

// Two accounts on the machine and a `db` already on the other one, so a
// move from `dev` has somewhere to go and something to collide with
pub(super) fn with_a_second_account() -> App {
    let mut app = app_with_two();
    app.accounts = vec!["dev".to_string(), "prod".to_string()];
    app
}

// The name is unique per account, so the clash is knowable before the
// dialog closes; letting it reach `rename` makes it a failure afterwards
#[test]
fn renaming_from_the_tui_refuses_a_taken_name_in_the_dialog() {
    let mut app = with_a_second_account();
    keys(&mut app, "e2");
    for _ in 0.."db".len() {
        app.handle_key(key(KeyCode::Backspace));
    }
    assert_eq!(keys(&mut app, "api\n"), None, "api is taken");
    assert_eq!(app.input_mode, InputMode::RenameTo, "the dialog stays");
    assert_eq!(app.input, "api", "the typed text was discarded");
    let said = app.draft_error.clone().expect("a reason beside the field");
    assert!(said.contains("'api'"), "{said}");

    for _ in 0.."api".len() {
        app.handle_key(key(KeyCode::Backspace));
    }
    assert_eq!(
        keys(&mut app, "postgres\n"),
        Some(Op::Rename(RenameTunnel {
            account: "dev".to_string(),
            name: "db".to_string(),
            new_name: "postgres".to_string(),
        }))
    );
    assert_eq!(app.input_mode, InputMode::Normal);
}

// A rename rewrites a record in `tunnels.toml` and a move hands one to
// another account. A stranger's process has no record, and a run's lives
// elsewhere until `m` imports it, so neither has anything to rewrite.
#[test]
fn moving_an_unmanaged_or_ephemeral_row_is_refused() {
    let mut app = with_a_second_account();
    app.entries.push(TunnelEntry::new(
        access("cache:6379", 16379),
        TunnelStatus::Running,
        TunnelKind::External,
    ));
    app.selected = app.entries.len() - 1;
    assert_eq!(keys(&mut app, "e"), None);
    assert_eq!(app.input_mode, InputMode::Normal, "no dialog opened");
    let status = app.status.clone().expect("a refusal is said out loud");
    assert!(status.contains("not managed by gtunnel"), "{status}");
    assert!(app.status_error);

    let mut app = with_a_second_account();
    app.entries.push(TunnelEntry::new(
        access("run", 16380),
        TunnelStatus::Running,
        TunnelKind::Ephemeral,
    ));
    app.selected = app.entries.len() - 1;
    assert_eq!(keys(&mut app, "e3"), None);
    assert_eq!(app.input_mode, InputMode::Normal, "the dialog is gone");
    let status = app.status.clone().expect("a refusal is said out loud");
    assert!(status.contains("run"), "{status}");
    assert!(
        status.contains('m'),
        "it says what makes it movable: {status}"
    );
    assert!(app.status_error);
}

#[test]
fn the_demo_peak_reads_in_the_same_unit_as_its_latency() {
    let app = App::new_demo();
    for entry in &app.entries {
        let Some(latency) = entry.metrics.as_ref().and_then(|m| m.latency) else {
            continue;
        };
        let peak = Duration::from_micros(entry.history.peak());
        assert!(
            peak >= latency / 2 && peak <= latency * 4,
            "{}: peak {peak:?} is not the same unit as latency {latency:?}",
            entry.name()
        );
    }
}

#[test]
fn the_demo_needs_no_config_and_shows_every_kind_of_tunnel() {
    let app = App::new_demo();
    assert_eq!(app.entries.len(), 7);
    assert_eq!(
        app.entries
            .iter()
            .filter(|e| e.kind == TunnelKind::External)
            .count(),
        1
    );
    assert_eq!(
        app.entries.iter().filter(|e| e.tunnel.is_expose()).count(),
        2
    );
    assert!(!app.logs.is_empty());
    assert!(app.entries.iter().any(|e| e.metrics.is_some()));
}

#[test]
fn the_demo_shows_a_jump_a_dest_group_and_a_run_with_a_stop_time() {
    use crate::state::AccessTarget;
    let app = App::new_demo();
    let target = |name: &str| {
        let e = app.entries.iter().find(|e| e.name() == name).unwrap();
        match &e.tunnel.spec {
            TunnelSpec::Access { target, .. } => target.clone(),
            other => panic!("{name} is not an Access tunnel: {other:?}"),
        }
    };
    assert!(matches!(target("redis"), AccessTarget::Jump { .. }));
    assert!(matches!(target("pg-hosts"), AccessTarget::DestGroup { .. }));
    let run = app
        .entries
        .iter()
        .find(|e| e.name() == "gt-3b2c10")
        .unwrap();
    assert_eq!(run.kind, TunnelKind::Ephemeral);
    assert!(run.tag().unwrap().starts_with("[run, stops at "));
    let ports: Vec<u16> = app
        .used_ports
        .iter()
        .copied()
        .filter(|p| (15000..16000).contains(p))
        .collect();
    assert_eq!(
        ports.len(),
        app.used_ports.len(),
        "a port outside 15000-15999"
    );
    assert!(app.update.is_some(), "the header shows no update");
}

#[test]
fn the_demo_log_is_in_the_normalised_connection_format() {
    let app = App::new_demo();
    let conn: Vec<&String> = app
        .logs
        .iter()
        .filter(|l| l.contains("gtunnel: conn"))
        .collect();
    assert!(!conn.is_empty());
    for line in &app.logs {
        // RFC 3339 stamp to the second, as format_line writes it
        assert_eq!(line.as_bytes()[4], b'-', "{line}");
        assert_eq!(&line[19..21], "Z ", "{line}");
    }
    for line in conn {
        assert!(line.contains(" from 127.0.0.1:"), "{line}");
    }
    assert!(app.logs.iter().any(|l| l.contains(" closed after ")));
}

#[test]
fn cycling_accounts_in_the_demo_keeps_showing_tunnels() {
    let mut app = App::new_demo();
    let demo_entries = app.entries.len();

    assert_eq!(keys(&mut app, ";"), None);
    assert_eq!(app.account, "staging");
    assert!(!app.entries.is_empty(), "staging shows no tunnels");
    assert!(!app.logs.is_empty(), "staging shows no log");
    assert!(
        !app.force_refresh,
        "the demo has no state to refresh from, so the request would clear the screen"
    );

    assert_eq!(keys(&mut app, ";"), None);
    assert_eq!(app.account, "demo");
    assert_eq!(app.entries.len(), demo_entries);
}

/// The doc cites code. A citation that no longer resolves is worse than no
/// citation: it sends the next reader to a file that does not exist and
/// quietly teaches them the rule is stale too.
#[test]
fn the_design_doc_cites_only_files_that_exist() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let doc = std::fs::read_to_string(root.join("docs/design.md")).unwrap();
    let mut checked = 0;
    for token in doc.split(|c: char| !(c.is_alphanumeric() || "/._-".contains(c))) {
        if token.starts_with("src/") && token.ends_with(".rs") {
            assert!(
                root.join(token).exists(),
                "docs/design.md cites {token}, which does not exist"
            );
            checked += 1;
        }
    }
    assert!(
        checked >= 6,
        "the doctrine should cite the code it describes, found {checked}"
    );
}

#[test]
fn a_crash_loop_is_named_even_when_the_probe_just_passed() {
    let mut app = app_with_two();
    let mut timers = Timers::due();
    let metrics = |restarts| {
        vec![(
            "db".to_string(),
            crate::probe::TunnelMetrics {
                restarts,
                ..Default::default()
            },
        )]
    };
    for restarts in [0, 1, 3] {
        let generation = timers.metrics.begin();
        apply_polled(
            &mut app,
            &mut timers,
            Msg::Metrics("dev".to_string(), generation, metrics(restarts)),
        );
    }
    let generation = timers.health.begin();
    let results = vec![("db".to_string(), HealthStatus::Healthy)];
    apply_polled(
        &mut app,
        &mut timers,
        Msg::Health("dev".to_string(), generation, results.into()),
    );
    assert_eq!(app.entries[0].health, HealthStatus::CrashLooping);
    assert_eq!(app.entries[1].health, HealthStatus::Unknown);
}

#[test]
fn a_tunnel_that_stopped_for_expired_credentials_keeps_saying_so_across_a_reload() {
    let mut app = app_with_two();
    let mut stopped = app.entries.clone();
    for e in &mut stopped {
        e.status = TunnelStatus::Stopped;
    }
    stopped[0].health = HealthStatus::AuthExpired;
    app.replace_entries(stopped, HashSet::new());
    assert_eq!(app.entries[0].health, HealthStatus::AuthExpired);
    assert_eq!(app.entries[1].health, HealthStatus::Unknown);
}

#[test]
fn expired_credentials_outrank_a_crash_loop_and_both_count_as_failing() {
    let mut app = app_with_two();
    let mut timers = Timers::due();
    app.entries[0].crash_looping = true;
    let generation = timers.health.begin();
    let results = vec![("db".to_string(), HealthStatus::AuthExpired)];
    apply_polled(
        &mut app,
        &mut timers,
        Msg::Health("dev".to_string(), generation, results.into()),
    );
    assert_eq!(app.entries[0].health, HealthStatus::AuthExpired);
    assert!(HealthStatus::AuthExpired.is_failing());
    assert!(HealthStatus::CrashLooping.is_failing());
    assert!(!HealthStatus::Checking.is_failing());
}

// The accounts page's edit dialog, at its first step with the cursor on dev
pub(super) fn at_the_project_step() -> App {
    let mut app = app_with_two();
    app.accounts = vec!["dev".to_string(), "prod".to_string()];
    app.projects = [
        ("dev".to_string(), "example-dev-1a2b".to_string()),
        ("prod".to_string(), "example-prod-3c4d".to_string()),
    ]
    .into();
    app.zones = [("dev".to_string(), "europe-west1-b".to_string())].into();
    keys(&mut app, ":e");
    assert_eq!(app.input_mode, InputMode::AccountProject);
    app
}

pub(super) fn listed_projects(ids: &[&str]) -> Vec<ProjectChoice> {
    ids.iter()
        .map(|id| ProjectChoice {
            project_id: (*id).to_string(),
            name: String::new(),
        })
        .collect()
}

#[test]
fn the_project_step_opens_a_picker_once_the_list_arrives() {
    let mut app = at_the_project_step();
    assert!(app.want_projects, "the loop was never asked for the list");
    app.projects_arrived(
        "dev",
        listed_projects(&["example-dev-1a2b", "example-prod-3c4d"]),
    );
    assert_eq!(app.input_mode, InputMode::AccountProjectPick);
    assert_eq!(app.filtered_projects().len(), 2);
}

#[test]
fn enter_keeps_the_current_project() {
    let mut app = at_the_project_step();
    app.projects_arrived(
        "dev",
        listed_projects(&["example-a-0000", "example-dev-1a2b", "example-prod-3c4d"]),
    );
    assert_eq!(app.project_selected, 1, "the current row is not selected");
    keys(&mut app, "\n");
    assert_eq!(app.account_draft.project, "example-dev-1a2b");
    assert_eq!(app.input_mode, InputMode::AccountZone);
    assert_eq!(app.input, "europe-west1-b");
}

#[test]
fn the_project_picker_takes_the_arrowed_row_or_the_typed_filter_or_keeps_the_current_one() {
    let rows: [(&[&str], &str, &str); 3] = [
        // The current project is not in the list: Enter still keeps it.
        (&["example-prod-3c4d"], "\n", "example-dev-1a2b"),
        // An arrowed row replaces the current project.
        (
            &["example-dev-1a2b", "example-prod-3c4d"],
            "\u{2193}\n",
            "example-prod-3c4d",
        ),
        // A filter that matches nothing is taken as the project.
        (
            &["example-dev-1a2b"],
            "example-prod-3c4d\n",
            "example-prod-3c4d",
        ),
    ];
    for (listed, typed, project) in rows {
        let mut app = at_the_project_step();
        app.projects_arrived("dev", listed_projects(listed));
        keys(&mut app, typed);
        assert_eq!(app.account_draft.project, project, "{typed:?}");
        assert_eq!(app.input_mode, InputMode::AccountZone, "{typed:?}");
    }
}

#[test]
fn a_failed_list_falls_back_to_the_text_field_prefilled_with_the_current_project() {
    let mut app = at_the_project_step();
    app.projects_failed("dev", "GCP API error 403: denied");
    assert_eq!(app.input_mode, InputMode::AccountProject);
    assert_eq!(app.input, "example-dev-1a2b");
    assert!(app.status_error);
    let status = app.status.as_deref().expect("no status");
    assert!(status.starts_with("Could not list projects: "), "{status}");
    assert!(status.contains("403"), "{status}");
    keys(&mut app, "\n");
    assert_eq!(app.input_mode, InputMode::AccountZone);
    assert!(!app.status_error, "the list's error outlived the field");
}

#[test]
fn an_empty_list_falls_back_to_the_text_field() {
    let mut app = at_the_project_step();
    app.projects_arrived("dev", Vec::new());
    assert_eq!(app.input_mode, InputMode::AccountProject);
    assert_eq!(app.input, "example-dev-1a2b");
    let status = app.status.as_deref().expect("no status");
    assert!(status.starts_with("Could not list projects: "), "{status}");
}

#[test]
fn a_list_for_another_account_or_a_closed_dialog_is_ignored() {
    let mut app = at_the_project_step();
    app.projects_arrived("prod", listed_projects(&["example-prod-3c4d"]));
    assert_eq!(app.input_mode, InputMode::AccountProject);
    app.handle_key(key(KeyCode::Esc));
    app.projects_arrived("dev", listed_projects(&["example-dev-1a2b"]));
    assert_eq!(app.input_mode, InputMode::Accounts);
    app.projects_failed("dev", "late");
    assert!(app.status.is_none(), "a stale error reached the line");
}

#[test]
fn a_list_does_not_replace_a_project_the_person_is_already_typing() {
    let mut app = at_the_project_step();
    keys(&mut app, "x");
    app.projects_arrived("dev", listed_projects(&["example-dev-1a2b"]));
    assert_eq!(app.input_mode, InputMode::AccountProject);
    assert_eq!(app.input, "example-dev-1a2bx");
}

#[test]
fn escape_in_the_project_picker_returns_to_the_accounts_page() {
    let mut app = at_the_project_step();
    app.projects_arrived("dev", listed_projects(&["example-dev-1a2b"]));
    app.handle_key(key(KeyCode::Esc));
    assert_eq!(app.input_mode, InputMode::Accounts);
}

#[test]
fn a_failed_project_list_becomes_a_message_carrying_the_reason() {
    match projects_msg("dev", Err(anyhow::anyhow!("denied"))) {
        Msg::ProjectsFailed(account, reason) => {
            assert_eq!(account, "dev");
            assert_eq!(reason, "denied");
        }
        _ => panic!("the error was dropped"),
    }
    assert!(matches!(
        projects_msg("dev", Ok(Vec::new())),
        Msg::Projects(..)
    ));
}

#[test]
fn a_steady_round_trip_does_not_fill_the_chart() {
    let samples: Vec<u64> = (0..60).map(|i| 120_000 + (i % 5) * 1_000).collect();
    let (drawn, top) = ui::chart_scale(&samples);
    assert!(drawn.iter().all(|d| *d < top / 2), "{drawn:?} of {top}");
    assert!(drawn.iter().all(|d| *d > 0));
}

#[test]
fn one_spike_reaches_the_top_and_leaves_the_rest_above_the_floor() {
    let mut samples = vec![120_000u64; 59];
    samples.push(400_000);
    let (drawn, top) = ui::chart_scale(&samples);
    assert_eq!(drawn[59], top);
    assert!(drawn[..59].iter().all(|d| *d > 0 && *d < top));
}

#[test]
fn identical_samples_draw_no_full_height_column() {
    let (drawn, top) = ui::chart_scale(&[40_000; 30]);
    assert!(drawn.iter().all(|d| *d < top));
}

// A SOCKS tunnel's steady 0.3 ms drew nothing: the 10 ms floor of the span
// left every bar at 1.5% of the height (#480)
#[test]
fn a_steady_sub_millisecond_round_trip_still_draws_a_line() {
    let (drawn, top) = ui::chart_scale(&[300; 30]);
    assert!(drawn.iter().all(|d| d * 16 >= top), "{drawn:?} of {top}");
    assert!(drawn.iter().all(|d| *d < top));
}

#[test]
fn a_two_millisecond_tunnel_still_draws_a_chart() {
    let samples = [1_500u64, 2_000, 2_500, 9_000, 2_000];
    let (drawn, top) = ui::chart_scale(&samples);
    assert_eq!(top, 10_000);
    assert!(drawn.iter().max() > drawn.iter().min());
}

#[test]
fn every_form_field_has_a_description() {
    for mode in [
        InputMode::AccountConfiguration,
        InputMode::AccountConfigurationPick,
        InputMode::AccountName,
        InputMode::AccountProject,
        InputMode::AccountProjectPick,
        InputMode::AccountZone,
        InputMode::AccountZonePick,
        InputMode::AddName,
        InputMode::AddInstance,
        InputMode::AddJumpHost,
        InputMode::AddRemotePort,
        InputMode::AddLocalPort,
        InputMode::AddLocalTarget,
        InputMode::AddDomain,
        InputMode::EditTarget,
    ] {
        assert!(!mode.describe().is_empty(), "{mode:?} has no description");
    }
}

#[test]
fn the_add_form_counts_its_steps_per_mode() {
    assert_eq!(InputMode::AddName.step(TunnelMode::Access), Some((1, 5)));
    assert_eq!(
        InputMode::AddLocalPort.step(TunnelMode::Access),
        Some((5, 5))
    );
    assert_eq!(InputMode::AddName.step(TunnelMode::Public), Some((1, 3)));
    assert_eq!(InputMode::AddDomain.step(TunnelMode::Public), Some((3, 3)));
    assert_eq!(InputMode::RenameTo.step(TunnelMode::Access), None);
}

#[test]
fn the_name_prompt_shows_its_step_and_what_a_name_is() {
    let app = at_the_name_prompt();
    let text = screen_rows(&app, 100, 30).join("\n");
    assert!(text.contains("New access tunnel 1/5"), "{text}");
    assert!(text.contains("never the account"), "{text}");
}

#[test]
fn a_short_terminal_sheds_the_description_before_the_field() {
    let mut app = at_the_name_prompt();
    keys(&mut app, "zz");
    let text = screen_rows(&app, 80, 7).join("\n");
    assert!(text.contains("zz"), "the field is gone:\n{text}");
    assert!(!text.contains("never the account"), "{text}");
}

#[test]
fn the_edit_dialog_names_the_value_it_edits() {
    let mut app = app_with_two();
    keys(&mut app, "e1");
    let text = screen_rows(&app, 100, 30).join("\n");
    assert!(text.contains("Ports (remote:local):"), "{text}");

    let mut app = app_with_two();
    keys(&mut app, "\u{2193}e1");
    let text = screen_rows(&app, 100, 30).join("\n");
    assert!(text.contains("Local target:"), "{text}");
    assert!(!text.contains("Ports (remote:local)"), "{text}");
}

// An empty list, whether still loading after `;` or loaded and empty, has no
// row for `m import` to act on, so the footer never offers it there: it was a
// dead key in an empty account and flashed on every account switch
#[test]
fn an_empty_list_never_offers_import_loading_or_loaded() {
    let mut app = App::new("dev");
    assert!(!app.loaded);
    let waiting = screen_rows(&app, 120, 30).join("\n");
    assert!(waiting.contains("loading"), "{waiting}");
    assert!(!waiting.contains("m import"), "{waiting}");

    app.loaded = true;
    let empty = screen_rows(&app, 120, 30).join("\n");
    assert!(empty.contains("no tunnels in this account"), "{empty}");
    assert!(!empty.contains("m import"), "{empty}");
    assert!(empty.contains("a add"), "{empty}");
}

// Before the instances arrive the picker is waiting, not empty: `nothing
// matches` read as a project with no instances
#[test]
fn the_instance_picker_says_loading_before_the_list_and_nothing_matches_after() {
    let mut app = App::new("dev");
    app.handle_key(key(KeyCode::Char('a')));
    app.handle_key(key(KeyCode::Char('1')));
    for c in "postgres".chars() {
        app.handle_key(key(KeyCode::Char(c)));
    }
    app.handle_key(key(KeyCode::Enter));
    assert_eq!(app.input_mode, InputMode::AddInstance);
    let waiting = screen_rows(&app, 120, 30).join("\n");
    assert!(waiting.contains("loading instances"), "{waiting}");
    assert!(!waiting.contains("nothing matches"), "{waiting}");
    app.instances_arrived(Vec::new());
    let answered = screen_rows(&app, 120, 30).join("\n");
    assert!(answered.contains("nothing matches"), "{answered}");
    assert!(!answered.contains("loading instances"), "{answered}");
}

// A run is in the ephemeral list and not in `tunnels.toml`, so the op that
// stops a managed tunnel would look it up and fail with not found
#[test]
fn stopping_a_run_sends_the_op_that_ends_a_run() {
    let mut app = app_with_two();
    app.entries[0].kind = TunnelKind::Ephemeral;
    assert_eq!(
        app.handle_key(key(KeyCode::Char('S'))),
        Some(Op::StopRun("db".to_string()))
    );
}

// A run has no service to reinstall, so there is nothing to restart
#[test]
fn restarting_a_run_is_refused_and_says_to_import_it() {
    let mut app = app_with_two();
    app.entries[0].kind = TunnelKind::Ephemeral;
    assert_eq!(app.handle_key(key(KeyCode::Char('R'))), None);
    assert_eq!(
        app.status.as_deref(),
        Some("db is a run: import it with m before restarting it")
    );
    assert!(app.status_error);
    assert!(app.entries[0].pending.is_none());
}

// A run and a saved tunnel can share a name, and `Op::Delete` carries only the
// name, so on a run's row `d` would delete the saved twin: nothing is asked
// and nothing is sent
#[test]
fn deleting_a_run_is_refused_without_a_prompt_or_an_op() {
    let mut app = app_with_two();
    app.entries[0].kind = TunnelKind::Ephemeral;
    assert_eq!(app.handle_key(key(KeyCode::Char('d'))), None);
    assert_eq!(app.input_mode, InputMode::Normal);
    assert_eq!(
        app.status.as_deref(),
        Some("db is a run: import it with m before deleting it")
    );
    assert!(app.status_error);
    assert!(app.confirm_message.is_none());
}

// `A` and `s` build their op from the name alone too, so each would act on a
// saved twin; `S` is not here because a run has its own stop
#[test]
fn auto_start_and_start_on_a_run_are_refused_and_send_no_op() {
    let mut app = app_with_two();
    app.entries[0].kind = TunnelKind::Ephemeral;
    assert_eq!(app.handle_key(key(KeyCode::Char('A'))), None);
    assert_eq!(
        app.status.as_deref(),
        Some("db is a run: import it with m before setting auto-start on it")
    );
    app.status = None;
    assert_eq!(app.handle_key(key(KeyCode::Char('s'))), None);
    assert_eq!(
        app.status.as_deref(),
        Some("db is a run: import it with m before starting it")
    );
    assert!(app.status_error);
    assert!(app.entries[0].pending.is_none());
}

// A run and its saved twin share a name; the reload matched by name alone, so
// the selection landed on whichever came first and the twin took the run's
// carried history
#[test]
fn a_reload_keeps_the_selection_on_the_row_of_its_kind_when_two_share_a_name() {
    let rows = |status| {
        vec![
            TunnelEntry::new(access("db", 15432), status, TunnelKind::Managed),
            TunnelEntry::new(access("db", 15433), status, TunnelKind::Ephemeral),
        ]
    };
    let mut app = App::new("dev");
    app.entries = rows(TunnelStatus::Running);
    app.selected = 1;
    app.entries[1].crash_looping = true;
    app.replace_entries(rows(TunnelStatus::Running), HashSet::new());
    assert_eq!(app.selected, 1);
    assert_eq!(app.entries[1].kind, TunnelKind::Ephemeral);
    assert!(app.entries[1].crash_looping);
    assert!(
        !app.entries[0].crash_looping,
        "the twin carries nothing of the run"
    );
}

#[tokio::test]
async fn a_stalled_tunnel_does_not_hold_back_the_metrics_of_the_others() {
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::Notify;

    // The first target cannot answer until the second one has started, so the
    // round can only finish if both are in flight together. No clock decides
    // the outcome; the timeout only turns a serial round into a failure
    // instead of a hang.
    let signal = Arc::new(Notify::new());
    let targets = vec![
        ("waits".to_string(), 0u8),
        ("signals".to_string(), 1),
        ("gone".to_string(), 2),
        ("also".to_string(), 3),
    ];
    let round = collect_round(targets, move |which| {
        let signal = signal.clone();
        async move {
            match which {
                0 => {
                    signal.notified().await;
                    Some(which)
                }
                1 => {
                    signal.notify_one();
                    Some(which)
                }
                2 => None,
                _ => Some(which),
            }
        }
    });
    let out = tokio::time::timeout(Duration::from_secs(5), round)
        .await
        .expect("the round never finished: the targets ran one after another");
    let names: Vec<_> = out.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        ["waits", "signals", "also"],
        "target order, with the empty one dropped"
    );
}

#[tokio::test]
async fn a_hung_target_is_dropped_at_the_bound_and_the_round_still_lands() {
    use std::time::{Duration, Instant};

    let bound = Duration::from_millis(100);
    let targets = vec![
        ("fast".to_string(), 0u8),
        ("hung".to_string(), 1),
        ("also".to_string(), 2),
    ];
    let started = Instant::now();
    let out = collect_round_within(
        targets,
        |which| async move {
            if which == 1 {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            Some(which)
        },
        bound,
    )
    .await;
    let elapsed = started.elapsed();
    let names: Vec<_> = out.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["fast", "also"], "the hung target is left out");
    assert!(
        elapsed >= bound,
        "the round waited for the bound: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "the round was held by the hung target: {elapsed:?}"
    );
}

// The probe is what costs: one IAP websocket to the instance. The metrics probe
// already carries the verdict, so a tunnel it covers is not asked again.
#[test]
fn one_tick_over_a_covered_tunnel_probes_it_once() {
    let mut app = app_with_two();
    let mut timers = Timers::due();
    let polls = plan_probes(&mut app, &mut timers);
    let metrics: Vec<_> = polls
        .metrics
        .iter()
        .flat_map(|r| r.targets.iter().map(|t| t.tunnel.name.clone()))
        .collect();
    let health: Vec<_> = polls.health.iter().map(|(n, _)| n.clone()).collect();
    for name in ["db", "api"] {
        let probes = metrics.iter().filter(|n| *n == name).count()
            + health.iter().filter(|n| *n == name).count();
        assert_eq!(probes, 1, "{name}: metrics {metrics:?}, health {health:?}");
    }
}

#[test]
fn a_tunnel_the_metrics_round_does_not_cover_keeps_its_health_probe() {
    let mut app = app_with_two();
    // Started with --listen-on-stdin: no port to measure, so no metrics probe
    app.entries.push(TunnelEntry::new(
        access("pid-1", 0),
        TunnelStatus::Running,
        TunnelKind::External,
    ));
    let mut timers = Timers::due();
    let polls = plan_probes(&mut app, &mut timers);
    let health: Vec<_> = polls.health.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(health, ["pid-1"]);
}

#[test]
fn health_still_comes_on_its_own_clock_while_no_metrics_round_runs() {
    let mut app = app_with_two();
    let mut timers = Timers::due();
    let _ = plan_probes(&mut app, &mut timers);
    // The metrics round is still out when the health clock comes round
    timers.metrics.last = Instant::now() - app::METRICS_EVERY;
    timers.health.last = Instant::now() - app::HEALTH_EVERY;
    let polls = plan_probes(&mut app, &mut timers);
    assert!(polls.metrics.is_none());
    let health: Vec<_> = polls.health.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        health,
        ["db", "api"],
        "a slow round left the rows unchecked"
    );
}

#[test]
fn a_verdict_in_a_metrics_result_lands_on_the_row() {
    let mut app = app_with_two();
    let mut timers = Timers::due();
    let generation = timers.metrics.begin();
    let measured = crate::probe::TunnelMetrics {
        health: Some(HealthStatus::Unhealthy),
        ..Default::default()
    };
    apply_polled(
        &mut app,
        &mut timers,
        Msg::Metrics(
            "dev".to_string(),
            generation,
            vec![("db".to_string(), measured)],
        ),
    );
    assert_eq!(app.entries[0].health, HealthStatus::Unhealthy);
    assert_eq!(app.entries[1].health, HealthStatus::Unknown);
}

#[test]
fn a_crash_loop_is_named_over_a_passing_metrics_probe_too() {
    let mut app = app_with_two();
    let mut timers = Timers::due();
    for restarts in [0, 1, 3] {
        let generation = timers.metrics.begin();
        let measured = crate::probe::TunnelMetrics {
            restarts,
            health: Some(HealthStatus::Healthy),
            ..Default::default()
        };
        apply_polled(
            &mut app,
            &mut timers,
            Msg::Metrics(
                "dev".to_string(),
                generation,
                vec![("db".to_string(), measured)],
            ),
        );
    }
    assert_eq!(app.entries[0].health, HealthStatus::CrashLooping);
}

// A metrics round that measured nothing for a tunnel left the health round
// with nothing to take the verdict from, and skipping it again every tick
// would leave the row unchecked for good.
#[test]
fn a_tunnel_the_metrics_round_brought_no_verdict_for_is_health_probed_next() {
    let mut app = app_with_two();
    let mut timers = Timers::due();
    let first = plan_probes(&mut app, &mut timers);
    let generation = first.metrics.expect("every timer starts due").generation;
    // The round covered db and api, and only api came back with a verdict
    let measured = crate::probe::TunnelMetrics {
        health: Some(HealthStatus::Healthy),
        ..Default::default()
    };
    apply_polled(
        &mut app,
        &mut timers,
        Msg::Metrics(
            "dev".to_string(),
            generation,
            vec![("api".to_string(), measured)],
        ),
    );
    timers.metrics.last = Instant::now() - app::METRICS_EVERY;
    timers.health.last = Instant::now() - app::HEALTH_EVERY;
    let next = plan_probes(&mut app, &mut timers);
    let health: Vec<_> = next.health.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(health, ["db"], "db was left unchecked, api probed twice?");
}

#[test]
fn a_tunnel_with_a_verdict_from_metrics_stays_one_probe_per_tick() {
    let mut app = app_with_two();
    let mut timers = Timers::due();
    let first = plan_probes(&mut app, &mut timers);
    let generation = first.metrics.expect("due").generation;
    let results = ["db", "api"]
        .map(|n| {
            let m = crate::probe::TunnelMetrics {
                health: Some(HealthStatus::Healthy),
                ..Default::default()
            };
            (n.to_string(), m)
        })
        .to_vec();
    apply_polled(
        &mut app,
        &mut timers,
        Msg::Metrics("dev".to_string(), generation, results),
    );
    timers.metrics.last = Instant::now() - app::METRICS_EVERY;
    timers.health.last = Instant::now() - app::HEALTH_EVERY;
    let next = plan_probes(&mut app, &mut timers);
    assert!(next.metrics.is_some());
    assert!(next.health.is_empty(), "{:?}", next.health);
}

fn verdict(health: HealthStatus) -> crate::probe::TunnelMetrics {
    crate::probe::TunnelMetrics {
        health: Some(health),
        ..Default::default()
    }
}

// Starting from an empty list, as every real run does, and letting the list
// land a tick after the first one: the two clocks must still come round
// together, or each tunnel is probed twice per period for as long as the TUI
// stays open. Time is simulated by moving every clock back one second a tick.
#[test]
fn a_list_that_lands_after_the_first_tick_still_gets_one_probe_per_period() {
    let mut app = App::new("dev");
    let mut timers = Timers::due();
    let first = plan_probes(&mut app, &mut timers);
    if let Some(round) = first.metrics {
        apply_polled(
            &mut app,
            &mut timers,
            Msg::Metrics("dev".to_string(), round.generation, Vec::new()),
        );
    }

    // The list lands two ticks after the first one
    let tick = Duration::from_millis(250);
    timers.metrics.last -= tick * 2;
    timers.health.last -= tick * 2;
    let mut entries = app_with_two().entries;
    entries.truncate(1);
    app.replace_entries(entries, HashSet::new());
    let seconds = 30;
    let mut probes = 0;
    for _ in 0..seconds * 4 {
        let polls = plan_probes(&mut app, &mut timers);
        probes += polls.health.len();
        if let Some(round) = polls.metrics {
            probes += round.targets.len();
            let results = vec![("db".to_string(), verdict(HealthStatus::Healthy))];
            apply_polled(
                &mut app,
                &mut timers,
                Msg::Metrics("dev".to_string(), round.generation, results),
            );
        }
        timers.metrics.last -= tick;
        timers.health.last -= tick;
    }
    let periods = (seconds / app::METRICS_EVERY.as_secs()) as usize;
    assert!(
        probes <= periods + 1,
        "{probes} probes of one tunnel in {periods} periods"
    );
}

// The metrics round can outlast a health round that began after it. Applying
// its older Healthy then would undo the newer verdict and announce a recovery
// that never happened.
#[test]
fn an_older_metrics_verdict_does_not_overwrite_a_newer_health_one() {
    let mut app = app_with_two();
    let mut timers = Timers::due();
    let metrics_generation = timers.metrics.begin();
    // The metrics round began ten seconds ago and has only now finished
    timers.metrics.last = Instant::now() - Duration::from_secs(10);
    let health_generation = timers.health.begin();
    apply_polled(
        &mut app,
        &mut timers,
        Msg::Health(
            "dev".to_string(),
            health_generation,
            vec![("db".to_string(), HealthStatus::Unhealthy)].into(),
        ),
    );
    apply_polled(
        &mut app,
        &mut timers,
        Msg::Metrics(
            "dev".to_string(),
            metrics_generation,
            vec![("db".to_string(), verdict(HealthStatus::Healthy))],
        ),
    );
    assert_eq!(app.entries[0].health, HealthStatus::Unhealthy);
}

#[test]
fn a_tunnel_that_appeared_after_the_round_began_is_not_owed_a_probe_for_it() {
    let mut app = app_with_two();
    let mut timers = Timers::due();
    let round = plan_probes(&mut app, &mut timers).metrics.expect("due");
    app.entries.push(TunnelEntry::new(
        access("late", 15999),
        TunnelStatus::Running,
        TunnelKind::Managed,
    ));
    let results = ["db", "api"]
        .map(|n| (n.to_string(), verdict(HealthStatus::Healthy)))
        .to_vec();
    apply_polled(
        &mut app,
        &mut timers,
        Msg::Metrics("dev".to_string(), round.generation, results),
    );
    assert!(!app.entries[2].needs_health_probe);
}

// Beginning a round with nothing to measure spends the metrics clock, so the
// round the list needs once it lands waits a whole period behind the health one.
#[test]
fn an_empty_list_does_not_spend_the_metrics_slot() {
    let mut app = App::new("dev");
    let mut timers = Timers::due();
    let polls = plan_probes(&mut app, &mut timers);
    assert!(polls.metrics.is_none() && polls.health.is_empty());
    app.entries = app_with_two().entries;
    assert!(plan_probes(&mut app, &mut timers).metrics.is_some());
}

// One body for the three pollers that use the flight guard: begin a round,
// let it die without a result, and check the guard is released
async fn a_round_that_panics_still_reports_and_the_next_tick_starts_another(
    begin: impl Fn(&mut App, &mut Timers) -> Option<Msg>,
    again: impl Fn(&mut App, &mut Timers) -> bool,
) {
    use std::time::Duration;
    use tokio::sync::Notify;

    let mut app = app_with_two();
    let mut timers = Timers::due();
    let empty = begin(&mut app, &mut timers).expect("the first round starts");
    assert!(
        !again(&mut app, &mut timers),
        "a round in flight must hold the guard"
    );

    // The round parks until the test has looked, then dies without a result
    let (tx, mut rx) = mpsc::unbounded_channel();
    let go = std::sync::Arc::new(Notify::new());
    let wait = go.clone();
    spawn_round(tx, empty, async move {
        wait.notified().await;
        panic!("the collector panicked");
    });
    go.notify_one();
    let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("the panicked round never reported: its guard stays set for good")
        .expect("channel open");
    apply_polled(&mut app, &mut timers, msg);

    // The clock is moved back rather than waited for
    timers.metrics.last -= Duration::from_secs(3600);
    timers.health.last -= Duration::from_secs(3600);
    timers.entries.last -= Duration::from_secs(3600);
    assert!(
        again(&mut app, &mut timers),
        "the next tick must start a new round"
    );
}

#[tokio::test]
async fn a_metrics_round_that_panics_still_reports_and_the_next_tick_starts_another() {
    a_round_that_panics_still_reports_and_the_next_tick_starts_another(
        |app, timers| {
            let round = metrics_round(app, timers)?;
            Some(Msg::Metrics(
                "dev".to_string(),
                round.generation,
                Vec::new(),
            ))
        },
        |app, timers| metrics_round(app, timers).is_some(),
    )
    .await;
}

#[tokio::test]
async fn a_health_round_that_panics_still_reports_and_the_next_tick_starts_another() {
    a_round_that_panics_still_reports_and_the_next_tick_starts_another(
        |app, timers| {
            if health_round(app, timers).is_empty() {
                return None;
            }
            let generation = timers.health.begin();
            Some(Msg::Health(
                "dev".to_string(),
                generation,
                Vec::new().into(),
            ))
        },
        |app, timers| !health_round(app, timers).is_empty(),
    )
    .await;
}

#[tokio::test]
async fn a_discovery_round_that_panics_still_reports_and_the_next_tick_starts_another() {
    a_round_that_panics_still_reports_and_the_next_tick_starts_another(
        |_, timers| {
            let generation = timers.entries.begin();
            Some(Msg::EntriesFailed(generation, "x".to_string()))
        },
        |_, timers| timers.entries.due(app::DISCOVERY_EVERY),
    )
    .await;
}

// An empty result is "nothing to say", never "every tunnel is gone": the rows
// keep what they had and only the guard is released
#[test]
fn an_empty_round_result_keeps_the_rows_last_values() {
    let mut app = app_with_two();
    let mut timers = Timers::due();
    app.entries[0].health = HealthStatus::Healthy;
    let round = metrics_round(&mut app, &mut timers).expect("a round");
    apply_polled(
        &mut app,
        &mut timers,
        Msg::Metrics("dev".to_string(), round.generation, Vec::new()),
    );
    let generation = timers.health.begin();
    apply_polled(
        &mut app,
        &mut timers,
        Msg::Health("dev".to_string(), generation, Vec::new().into()),
    );
    assert_eq!(app.entries.len(), 2);
    assert_eq!(app.entries[0].health, HealthStatus::Healthy);
    assert!(!timers.metrics.in_flight && !timers.health.in_flight);
}

// --- ops are tracked by account and name, across a switch ---

fn done(account: &str, name: &str, ok: bool, reload: bool) -> OpResult {
    OpResult {
        message: format!("{name} finished"),
        ok,
        zone_needed: None,
        reload,
        from_create: false,
        from_account: false,
        name: Some(name.to_string()),
        account: account.to_string(),
    }
}

fn a_stopped_db() -> Vec<TunnelEntry> {
    vec![TunnelEntry::new(
        access("db", 15432),
        TunnelStatus::Stopped,
        TunnelKind::Managed,
    )]
}

// An app on `prod` with a stopped `db`, and `dev` to switch to
fn prod_with_a_stopped_db() -> App {
    let mut app = App::new("prod");
    app.accounts = vec!["prod".to_string(), "dev".to_string()];
    app.replace_entries(a_stopped_db(), HashSet::new());
    app
}

#[test]
fn a_result_for_the_other_accounts_row_does_not_settle_this_ones() {
    let mut app = prod_with_a_stopped_db();
    assert_eq!(
        keys(&mut app, "s"),
        Some(Op::Start("db".to_string())),
        "prod"
    );
    keys(&mut app, ";");
    assert_eq!(app.account, "dev");
    app.replace_entries(a_stopped_db(), HashSet::new());
    assert_eq!(
        keys(&mut app, "s"),
        Some(Op::Start("db".to_string())),
        "dev"
    );

    app.apply(done("prod", "db", true, true));
    assert!(app.entries[0].pending.is_some(), "prod's result marked dev");
    assert!(!app.entries[0].pending_settle);
    // The reload the result asked for: dev's start still runs
    app.replace_entries(a_stopped_db(), HashSet::new());
    assert!(
        app.entries[0].pending.is_some(),
        "the reload dropped the marker of a start that is still running"
    );

    app.apply(done("dev", "db", true, true));
    app.replace_entries(a_stopped_db(), HashSet::new());
    assert!(
        app.entries[0].pending.is_none(),
        "its own result settles it"
    );
}

#[test]
fn coming_back_to_an_account_remembers_the_op_it_left_running() {
    let mut app = prod_with_a_stopped_db();
    assert!(keys(&mut app, "s").is_some());
    keys(&mut app, ";");
    keys(&mut app, ";");
    assert_eq!(app.account, "prod");
    assert!(app.entries.is_empty(), "rows are read again after a switch");
    app.replace_entries(a_stopped_db(), HashSet::new());

    assert!(app.entries[0].pending.is_some(), "the marker is gone");
    for k in ['S', 'R', 's'] {
        assert_eq!(app.handle_key(key(KeyCode::Char(k))), None, "{k}");
        assert_eq!(
            app.status.as_deref(),
            Some("db: start already in progress"),
            "{k}"
        );
    }
}

#[test]
fn edit_rename_and_move_are_refused_before_the_dialog_while_the_tunnel_is_starting() {
    let mut app = prod_with_a_stopped_db();
    assert!(keys(&mut app, "s").is_some());
    assert_eq!(keys(&mut app, "e"), None);
    assert_eq!(app.input_mode, InputMode::Normal, "the dialog opened");
    assert_eq!(app.status.as_deref(), Some("db: start already in progress"));
    assert!(app.status_error);
}

// An op can start while the dialog is open, so the submit checks again
fn starts_while_the_dialog_is_open(app: &mut App) {
    let account = app.account.clone();
    app.mark_pending(&account, "db", "start");
}

#[test]
fn a_rename_is_refused_if_the_same_tunnel_starts_while_it_is_typed() {
    let mut app = prod_with_a_stopped_db();
    app.account = "dev".to_string();
    keys(&mut app, "e2");
    for _ in 0.."db".len() {
        app.handle_key(key(KeyCode::Backspace));
    }
    starts_while_the_dialog_is_open(&mut app);
    assert_eq!(
        keys(&mut app, "pg\n"),
        None,
        "the rename went to the daemon"
    );
    assert_eq!(app.status.as_deref(), Some("db: start already in progress"));
    assert!(app.status_error);
}

#[test]
fn an_edit_or_move_is_refused_if_the_same_tunnel_starts_while_it_is_typed() {
    for (what, opening) in [("edit", "e1"), ("move", "e3")] {
        let mut app = prod_with_a_stopped_db();
        keys(&mut app, opening);
        starts_while_the_dialog_is_open(&mut app);
        assert_eq!(keys(&mut app, "\n"), None, "{what}");
        assert_eq!(
            app.status.as_deref(),
            Some("db: start already in progress"),
            "{what}"
        );
    }
}

#[test]
fn a_rename_marks_the_row_until_its_result_lands() {
    let mut app = prod_with_a_stopped_db();
    keys(&mut app, "e2");
    for _ in 0.."db".len() {
        app.handle_key(key(KeyCode::Backspace));
    }
    assert!(keys(&mut app, "pg\n").is_some());
    let pending = app.entries[0].pending.expect("a rename in flight");
    assert_eq!(pending.gerund(), "renaming");
    assert_eq!(keys(&mut app, "s"), None, "a start raced the rename");
}

#[test]
fn rename_move_and_edit_name_the_row_their_result_settles() {
    let tunnel = |name: &str| name.to_string();
    let rename = Op::Rename(RenameTunnel {
        account: tunnel("dev"),
        name: tunnel("db"),
        new_name: tunnel("pg"),
    });
    let moved = Op::Move(MoveTunnel {
        name: tunnel("db"),
        from: tunnel("dev"),
        to: tunnel("prod"),
        rename_to: None,
    });
    let edit = Op::Edit(EditTunnel {
        account: tunnel("dev"),
        name: tunnel("db"),
        value: tunnel("5432:15433"),
    });
    for op in [rename, moved, edit] {
        assert_eq!(ops::pending_row(&op), Some(tunnel("db")), "{op:?}");
    }
    assert_eq!(ops::pending_row(&Op::ClearLog(tunnel("db"))), None);
}

#[test]
fn every_op_that_writes_the_records_reloads_when_it_fails() {
    let name = || "db".to_string();
    let writes = [
        Op::Delete(name()),
        Op::Import(name()),
        Op::ToggleAutoStart(name()),
        Op::Edit(EditTunnel::default()),
        Op::Rename(RenameTunnel::default()),
        Op::Move(MoveTunnel::default()),
        Op::Create(NewTunnel::default()),
    ];
    for op in &writes {
        assert!(ops::rewrites_records(op), "{op:?}");
    }
    for op in [Op::Start(name()), Op::Stop(name()), Op::ClearLog(name())] {
        assert!(!ops::rewrites_records(&op), "{op:?}");
    }
}

// A move that fails after it uninstalled the old service leaves the list
// reading Running; the reload is what puts the truth back
#[test]
fn a_failed_move_asks_for_a_reload_and_frees_the_row() {
    let mut app = prod_with_a_stopped_db();
    app.entries[0].status = TunnelStatus::Running;
    app.mark_pending("prod", "db", "move");
    app.apply(done("prod", "db", false, true));
    assert!(
        app.force_refresh,
        "the list stays as the failed move left it"
    );
    app.replace_entries(a_stopped_db(), HashSet::new());
    assert!(app.entries[0].pending.is_none());
    assert_eq!(app.entries[0].status, TunnelStatus::Stopped);
}

#[test]
fn each_result_forgets_the_metrics_of_its_own_op_only() {
    let clear_db = op_tag("dev", &Op::ClearLog("db".to_string()));
    let start_api = op_tag("dev", &Op::Start("api".to_string()));
    assert_eq!(
        clear_db.forgets,
        Some(("dev".to_string(), "db".to_string()))
    );
    assert_eq!(
        start_api.forgets,
        Some(("dev".to_string(), "api".to_string()))
    );
    assert_eq!(
        op_tag("dev", &Op::Stop("api".to_string())).forgets,
        None,
        "a stop leaves the log alone"
    );

    // L on db, then s on api: db's result must not touch api's measurement
    let mut app = app_with_two();
    app.entries[0].metrics = Some(Default::default());
    app.entries[1].metrics = Some(Default::default());
    forget_for(&mut app, &clear_db);
    assert!(app.entries[0].metrics.is_none());
    assert!(
        app.entries[1].metrics.is_some(),
        "api's count was forgotten"
    );
}

#[test]
fn a_result_forgets_nothing_in_an_account_that_is_not_on_screen() {
    let mut app = app_with_two();
    app.entries[0].metrics = Some(Default::default());
    forget_for(&mut app, &op_tag("prod", &Op::Start("db".to_string())));
    assert!(app.entries[0].metrics.is_some());
}

// --- a switch of account drops what was fetched for the old one ---

#[test]
fn after_a_switch_a_health_round_for_the_previous_account_changes_no_row() {
    let mut app = App::new("dev");
    app.accounts = vec!["dev".to_string(), "prod".to_string()];
    let mut timers = Timers::due();
    let generation = timers.health.begin();
    keys(&mut app, ";");
    assert!(app.take_account_switched(), "the loop is never told");
    // What the loop does when it is told
    timers.account_changed();
    app.replace_entries(
        vec![TunnelEntry::new(
            access("db", 15432),
            TunnelStatus::Running,
            TunnelKind::Managed,
        )],
        HashSet::new(),
    );
    app.entries[0].health = HealthStatus::Healthy;
    let results = vec![("db".to_string(), HealthStatus::Unhealthy)];
    apply_polled(
        &mut app,
        &mut timers,
        Msg::Health("dev".to_string(), generation, results.into()),
    );
    assert_eq!(app.entries[0].health, HealthStatus::Healthy);
}

// Even a round the poller still counts as current: the account on the
// message is what says whose verdicts these are
#[test]
fn a_round_tagged_with_another_account_is_dropped_whatever_its_generation() {
    let mut app = App::new("prod");
    let mut timers = Timers::due();
    app.replace_entries(
        vec![TunnelEntry::new(
            access("db", 15432),
            TunnelStatus::Running,
            TunnelKind::Managed,
        )],
        HashSet::new(),
    );
    app.entries[0].health = HealthStatus::Healthy;

    let generation = timers.health.begin();
    let results = vec![("db".to_string(), HealthStatus::Unhealthy)];
    apply_polled(
        &mut app,
        &mut timers,
        Msg::Health("dev".to_string(), generation, results.into()),
    );
    assert_eq!(app.entries[0].health, HealthStatus::Healthy);
    assert!(!timers.health.in_flight, "the slot stays held");

    let generation = timers.metrics.begin();
    apply_polled(
        &mut app,
        &mut timers,
        Msg::Metrics(
            "dev".to_string(),
            generation,
            vec![("db".to_string(), Default::default())],
        ),
    );
    assert!(app.entries[0].metrics.is_none());

    let generation = timers.entries.begin();
    apply_polled(
        &mut app,
        &mut timers,
        Msg::Entries("dev".to_string(), generation, Vec::new(), HashSet::new()),
    );
    assert_eq!(app.entries.len(), 1, "dev's list replaced prod's");
}

#[test]
fn the_accounts_page_and_the_semicolon_both_tell_the_loop() {
    let mut app = App::new("dev");
    app.accounts = vec!["dev".to_string(), "prod".to_string()];
    assert!(!app.take_account_switched());
    keys(&mut app, ";");
    assert!(app.take_account_switched());
    assert!(!app.take_account_switched(), "taken once");
}

// --- quitting with an op running ---

#[test]
fn quitting_with_an_op_running_waits_for_it() {
    let mut app = app_with_two();
    app.op_started("delete db".to_string());
    app.handle_key(key(KeyCode::Char('q')));
    assert!(!app.should_quit, "quit abandoned the delete");
    assert!(app.quitting);
    let status = app.status.clone().expect("a finishing line");
    assert!(status.starts_with("finishing delete db"), "{status}");
    assert!(app.quit_since.is_some());
}

#[test]
fn ctrl_c_waits_for_a_running_op_too() {
    let mut app = app_with_two();
    app.op_started("move db".to_string());
    app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(!app.should_quit);
    assert!(app.quitting);
}

#[test]
fn a_second_quit_exits_at_once() {
    let mut app = app_with_two();
    app.op_started("delete db".to_string());
    app.handle_key(key(KeyCode::Char('q')));
    app.handle_key(key(KeyCode::Char('q')));
    assert!(app.should_quit);

    let mut app = app_with_two();
    app.op_started("delete db".to_string());
    app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(app.should_quit);
}

#[test]
fn quitting_with_nothing_running_exits_without_waiting() {
    let mut app = app_with_two();
    app.handle_key(key(KeyCode::Char('q')));
    assert!(app.should_quit);
    assert!(!app.quitting);
}

#[test]
fn the_wait_ends_when_the_last_op_reports_or_the_bound_passes() {
    let mut app = app_with_two();
    app.op_started("delete db".to_string());
    app.op_started("create cache".to_string());
    app.handle_key(key(KeyCode::Char('q')));
    app.op_finished("delete db");
    assert!(!app.quit_ready(), "one op is still running");
    let status = app.status.clone().expect("still said");
    assert!(status.contains("create cache"), "{status}");
    app.op_finished("create cache");
    assert!(app.quit_ready());

    let mut app = app_with_two();
    app.op_started("delete db".to_string());
    app.handle_key(key(KeyCode::Char('q')));
    assert!(!app.quit_overdue());
    app.quit_since = Some(Instant::now() - app::QUIT_WAIT);
    assert!(app.quit_overdue(), "a wedged op would hold the terminal");
}

// --- single keys ---

#[test]
fn stop_is_allowed_on_a_managed_row_in_error() {
    let mut app = app_with_two();
    app.entries[0].status = TunnelStatus::Error;
    assert_eq!(
        app.handle_key(key(KeyCode::Char('S'))),
        Some(Op::Stop("db".to_string())),
        "launchd restarts it in seconds: only an unload ends that"
    );
}

#[test]
fn stop_is_still_refused_on_a_stopped_row() {
    let mut app = a_stopped_app();
    assert_eq!(app.handle_key(key(KeyCode::Char('S'))), None);
    assert_eq!(app.status.as_deref(), Some("db is not running"));
}

#[test]
fn restart_on_an_unmanaged_row_leaves_its_health_alone() {
    let mut app = app_with_two();
    app.entries[0].kind = TunnelKind::External;
    app.entries[0].health = HealthStatus::Healthy;
    assert_eq!(app.handle_key(key(KeyCode::Char('R'))), None);
    assert_eq!(app.entries[0].health, HealthStatus::Healthy);
    assert!(app.status_error);
}

#[test]
fn turning_auto_start_off_does_not_read_as_starting() {
    let mut app = app_with_two();
    app.entries[0].tunnel.auto_start = true;
    assert!(app.handle_key(key(KeyCode::Char('A'))).is_some());
    assert_eq!(
        app.entries[0].pending.expect("pending").gerund(),
        "disabling auto-start"
    );

    let mut app = app_with_two();
    assert!(app.handle_key(key(KeyCode::Char('A'))).is_some());
    assert_eq!(
        app.entries[0].pending.expect("pending").gerund(),
        "enabling auto-start"
    );
}

#[test]
fn the_pending_verbs_take_their_own_spelling() {
    let gerund = |verb| {
        PendingOp {
            verb,
            since: Instant::now(),
        }
        .gerund()
    };
    assert_eq!(gerund("stop"), "stopping");
    assert_eq!(gerund("start"), "starting");
    assert_eq!(gerund("delete"), "deleting");
    assert_eq!(gerund("rename"), "renaming");
    assert_eq!(gerund("move"), "moving");
    assert_eq!(gerund("edit"), "editing");
}

fn choice(name: &str, zone: &str, hidden: bool, iap: bool) -> InstanceChoice {
    InstanceChoice {
        name: name.to_string(),
        zone: zone.to_string(),
        hidden,
        iap,
    }
}

fn at_the_instance_step() -> App {
    let mut app = at_the_name_prompt();
    app.default_zone = "europe-west1-b".to_string();
    keys(&mut app, "cache\n");
    assert_eq!(app.input_mode, InputMode::AddInstance);
    app.instances = vec![
        choice("bastion", "europe-west1-b", false, true),
        choice("old-vm", "us-central1-a", true, false),
        choice("gke-node-1", "europe-west4-a", true, false),
    ];
    app
}

fn names(app: &App) -> Vec<String> {
    app.filtered_instances()
        .iter()
        .map(|i| i.name.clone())
        .collect()
}

#[test]
fn stopped_instances_and_gke_nodes_are_hidden_until_tab_shows_them() {
    let mut app = at_the_instance_step();
    assert_eq!(names(&app), ["bastion"]);
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(names(&app), ["bastion", "old-vm", "gke-node-1"]);
    app.handle_key(key(KeyCode::Tab));
    assert_eq!(names(&app), ["bastion"]);
}

#[test]
fn the_exact_name_of_a_hidden_instance_selects_it_with_its_own_zone() {
    let mut app = at_the_instance_step();
    keys(&mut app, "old-vm\n");
    assert_eq!(app.input_mode, InputMode::AddJumpHost);
    assert_eq!(app.draft.instance, "old-vm");
    assert_eq!(app.draft.zone, "us-central1-a");
}

#[test]
fn a_hidden_instance_named_exactly_wins_over_a_shown_one_that_contains_its_name() {
    let mut app = at_the_instance_step();
    app.instances
        .push(choice("old-vm-2", "europe-west1-b", false, true));
    app.instances.sort_by_key(|i| !i.iap);
    keys(&mut app, "old-vm\n");
    assert_eq!(app.draft.instance, "old-vm");
    assert_eq!(app.draft.zone, "us-central1-a");
}

#[test]
fn a_filter_that_matches_a_shown_row_does_not_pull_in_hidden_ones() {
    let mut app = at_the_instance_step();
    keys(&mut app, "b");
    assert_eq!(names(&app), ["bastion"]);
}

#[test]
fn the_instance_filter_matches_the_zone_as_well_as_the_name() {
    let mut app = at_the_instance_step();
    app.instances
        .push(choice("cache-1", "us-central1-a", false, false));
    keys(&mut app, "us-central");
    assert_eq!(names(&app), ["cache-1"]);
}

#[test]
fn opening_the_dialog_again_hides_what_the_last_one_showed() {
    let mut app = at_the_instance_step();
    app.handle_key(key(KeyCode::Tab));
    assert!(app.show_all_instances);
    app.handle_key(key(KeyCode::Esc));
    keys(&mut app, "a1cache\n");
    assert!(!app.show_all_instances, "the new dialog inherited the view");
}

// ---- scrolling the Logs pane, and the mouse wheel (issue 348) ----

fn numbered(from: usize, to: usize) -> Vec<String> {
    (from..to).map(|i| format!("entry {i:03}")).collect()
}

fn logs_app(lines: usize) -> App {
    let mut app = app_with_two();
    app.logs = numbered(0, lines);
    // a draw measures the pane, as the loop's first one does
    screen(&app, 100, 30);
    app
}

fn on_screen(app: &App) -> String {
    let buffer = screen(app, 100, 30);
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn an_arrival_is_the_lines_new_has_that_old_did_not() {
    let old = numbered(0, 5);
    assert_eq!(lines_arrived(&old, &numbered(0, 5)), Some(0));
    assert_eq!(lines_arrived(&old, &numbered(0, 8)), Some(3));
    // the file is read as its last lines, so the front moves as it grows
    assert_eq!(lines_arrived(&old, &numbered(2, 8)), Some(3));
    // nothing in common: a cleared or rotated file, where no position holds
    assert_eq!(lines_arrived(&old, &numbered(50, 55)), None);
    assert_eq!(lines_arrived(&old, &[]), None);
    // the first read has nothing to hold a place in
    assert_eq!(lines_arrived(&[], &numbered(0, 4)), Some(4));
}

#[test]
fn a_pane_that_was_never_touched_follows_the_newest_line() {
    let app = logs_app(120);
    assert_eq!(app.log_scroll.back(), 0);
    let text = on_screen(&app);
    assert!(text.contains("entry 119"), "{text}");
    assert!(!text.contains("newer"), "{text}");
}

#[test]
fn page_up_goes_back_a_page_and_page_down_returns_the_same_distance() {
    let mut app = logs_app(120);
    app.handle_key(key(KeyCode::PageUp));
    let one_page = app.log_scroll.back();
    assert!(one_page > 0);
    app.handle_key(key(KeyCode::PageUp));
    assert_eq!(app.log_scroll.back(), one_page * 2);
    app.handle_key(key(KeyCode::PageDown));
    assert_eq!(app.log_scroll.back(), one_page);
    app.handle_key(key(KeyCode::PageDown));
    assert_eq!(app.log_scroll.back(), 0);
    // past the newest line there is nothing to page to
    app.handle_key(key(KeyCode::PageDown));
    assert_eq!(app.log_scroll.back(), 0);
}

#[test]
fn a_page_keeps_one_line_of_the_last_screen_in_view() {
    let mut app = logs_app(120);
    let before = on_screen(&app);
    let top_before = (0..120)
        .find(|i| before.contains(&format!("entry {i:03}")))
        .expect("a visible line");
    app.handle_key(key(KeyCode::PageUp));
    let after = on_screen(&app);
    assert!(
        after.contains(&format!("entry {top_before:03}")),
        "the line at the top of the old view is still on screen\n{after}"
    );
}

#[test]
fn new_lines_arriving_while_scrolled_back_do_not_move_the_view() {
    let mut app = logs_app(120);
    app.handle_key(key(KeyCode::PageUp));
    let back = app.log_scroll.back();
    let held = on_screen(&app);
    // three lines arrive: the file's tail now starts three lines later
    app.set_logs(numbered(3, 123));
    assert_eq!(
        app.log_scroll.back(),
        back + 3,
        "the count of newer lines grew"
    );
    let after = on_screen(&app);
    let strip = |text: &str| -> Vec<String> {
        text.lines()
            .filter(|l| l.contains("entry "))
            .map(|l| l[l.find("entry ").unwrap()..][..9].to_string())
            .collect()
    };
    assert_eq!(strip(&held), strip(&after), "the same lines are on screen");
    assert!(
        after.contains(&format!("\u{2193} {} newer", back + 3)),
        "{after}"
    );
}

#[test]
fn a_following_view_stays_on_the_newest_line_as_lines_arrive() {
    let mut app = logs_app(120);
    app.set_logs(numbered(5, 125));
    assert_eq!(app.log_scroll.back(), 0);
    assert!(on_screen(&app).contains("entry 124"));
}

#[test]
fn end_and_capital_g_return_to_following() {
    for code in [KeyCode::End, KeyCode::Char('G')] {
        let mut app = logs_app(120);
        app.handle_key(key(KeyCode::PageUp));
        app.handle_key(key(KeyCode::PageUp));
        assert!(app.log_scroll.back() > 0);
        app.handle_key(key(code));
        assert_eq!(app.log_scroll.back(), 0, "{code:?}");
        let text = on_screen(&app);
        assert!(text.contains("entry 119"), "{code:?}\n{text}");
        assert!(!text.contains("newer"), "{code:?}\n{text}");
    }
}

#[test]
fn the_offset_is_clamped_to_the_first_line() {
    let mut app = logs_app(120);
    for _ in 0..100 {
        app.handle_key(key(KeyCode::PageUp));
    }
    let furthest = app.log_scroll.back();
    assert_eq!(furthest, app.log_scroll.extent.get().max_back);
    let text = on_screen(&app);
    assert!(
        text.contains("entry 000"),
        "the oldest line is at the top\n{text}"
    );
    // one more press does not move it, and one page forward moves a page
    app.handle_key(key(KeyCode::PageUp));
    assert_eq!(app.log_scroll.back(), furthest);
}

#[test]
fn a_taller_terminal_pulls_a_stale_offset_back_into_range() {
    let mut app = logs_app(40);
    for _ in 0..10 {
        app.handle_key(key(KeyCode::PageUp));
    }
    // the same log drawn where everything fits: nothing can be hidden
    screen(&app, 100, 70);
    assert_eq!(app.log_scroll.back(), 0);
}

#[test]
fn a_read_that_shares_nothing_with_the_last_follows_the_new_file() {
    let mut app = logs_app(120);
    app.handle_key(key(KeyCode::PageUp));
    app.set_logs(numbered(500, 520));
    assert_eq!(app.log_scroll.back(), 0);
}

#[test]
fn moving_the_selection_goes_back_to_following() {
    let mut app = logs_app(120);
    app.handle_key(key(KeyCode::PageUp));
    assert!(app.log_scroll.back() > 0);
    app.handle_key(key(KeyCode::Char('j')));
    assert_eq!(app.log_scroll.back(), 0);
}

#[test]
fn clearing_the_log_goes_back_to_following() {
    let mut app = logs_app(120);
    app.handle_key(key(KeyCode::PageUp));
    app.clear_logs();
    assert_eq!(app.log_scroll.back(), 0);
    assert!(app.logs.is_empty());
}

fn wheel(
    kind: crossterm::event::MouseEventKind,
    column: u16,
    row: u16,
) -> crossterm::event::MouseEvent {
    crossterm::event::MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    }
}

#[test]
fn the_wheel_over_logs_scrolls_the_log_and_leaves_the_selection() {
    use crossterm::event::MouseEventKind::{ScrollDown, ScrollUp};
    let mut app = logs_app(120);
    let logs = app.pane_rects.get().logs;
    assert!(
        logs.width > 0 && logs.height > 0,
        "a draw recorded the pane"
    );
    let (x, y) = (logs.x + 3, logs.y + 3);
    app.handle_mouse(wheel(ScrollUp, x, y));
    assert_eq!(app.log_scroll.back(), WHEEL_LOG_LINES);
    app.handle_mouse(wheel(ScrollUp, x, y));
    assert_eq!(app.log_scroll.back(), WHEEL_LOG_LINES * 2);
    app.handle_mouse(wheel(ScrollDown, x, y));
    assert_eq!(app.log_scroll.back(), WHEEL_LOG_LINES);
    assert_eq!(app.selected, 0, "the list did not move");
}

#[test]
fn the_wheel_over_the_list_moves_the_selection_like_j_and_k() {
    use crossterm::event::MouseEventKind::{ScrollDown, ScrollUp};
    let mut app = logs_app(120);
    let list = app.pane_rects.get().list;
    let (x, y) = (list.x + 3, list.y + 2);
    app.handle_mouse(wheel(ScrollDown, x, y));
    assert_eq!(app.selected, 1);
    // the end of the list holds, as `j` does
    app.handle_mouse(wheel(ScrollDown, x, y));
    assert_eq!(app.selected, 1);
    app.handle_mouse(wheel(ScrollUp, x, y));
    assert_eq!(app.selected, 0);
    assert_eq!(app.log_scroll.back(), 0);
}

#[test]
fn the_wheel_elsewhere_and_every_other_mouse_event_do_nothing() {
    use crossterm::event::{MouseButton, MouseEventKind};
    let mut app = logs_app(120);
    let logs = app.pane_rects.get().logs;
    // the footer row is in neither pane
    app.handle_mouse(wheel(MouseEventKind::ScrollUp, 2, 29));
    assert_eq!(app.log_scroll.back(), 0);
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
        MouseEventKind::Drag(MouseButton::Left),
        MouseEventKind::Moved,
        MouseEventKind::ScrollLeft,
        MouseEventKind::ScrollRight,
    ] {
        app.handle_mouse(wheel(kind, logs.x + 3, logs.y + 3));
        assert_eq!(app.log_scroll.back(), 0, "{kind:?}");
        assert_eq!(app.selected, 0, "{kind:?}");
    }
}

#[test]
fn the_wheel_is_ignored_while_a_page_or_dialog_is_open() {
    use crossterm::event::MouseEventKind::ScrollUp;
    let mut app = logs_app(120);
    let logs = app.pane_rects.get().logs;
    app.input_mode = InputMode::Help;
    app.handle_mouse(wheel(ScrollUp, logs.x + 3, logs.y + 3));
    assert_eq!(app.log_scroll.back(), 0);
}

#[test]
fn the_watchdog_is_offered_only_while_notifications_are_on() {
    // Off: an install would deliver nothing, so the offer would be a false errand
    assert!(!watchdog_offer_due(false, true, false));
    assert!(watchdog_offer_due(false, true, true));
    assert!(!watchdog_offer_due(true, true, true), "already installed");
    assert!(
        !watchdog_offer_due(false, false, true),
        "never over a status"
    );
}

fn write_config(text: &str) {
    std::fs::write(crate::config::config_path().expect("path"), text).expect("write");
}

fn read_config() -> String {
    std::fs::read_to_string(crate::config::config_path().expect("path")).expect("read")
}

#[test]
fn n_flips_notifications_on_disk_and_in_the_app_and_a_second_n_flips_back() {
    let _dir = crate::config::testing::TempConfigDir::new();
    let text = "config_version = 2\nselected_account = \"dev\"\n# kept\n\n[notifications]\nenabled = false\nup = true\n";
    write_config(text);
    let mut app = keymap_fixture();
    app.watchdog_installed = Some(true);
    app.handle_key(key(KeyCode::Char('N')));
    assert_eq!(app.status.as_deref(), Some("notifications on"));
    assert_eq!(app.notice_message(), Some("notifications on"));
    assert!(app.notifications_on);
    assert_eq!(
        read_config(),
        text.replace("enabled = false", "enabled = true")
    );
    app.handle_key(key(KeyCode::Char('N')));
    assert_eq!(app.status.as_deref(), Some("notifications off"));
    assert!(!app.notifications_on);
    assert_eq!(
        read_config(),
        text,
        "byte-identical apart from the one line"
    );
}

#[test]
fn turning_notifications_on_without_a_watchdog_follows_with_the_offer() {
    let _dir = crate::config::testing::TempConfigDir::new();
    write_config("config_version = 2\nselected_account = \"dev\"\n");
    let mut app = keymap_fixture();
    app.watchdog_installed = Some(false);
    app.handle_key(key(KeyCode::Char('N')));
    assert_eq!(
        app.status.as_deref(),
        Some(format!("notifications on; {WATCHDOG_OFFER}").as_str())
    );
}

#[test]
fn a_notifications_toggle_that_cannot_save_leaves_the_value_and_says_why() {
    let _dir = crate::config::testing::TempConfigDir::new();
    // A file that does not parse is refused before anything is written
    write_config("selected_account = [\n");
    let mut app = keymap_fixture();
    app.handle_key(key(KeyCode::Char('N')));
    assert!(!app.notifications_on);
    assert!(app.status_error);
    let status = app.status.clone().unwrap_or_default();
    assert!(
        status.starts_with("notifications not changed: "),
        "{status}"
    );
    assert_eq!(read_config(), "selected_account = [\n");
}

fn ansi(command: impl crossterm::Command) -> String {
    let mut out = String::new();
    command.write_ansi(&mut out).unwrap();
    out
}

#[test]
fn the_terminal_is_asked_for_wheel_reports_and_never_for_mouse_motion() {
    let on = ansi(EnableWheel);
    assert!(on.contains("?1000h") && on.contains("?1006h"), "{on:?}");
    for motion in ["?1002h", "?1003h", "?1015h"] {
        assert!(!on.contains(motion), "{motion} in {on:?}");
    }
}

#[test]
fn leaving_the_terminal_releases_exactly_what_entering_took() {
    let off = ansi(DisableWheel);
    assert!(off.contains("?1006l") && off.contains("?1000l"), "{off:?}");
    assert!(!off.contains("?1003l"), "{off:?}");
}

// The third choice: a proxy through an instance, so it asks the name, the
// instance and the local port, and sends a SOCKS add (#457)
#[test]
fn a_socks_tunnel_is_added_in_three_steps() {
    let mut app = app_with_two();
    app.default_zone = "europe-west1-b".to_string();
    keys(&mut app, "a3");
    assert_eq!(app.input_mode, InputMode::AddName);
    assert_eq!(app.draft.mode, TunnelMode::Socks);
    assert_eq!(app.input_mode.step(TunnelMode::Socks), Some((1, 3)));
    keys(&mut app, "mongo\n");
    assert_eq!(app.input_mode, InputMode::AddInstance);
    assert_eq!(app.input_mode.step(TunnelMode::Socks), Some((2, 3)));
    app.instances_failed("gcloud exited 1");
    keys(&mut app, "bastion\n");
    assert_eq!(
        app.input_mode,
        InputMode::AddLocalPort,
        "no host and no remote port"
    );
    assert_eq!(app.input_mode.step(TunnelMode::Socks), Some((3, 3)));
    assert_eq!(app.draft.remote_port, 22, "the instance's ssh port");
    match keys(&mut app, "\n") {
        Some(Op::Create(draft)) => {
            assert_eq!(draft.mode, TunnelMode::Socks);
            assert_eq!(draft.instance, "bastion");
            assert!(draft.host.is_empty());
        }
        other => panic!("expected a create, got {other:?}"),
    }
}

// Every probe of a direct tunnel is an IAP connection to the instance and a
// session its target sees: about 720 an hour per tunnel at 5 s. A tunnel with
// live clients is proving itself, and an idle one nobody is looking at can
// wait for the watchdog's interval (#459)
fn direct_db() -> TunnelEntry {
    TunnelEntry::new(
        access("db", 15432),
        TunnelStatus::Running,
        TunnelKind::Managed,
    )
}

fn with_clients(mut entry: TunnelEntry, n: u64) -> TunnelEntry {
    entry.metrics = Some(crate::probe::TunnelMetrics {
        active_connections: n,
        ..Default::default()
    });
    entry
}

#[test]
fn a_direct_tunnel_is_probed_only_when_it_has_something_to_learn() {
    let now = Instant::now();
    let checked = |secs: u64| Some(now - Duration::from_secs(secs));

    // Never checked: the first verdict is owed, clients or not
    assert!(ops::probe_due(&with_clients(direct_db(), 3), false, now));

    // Live clients: no probe, selected or not
    let mut busy = with_clients(direct_db(), 3);
    busy.health_at = checked(5);
    assert!(!ops::probe_due(&busy, true, now));
    assert!(!ops::probe_due(&busy, false, now));

    // Idle and selected: every round
    let mut idle = with_clients(direct_db(), 0);
    idle.health_at = checked(5);
    assert!(ops::probe_due(&idle, true, now));
    // Idle and not selected: once per idle interval
    assert!(!ops::probe_due(&idle, false, now));
    idle.health_at = checked(ops::IDLE_PROBE_EVERY.as_secs());
    assert!(ops::probe_due(&idle, false, now));

    // A jump tunnel's probe opens no IAP connection: every round
    let mut jump = with_clients(direct_db(), 3);
    jump.tunnel.spec = crate::state::TunnelSpec::Access {
        target: crate::state::AccessTarget::Jump {
            instance: "bastion".to_string(),
            zone: "europe-west1-b".to_string(),
            host: "10.0.0.10".to_string(),
        },
        remote_port: 443,
        local_port: 8443,
    };
    jump.health_at = checked(5);
    assert!(ops::probe_due(&jump, false, now));

    // A SOCKS tunnel's probe reaches the instance's sshd, so it follows the
    // direct tunnels' cadence (#480)
    let mut socks = with_clients(direct_db(), 3);
    socks.tunnel.spec = crate::state::TunnelSpec::Access {
        target: crate::state::AccessTarget::Socks {
            instance: "bastion".to_string(),
            zone: "europe-west1-b".to_string(),
        },
        remote_port: 22,
        local_port: 1080,
    };
    socks.health_at = checked(5);
    // Its probe opens no IAP connection, and a client like Compass stays
    // connected for hours, so being busy does not stop it: the selected row
    // is measured every round, the others every idle interval (#482)
    assert!(ops::probe_due(&socks, true, now), "busy and selected");
    assert!(
        !ops::probe_due(&socks, false, now),
        "busy, not selected, checked 5 s ago"
    );
    socks.health_at = checked(ops::IDLE_PROBE_EVERY.as_secs());
    assert!(
        ops::probe_due(&socks, false, now),
        "busy, not selected, checked 30 s ago"
    );
    socks.metrics = None;
    socks.health_at = checked(5);
    assert!(ops::probe_due(&socks, true, now), "idle and selected");
    assert!(
        !ops::probe_due(&socks, false, now),
        "idle, not selected, checked 5 s ago"
    );
}

#[test]
fn a_busy_direct_tunnel_is_measured_without_a_probe_and_owes_none() {
    let mut app = app_with_two();
    app.entries[0] = with_clients(direct_db(), 2);
    app.entries[0].health = HealthStatus::Healthy;
    app.entries[0].health_at = Some(Instant::now());
    let mut timers = Timers::due();
    let polls = plan_probes(&mut app, &mut timers);
    let round = polls.metrics.expect("a round");
    let db = round
        .targets
        .iter()
        .find(|t| t.tunnel.name == "db")
        .expect("still measured: its clients and uptime");
    assert!(!db.probe, "no probe while clients are connected");
    assert!(
        !polls.health.iter().any(|(n, _)| n == "db"),
        "and the health round does not probe it instead"
    );

    // The round comes back without a verdict: nothing is owed, and the last
    // latency and verdict stand
    app.entries[0].metrics.as_mut().unwrap().latency = Some(Duration::from_millis(250));
    let generation = round.generation;
    apply_polled(
        &mut app,
        &mut timers,
        Msg::Metrics(
            "dev".to_string(),
            generation,
            vec![(
                "db".to_string(),
                crate::probe::TunnelMetrics {
                    active_connections: 2,
                    available: true,
                    ..Default::default()
                },
            )],
        ),
    );
    let db = &app.entries[0];
    assert!(
        !db.needs_health_probe,
        "a skipped probe is not a failed one"
    );
    assert_eq!(db.health, HealthStatus::Healthy);
    assert_eq!(
        db.metrics.as_ref().and_then(|m| m.latency),
        Some(Duration::from_millis(250))
    );
    assert!(
        db.history.is_empty(),
        "the chart gets no sample nobody measured"
    );
}

#[test]
fn a_zones_failure_keeps_the_account_and_project_it_was_asked_for() {
    match zones_msg("demo", "example-dev-1a2b", Err(anyhow::anyhow!("denied"))) {
        Msg::ZonesFailed(a, p, why) => {
            assert_eq!((a.as_str(), p.as_str()), ("demo", "example-dev-1a2b"));
            assert!(why.contains("denied"), "{why}");
        }
        _ => panic!("not ZonesFailed"),
    }
}

#[test]
fn a_configurations_failure_is_not_an_empty_list() {
    assert!(matches!(
        configurations_msg(Err(anyhow::anyhow!("x"))),
        Msg::ConfigurationsFailed(_)
    ));
}

// Each begin takes the next number, so a result can be matched to its round
#[test]
fn each_round_begins_under_the_next_generation() {
    let mut p = Poller::due_now();
    assert_eq!(p.begin(), 1);
    assert_eq!(p.begin(), 2);
    p.invalidate();
    assert_eq!(p.begin(), 4);
}

// A clock a whole hour in the past is due at once; a clock in the future never is
#[test]
fn the_timers_start_and_restart_an_hour_in_the_past() {
    let hour = Duration::from_secs(3600);
    let mut timers = Timers::due();
    assert!(timers.sample.elapsed() >= hour);
    assert!(timers.lb.elapsed() >= hour);

    timers.sample = Instant::now();
    timers.lb = Instant::now();
    timers.force();
    assert!(
        timers.sample.elapsed() >= hour,
        "the sampler was not forced"
    );
    assert!(
        timers.lb.elapsed() >= hour,
        "the load balancer was not forced"
    );
}

#[test]
fn the_log_follows_a_metrics_round_only_while_it_is_fresh() {
    let mut timers = Timers::due();
    assert!(!timers_logs_due(&timers), "the round began an hour ago");
    timers.metrics.begin();
    assert!(timers_logs_due(&timers), "the round began just now");
}

fn measured_db() -> Vec<(String, crate::probe::TunnelMetrics)> {
    vec![(
        "db".to_string(),
        crate::probe::TunnelMetrics {
            latency: Some(Duration::from_millis(7)),
            ..Default::default()
        },
    )]
}

// A round that did not probe carries the last measured latency; one that did
// probe, or that measured a latency of its own, shows what it found
#[test]
fn only_a_round_that_neither_probed_nor_timed_carries_the_last_latency() {
    let land = |app: &mut App, timers: &mut Timers, latency, health| {
        let generation = timers.metrics.begin();
        let round = vec![(
            "db".to_string(),
            crate::probe::TunnelMetrics {
                latency,
                health,
                ..Default::default()
            },
        )];
        apply_polled(
            app,
            timers,
            Msg::Metrics("dev".to_string(), generation, round),
        );
        app.entries[0].metrics.as_ref().and_then(|m| m.latency)
    };
    let seven = Some(Duration::from_millis(7));
    let mut app = app_with_two();
    let mut timers = Timers::due();
    assert_eq!(land(&mut app, &mut timers, seven, None), seven);
    assert_eq!(
        land(&mut app, &mut timers, None, None),
        seven,
        "a round that measured nothing keeps the last latency"
    );
    assert_eq!(
        land(&mut app, &mut timers, None, Some(HealthStatus::Healthy)),
        None,
        "a probe with no timing has no latency to show"
    );
    let two = Some(Duration::from_millis(2));
    assert_eq!(land(&mut app, &mut timers, two, None), two);
}

// Both halves of the guard matter: an older round for the right account and the
// current round for another account each land on the wrong list
#[test]
fn a_metrics_round_lands_only_when_it_is_current_and_for_this_account() {
    let mut app = app_with_two();
    let mut timers = Timers::due();
    let older = timers.metrics.begin();
    timers.metrics.invalidate();
    apply_polled(
        &mut app,
        &mut timers,
        Msg::Metrics("dev".to_string(), older, measured_db()),
    );
    assert!(app.entries[0].metrics.is_none(), "an older round landed");

    let current = timers.metrics.begin();
    apply_polled(
        &mut app,
        &mut timers,
        Msg::Metrics("prod".to_string(), current, measured_db()),
    );
    assert!(
        app.entries[0].metrics.is_none(),
        "another account's round landed"
    );

    let current = timers.metrics.begin();
    apply_polled(
        &mut app,
        &mut timers,
        Msg::Metrics("dev".to_string(), current, measured_db()),
    );
    assert!(app.entries[0].metrics.is_some());
}

// A verdict dated after the round began is newer than the round and stays;
// one dated at the start, or before it, is replaced
#[test]
fn a_health_round_keeps_a_verdict_newer_than_itself_and_replaces_an_older_one() {
    let health_of = |app: &mut App, timers: &mut Timers, at: Option<Instant>| {
        let generation = timers.health.begin();
        app.entries[0].health = HealthStatus::Healthy;
        app.entries[0].health_at = at.or(Some(timers.health.last));
        if let Some(at) = at {
            app.entries[0].health_at = Some(at);
        }
        apply_polled(
            app,
            timers,
            Msg::Health(
                "dev".to_string(),
                generation,
                vec![("db".to_string(), HealthStatus::Unhealthy)].into(),
            ),
        );
        app.entries[0].health
    };
    let mut app = app_with_two();
    let mut timers = Timers::due();

    let later = Instant::now() + Duration::from_secs(60);
    assert_eq!(
        health_of(&mut app, &mut timers, Some(later)),
        HealthStatus::Healthy,
        "a newer verdict was overwritten"
    );
    let earlier = Instant::now() - Duration::from_secs(60);
    assert_eq!(
        health_of(&mut app, &mut timers, Some(earlier)),
        HealthStatus::Unhealthy,
        "an older verdict stood"
    );
    // Dated at the round's own start: not newer than it
    assert_eq!(
        health_of(&mut app, &mut timers, None),
        HealthStatus::Unhealthy,
        "a verdict from the same instant was kept"
    );
}

#[test]
fn the_load_balancer_is_asked_for_once_a_period() {
    let mut app = app_with_two();
    let mut timers = Timers::due();
    let first = metrics_round(&mut app, &mut timers).expect("due");
    assert!(first.include_lb, "the first round asks for it");

    timers.metrics.in_flight = false;
    timers.metrics.last = Instant::now() - app::METRICS_EVERY;
    let second = metrics_round(&mut app, &mut timers).expect("due again");
    assert!(!second.include_lb, "asked twice in one period");

    timers.metrics.in_flight = false;
    timers.metrics.last = Instant::now() - app::METRICS_EVERY;
    timers.lb = Instant::now() - app::LB_EVERY;
    assert!(
        metrics_round(&mut app, &mut timers)
            .expect("due")
            .include_lb
    );
}

// Only the selected row is probed ahead of its idle interval, so which row is
// selected decides who is asked
#[test]
fn a_health_round_probes_the_selected_row_ahead_of_its_idle_interval() {
    let mut app = App::new("dev");
    app.entries = vec![
        TunnelEntry::new(
            access("db", 15432),
            TunnelStatus::Running,
            TunnelKind::Managed,
        ),
        TunnelEntry::new(
            access("cache", 16379),
            TunnelStatus::Running,
            TunnelKind::Managed,
        ),
    ];
    for e in &mut app.entries {
        e.health = HealthStatus::Healthy;
        e.health_at = Some(Instant::now());
    }
    app.health_stale = true;
    let mut timers = Timers::due();

    app.selected = 1;
    let probed = health_round(&mut app, &mut timers);
    let names: Vec<_> = probed.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["cache"]);
}

// A health round already out keeps its begin instant: its verdicts are dated by it
#[test]
fn a_metrics_round_leaves_a_health_round_in_flight_dated_as_it_was() {
    let mut app = app_with_two();
    let mut timers = Timers::due();
    timers.health.begin();
    let began = timers.health.last;
    let polls = plan_probes(&mut app, &mut timers);
    assert!(polls.metrics.is_some());
    assert_eq!(timers.health.last, began, "the begin instant was reset");

    // With none in flight, a metrics round brings the health clock round too, so
    // the row it does not cover is probed on the same tick
    let mut app = app_with_two();
    app.entries.push(TunnelEntry::new(
        access("pid-1", 0),
        TunnelStatus::Running,
        TunnelKind::External,
    ));
    let mut timers = Timers::due();
    timers.health.last = Instant::now();
    let polls = plan_probes(&mut app, &mut timers);
    let health: Vec<_> = polls.health.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(health, ["pid-1"], "the health clock was not brought round");
}

// `schedule` with nothing due: the sampler stays asleep unless a port on
// screen can have clients, and no health round starts for no one
#[tokio::test]
async fn a_tick_with_nothing_to_probe_starts_no_round() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut app = App::new("dev");
    let mut timers = Timers::due();
    timers.entries.begin();
    timers.metrics.begin();
    let sampled = timers.sample;
    schedule(&mut app, &mut timers, &tx);
    assert!(
        !timers.health.in_flight,
        "a health round started for no row"
    );
    assert_eq!(timers.sample, sampled, "the sampler ran for no port");
    drop(tx);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn the_sampler_runs_when_its_clock_is_due_and_a_port_is_on_screen() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut app = app_with_two();
    let mut timers = Timers::due();
    timers.entries.begin();
    timers.metrics.begin();
    timers.health.begin();

    schedule(&mut app, &mut timers, &tx);
    assert!(
        timers.sample.elapsed() < app::SAMPLE_EVERY,
        "a due sampler did not run"
    );

    // Not due yet: left alone however many ports there are
    timers.sample = Instant::now() - app::SAMPLE_EVERY / 2;
    schedule(&mut app, &mut timers, &tx);
    assert!(
        timers.sample.elapsed() >= app::SAMPLE_EVERY / 4,
        "a sampler that was not due ran"
    );
}

// ---- The pickers and the accounts page, key by key ----

fn press(app: &mut App, code: KeyCode) -> Option<Op> {
    app.handle_key(key(code))
}

fn instance(name: &str, zone: &str, hidden: bool) -> InstanceChoice {
    InstanceChoice {
        name: name.to_string(),
        zone: zone.to_string(),
        hidden,
        iap: true,
    }
}

fn at_the_instance_picker() -> App {
    let mut app = app_with_two();
    app.instances = vec![
        instance("bastion", "europe-west1-b", false),
        instance("jump", "europe-west1-c", false),
        instance("node-1", "europe-west1-d", true),
    ];
    app.input_mode = InputMode::AddInstance;
    app
}

#[test]
fn the_instance_picker_moves_filters_and_shows_what_is_hidden() {
    let mut app = at_the_instance_picker();
    assert_eq!(app.hidden_instances(), 1);
    assert_eq!(
        app.filtered_instances().len(),
        2,
        "a hidden row is not offered"
    );

    press(&mut app, KeyCode::Down);
    assert_eq!(app.instance_selected, 1);
    press(&mut app, KeyCode::Down);
    assert_eq!(app.instance_selected, 1, "stops on the last row");
    press(&mut app, KeyCode::Up);
    assert_eq!(app.instance_selected, 0);
    press(&mut app, KeyCode::Up);
    assert_eq!(app.instance_selected, 0);

    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Char('x'));
    assert_eq!(app.input, "jx");
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Backspace);
    assert_eq!(app.input, "j");
    assert_eq!(
        app.instance_selected, 0,
        "a changed filter starts at the top"
    );
    assert_eq!(app.filtered_instances()[0].name, "jump");
}

#[test]
fn the_name_of_a_hidden_instance_typed_whole_brings_it_back() {
    let mut app = at_the_instance_picker();
    app.input = "node-1".to_string();
    let shown = app.filtered_instances();
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].name, "node-1");
}

#[test]
fn a_filter_that_matches_nothing_does_not_bring_back_every_hidden_instance() {
    let mut app = at_the_instance_picker();
    app.instances = vec![
        instance("old-1", "europe-west1-b", true),
        instance("old-2", "europe-west1-c", true),
    ];
    // No filter and nothing shown is an empty list, not the hidden ones
    assert!(app.filtered_instances().is_empty());
    assert_eq!(app.hidden_instances(), 2);
    app.instances
        .push(instance("live", "europe-west1-d", false));
    assert_eq!(
        app.hidden_instances(),
        2,
        "only the hidden ones are counted"
    );
    app.instances.clear();
    assert_eq!(app.hidden_instances(), 0);
}

#[test]
fn a_reload_keeps_the_selected_tunnel_and_otherwise_starts_at_the_top() {
    let mut app = a_stopped_app();
    let rows = || {
        ["a", "b", "c"]
            .iter()
            .enumerate()
            .map(|(i, name)| {
                TunnelEntry::new(
                    access(name, 15400 + i as u16),
                    TunnelStatus::Running,
                    TunnelKind::Managed,
                )
            })
            .collect::<Vec<_>>()
    };
    app.replace_entries(rows(), HashSet::new());
    assert_eq!(app.selected, 0, "a first load starts at the top");
    app.selected = 2;
    app.replace_entries(rows(), HashSet::new());
    assert_eq!(app.selected, 2, "the same tunnel stays selected");
    app.selected = 1;
    app.replace_entries(rows().into_iter().take(1).collect(), HashSet::new());
    assert_eq!(app.selected, 0);
}

// ---- projects, zones and configurations ----

fn project(id: &str, name: &str) -> ProjectChoice {
    ProjectChoice {
        project_id: id.to_string(),
        name: name.to_string(),
    }
}

#[test]
fn a_project_filter_matches_the_id_or_the_name_alone() {
    let mut app = app_with_two();
    app.projects_list = vec![project("alpha-1", "Zed"), project("beta-2", "Gamma")];
    app.input = "alp".to_string();
    assert_eq!(app.filtered_projects().len(), 1, "the id alone");
    app.input = "gam".to_string();
    assert_eq!(app.filtered_projects().len(), 1, "the name alone");
    app.input = "zzz".to_string();
    assert!(app.filtered_projects().is_empty());
    app.input.clear();
    assert_eq!(app.filtered_projects().len(), 2);
}

#[test]
fn the_project_picker_edits_moves_and_refuses_an_empty_choice() {
    let mut app = app_with_two();
    app.projects_list = vec![project("alpha-1", ""), project("beta-2", "")];
    app.input_mode = InputMode::AccountProjectPick;
    press(&mut app, KeyCode::Down);
    assert_eq!(app.project_selected, 1);
    press(&mut app, KeyCode::Up);
    assert_eq!(app.project_selected, 0);
    press(&mut app, KeyCode::Char('b'));
    press(&mut app, KeyCode::Char('z'));
    press(&mut app, KeyCode::Backspace);
    assert_eq!(app.input, "b");

    // Nothing matches and nothing is typed: Enter has nothing to take
    let mut empty = app_with_two();
    empty.input_mode = InputMode::AccountProjectPick;
    empty.account_draft.project = "kept".to_string();
    press(&mut empty, KeyCode::Enter);
    assert_eq!(empty.input_mode, InputMode::AccountProjectPick);
    assert_eq!(empty.account_draft.project, "kept");
}

#[test]
fn the_zone_picker_leaves_edits_moves_and_refuses_an_empty_choice() {
    let mut app = app_with_two();
    app.zones_list = vec!["europe-west1-b".into(), "europe-west1-c".into()];
    app.input_mode = InputMode::AccountZonePick;
    press(&mut app, KeyCode::Down);
    assert_eq!(app.zone_selected, 1);
    press(&mut app, KeyCode::Up);
    assert_eq!(app.zone_selected, 0);
    press(&mut app, KeyCode::Char('c'));
    press(&mut app, KeyCode::Char('9'));
    press(&mut app, KeyCode::Backspace);
    assert_eq!(app.input, "c");
    press(&mut app, KeyCode::Esc);
    assert_eq!(
        app.input_mode,
        InputMode::Accounts,
        "Esc goes back to the page"
    );

    let mut empty = app_with_two();
    empty.input_mode = InputMode::AccountZonePick;
    empty.draft_error = None;
    press(&mut empty, KeyCode::Enter);
    assert_eq!(empty.input_mode, InputMode::AccountZonePick);
    assert!(empty.draft_error.is_none());
}

fn configuration(name: &str, project: Option<&str>) -> ConfigurationChoice {
    ConfigurationChoice {
        name: name.to_string(),
        project: project.map(str::to_string),
        is_active: false,
    }
}

#[test]
fn a_configuration_filter_matches_the_name_or_the_project_alone() {
    let mut app = app_with_two();
    app.configurations_list = vec![
        configuration("work", Some("example-dev-1a2b")),
        configuration("home", None),
    ];
    app.input = "wor".to_string();
    assert_eq!(app.filtered_configurations().len(), 1, "the name alone");
    app.input = "1a2b".to_string();
    assert_eq!(app.filtered_configurations().len(), 1, "the project alone");
    app.input = "zzz".to_string();
    assert!(app.filtered_configurations().is_empty());
}

#[test]
fn the_configuration_picker_moves_edits_and_takes_only_one_with_a_project() {
    let mut app = app_with_two();
    app.configurations_list = vec![
        configuration("home", None),
        configuration("work", Some("example-dev-1a2b")),
    ];
    app.input_mode = InputMode::AccountConfigurationPick;
    press(&mut app, KeyCode::Down);
    assert_eq!(app.configuration_selected, 1);
    press(&mut app, KeyCode::Up);
    assert_eq!(app.configuration_selected, 0);
    press(&mut app, KeyCode::Char('x'));
    press(&mut app, KeyCode::Backspace);
    assert_eq!(app.input, "");

    // `home` has no project: refused, with the command that sets one
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.input_mode, InputMode::AccountConfigurationPick);
    assert!(app
        .draft_error
        .as_deref()
        .unwrap()
        .contains("has no project"));

    // `work` has one: taken
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.input_mode, InputMode::AccountName);
    assert_eq!(app.account_draft.configuration, "work");
    assert!(app.draft_error.is_none());

    // Nothing listed, nothing typed: nothing to take
    let mut empty = app_with_two();
    empty.input_mode = InputMode::AccountConfigurationPick;
    press(&mut empty, KeyCode::Enter);
    assert_eq!(empty.input_mode, InputMode::AccountConfigurationPick);
}

#[test]
fn the_domain_and_account_choosers_move_and_leave() {
    let mut app = app_with_two();
    app.domains = vec!["a.example.com".into(), "b.example.com".into()];
    app.input_mode = InputMode::AddDomain;
    press(&mut app, KeyCode::Down);
    assert_eq!(app.domain_selected, 1);
    press(&mut app, KeyCode::Down);
    assert_eq!(app.domain_selected, 1);
    press(&mut app, KeyCode::Up);
    assert_eq!(app.domain_selected, 0);
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.input_mode, InputMode::Normal);

    let mut app = app_with_two();
    app.accounts = vec!["dev".into(), "prod".into(), "qa".into()];
    app.input_mode = InputMode::MoveTo;
    press(&mut app, KeyCode::Down);
    assert_eq!(app.move_selected, 1);
    press(&mut app, KeyCode::Down);
    assert_eq!(
        app.move_selected, 1,
        "two other accounts, so row 1 is the last"
    );
    press(&mut app, KeyCode::Up);
    assert_eq!(app.move_selected, 0);
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.input_mode, InputMode::Normal);
}

#[test]
fn escape_leaves_the_edit_chooser() {
    let mut app = app_with_two();
    app.input_mode = InputMode::ChooseEdit;
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.input_mode, InputMode::Normal);
}

#[test]
fn the_accounts_page_closes_on_q_colon_or_escape_and_moves_with_k_and_up() {
    for code in [KeyCode::Esc, KeyCode::Char('q'), KeyCode::Char(':')] {
        let mut app = app_with_two();
        app.accounts = vec!["dev".into(), "prod".into()];
        app.input_mode = InputMode::Accounts;
        app.account_notice = Some(Notice {
            text: "x".to_string(),
            ok: true,
        });
        press(&mut app, code);
        assert_eq!(app.input_mode, InputMode::Normal, "{code:?}");
        assert!(app.account_notice.is_none(), "{code:?}");
    }
    for code in [KeyCode::Up, KeyCode::Char('k')] {
        let mut app = app_with_two();
        app.accounts = vec!["dev".into(), "prod".into()];
        app.input_mode = InputMode::Accounts;
        app.account_selected = 1;
        press(&mut app, code);
        assert_eq!(app.account_selected, 0, "{code:?}");
    }
}

#[test]
fn a_confirmation_with_no_account_named_removes_nothing() {
    let mut app = app_with_two();
    app.input_mode = InputMode::AccountConfirm;
    assert!(app.account_draft.name.is_empty());
    assert_eq!(press(&mut app, KeyCode::Char('y')), None);
    assert_eq!(app.input_mode, InputMode::Accounts);

    app.account_draft.name = "prod".to_string();
    app.input_mode = InputMode::AccountConfirm;
    assert_eq!(
        press(&mut app, KeyCode::Char('y')),
        Some(Op::AccountRemove("prod".to_string()))
    );
}

#[test]
fn only_a_list_failure_in_the_error_slot_is_cleared_by_typing_a_name() {
    let mut app = at_the_instance_picker();
    // An error that is not the list's stays
    app.set_error("Could not start db");
    app.input = "bastion".to_string();
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.status.as_deref(), Some("Could not start db"));

    // A status that reads like the list's, but is not an error, stays
    let mut app = at_the_instance_picker();
    app.set_status("Could not list instances: timed out");
    app.input = "bastion".to_string();
    press(&mut app, KeyCode::Enter);
    assert!(app.status.is_some());

    // The list's own error goes
    let mut app = at_the_instance_picker();
    app.set_error("Could not list instances: timed out");
    app.input = "bastion".to_string();
    press(&mut app, KeyCode::Enter);
    assert!(app.status.is_none());
    assert!(!app.status_error);
}
