pub mod app;
pub mod config_edit;
pub mod demo;
pub mod ops;
pub mod theme;
pub mod ui;

use anyhow::Result;
use std::collections::HashSet;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub use app::{App, Op, OpResult, TunnelEntry, TunnelKind};

use crate::config::load_config;
use crate::lifecycle;
use crate::probe::HealthStatus;

const WATCHDOG_OFFER: &str =
    "notifications need the watchdog when the TUI is closed: gtunnel watch install";

// Never over something the user is already reading, and never while
// notifications are off: a watchdog would be installed to deliver nothing
fn watchdog_offer_due(installed: bool, status_is_free: bool, notifications_on: bool) -> bool {
    !installed && status_is_free && notifications_on
}

const TICK: Duration = Duration::from_millis(120);

// One health round's verdicts, and what the TUI's notifications may count of
// them. The verdicts are always shown; only the count is gated, by the same
// rules the watchdog judges with.
pub(super) struct HealthRound {
    results: Vec<(String, HealthStatus)>,
    // False when the round said more about this machine's network than about
    // any tunnel: unreachable, or most tunnels failing together
    judged: bool,
    // Tunnels whose failed probe fell inside gcloud's own reconnect streak
    uncounted: Vec<String>,
}

impl From<Vec<(String, HealthStatus)>> for HealthRound {
    fn from(results: Vec<(String, HealthStatus)>) -> Self {
        HealthRound {
            results,
            judged: true,
            uncounted: Vec::new(),
        }
    }
}

/// A round's verdicts with the watchdog's guards applied. The network is only
/// asked when something failed, and a log only read for a tunnel that failed,
/// so a healthy round costs what it did before.
async fn gate_round(
    probed: Vec<(String, crate::state::PersistentTunnel, HealthStatus)>,
) -> HealthRound {
    let settings = crate::settings::current();
    let now = std::time::SystemTime::now();
    gate_round_with(
        probed,
        settings.watch_partial_outage,
        settings.watch_reconnect_grace,
        || crate::probe::network_reachable(crate::probe::GATE_TIMEOUT),
        |tunnel| {
            tunnel
                .log_path()
                .is_ok_and(|log| crate::outage::reconnecting_since(&log, now).is_some())
        },
    )
    .await
}

/// `gate_round` with the network and gcloud's log as parameters, so a test
/// can answer both.
async fn gate_round_with<N>(
    probed: Vec<(String, crate::state::PersistentTunnel, HealthStatus)>,
    partial_outage: bool,
    reconnect_grace: bool,
    network: impl FnOnce() -> N,
    reconnecting: impl Fn(&crate::state::PersistentTunnel) -> bool,
) -> HealthRound
where
    N: std::future::Future<Output = bool>,
{
    let total = probed
        .iter()
        .filter(|(_, _, h)| matches!(h, HealthStatus::Healthy | HealthStatus::Unhealthy))
        .count();
    let failed = probed
        .iter()
        .filter(|(_, _, h)| matches!(h, HealthStatus::Unhealthy))
        .count();
    let network_up = failed == 0 || network().await;
    let uncounted = probed
        .iter()
        .filter(|(_, _, h)| reconnect_grace && matches!(h, HealthStatus::Unhealthy))
        .filter(|(_, tunnel, _)| reconnecting(tunnel))
        .map(|(name, _, _)| name.clone())
        .collect();
    HealthRound {
        results: probed.into_iter().map(|(name, _, h)| (name, h)).collect(),
        judged: round_judged(failed, total, network_up, partial_outage),
        uncounted,
    }
}

/// Whether a round's failures say anything about the tunnels. The order is
/// the watchdog's: nothing failed needs no excuse, an unreachable network
/// excuses every failure, and so does a partial outage when it is turned on.
fn round_judged(failed: usize, total: usize, network_up: bool, partial_outage: bool) -> bool {
    if failed == 0 {
        return true;
    }
    network_up && !(partial_outage && crate::outage::mostly_failed(failed, total))
}

/// The run of failed probes after one more verdict. Only a failed probe
/// moves it: credentials and crash loops are read from the log, not guessed
/// from one connection, and are announced without waiting.
fn next_failures(run: u32, health: HealthStatus, judged: bool, counted: bool) -> u32 {
    match health {
        HealthStatus::Healthy => 0,
        HealthStatus::Unhealthy if judged && counted => run.saturating_add(1),
        _ => run,
    }
}

// What the event loop reacts to; everything slow arrives as a message
enum Msg {
    Key(crossterm::event::KeyEvent),
    // Only the wheel is sent on: a move or a click has no meaning here, and
    // terminals report every motion while capture is on
    Mouse(crossterm::event::MouseEvent),
    Instances(Vec<app::InstanceChoice>),
    InstancesFailed(String),
    // The leading string is the account the list was fetched for
    Projects(String, Vec<app::ProjectChoice>),
    ProjectsFailed(String, String),
    Configurations(Vec<app::ConfigurationChoice>),
    ConfigurationsFailed(String),
    // The account and the project the zones were fetched for
    Zones(String, String, Vec<String>),
    ZonesFailed(String, String, String),
    Tick,
    // The leading string is the account the round was fetched for, and the
    // number is the generation it was begun under; a result for another
    // account, or whose generation is no longer the poller's current one, is
    // dropped. Names repeat across accounts, so a verdict that landed on the
    // wrong account would be applied to the same-named row without a sign
    Entries(String, u64, Vec<TunnelEntry>, HashSet<u16>),
    EntriesFailed(u64, String),
    Metrics(String, u64, Vec<(String, crate::probe::TunnelMetrics)>),
    // One reading of every local port's established connections, far more
    // often than a metrics round, so a request shorter than a round is seen
    Samples(std::collections::HashMap<u16, u64>),
    Health(String, u64, HealthRound),
    // Whether the watchdog is installed, asked once per session
    Watchdog(bool),
    Logs(String, Vec<String>),
    OpDone(OpTag, OpResult),
}

// A seam of its own so the failure path is testable: an `if let Ok` here once
// dropped the error and left an unreadable account looking merely empty
fn instances_msg(result: Result<Vec<app::InstanceChoice>>) -> Msg {
    match result {
        Ok(instances) => Msg::Instances(instances),
        Err(e) => Msg::InstancesFailed(format!("{e:#}")),
    }
}

// Same seam as `instances_msg`, and the account rides along so a slow list
// cannot land in a dialog opened for another one
fn projects_msg(account: &str, result: Result<Vec<app::ProjectChoice>>) -> Msg {
    match result {
        Ok(projects) => Msg::Projects(account.to_string(), projects),
        Err(e) => Msg::ProjectsFailed(account.to_string(), format!("{e:#}")),
    }
}

// Same seam as `instances_msg`
fn configurations_msg(result: Result<Vec<app::ConfigurationChoice>>) -> Msg {
    match result {
        Ok(list) => Msg::Configurations(list),
        Err(e) => Msg::ConfigurationsFailed(format!("{e:#}")),
    }
}

// Same seam as `projects_msg`, and the project rides along too: it is the one
// the dialog chose, which a step back can change before the list lands
fn zones_msg(account: &str, project: &str, result: Result<Vec<String>>) -> Msg {
    let (account, project) = (account.to_string(), project.to_string());
    match result {
        Ok(zones) => Msg::Zones(account, project, zones),
        Err(e) => Msg::ZonesFailed(account, project, format!("{e:#}")),
    }
}

pub async fn run_tui(initial_account: Option<&str>) -> Result<()> {
    let config = load_config()?;
    let account = config.get_account(initial_account)?.name.clone();

    let mut app = App::new(&account);
    app.reload_config(&config);
    app.zones = config
        .accounts
        .iter()
        .map(|a| (a.name.clone(), a.default_zone.clone()))
        .collect();
    app.default_zone = app.zones.get(&account).cloned().unwrap_or_default();

    let (tx, mut rx) = mpsc::unbounded_channel::<Msg>();
    spawn_input(tx.clone(), app.input_gate.clone());
    spawn_ticker(tx.clone());

    // Once, before the screen exists: the check runs detached and writes the
    // cache, so what is shown is what an earlier run already learned
    crate::update::spawn_check_if_due();
    app.update = crate::update::available_update();
    app.update_check_failed = crate::update::last_check_failed();

    // Once per session, off the event loop: the TUI only notifies while it is
    // open and no watchdog is running, so someone without one is told how to
    // get notifications that survive closing it. It never installs one unasked
    {
        let tx = tx.clone();
        tokio::spawn(async move {
            let _ = tx.send(Msg::Watchdog(crate::daemon::watchdog_installed().await));
        });
    }

    // The first health check is due now, not after the first tick
    let mut timers = Timers::due();
    schedule(&mut app, &mut timers, &tx);

    let mut terminal = enter_terminal();
    // From here a notification can be shown by the terminal itself, if the
    // person asked for that: the loop writes it between two frames
    crate::notify::open_terminal();
    let result = event_loop(&mut terminal, &mut app, &tx, &mut rx).await;
    crate::notify::close_terminal();
    leave_terminal();
    result
}

/// Writes what the terminal was asked to show, after a frame has been drawn
/// and flushed, so it cannot land inside one. Nothing is queued unless
/// `notifications.backend` is `terminal`.
fn show_terminal_notifications() {
    use std::io::Write;
    let queued = crate::notify::take_terminal_output();
    if queued.is_empty() {
        return;
    }
    let mut out = std::io::stdout();
    for bytes in queued {
        let _ = out.write_all(&bytes);
    }
    let _ = out.flush();
}

/// Asks the terminal for button reports and nothing else: the wheel arrives as
/// a button press, so `?1000h` with SGR encoding (`?1006h`) is all it takes.
///
/// crossterm's `EnableMouseCapture` also asks for any-motion tracking
/// (`?1003h`), which sends a report for every move. A steady stream makes a
/// report split across two reads likely, and crossterm parses the lone ESC of
/// a split report as the Esc key and the rest as typed characters.
///
/// Unix only, like the rest of the crate: `Command` wants `execute_winapi`
/// on Windows, and gtunnel drives launchd and gcloud subprocesses there is no
/// Windows port of.
pub struct EnableWheel;

/// The matching release, in the reverse order of `EnableWheel`.
pub struct DisableWheel;

impl crossterm::Command for EnableWheel {
    fn write_ansi(&self, f: &mut impl std::fmt::Write) -> std::fmt::Result {
        f.write_str("\x1b[?1000h\x1b[?1006h")
    }
}

impl crossterm::Command for DisableWheel {
    fn write_ansi(&self, f: &mut impl std::fmt::Write) -> std::fmt::Result {
        f.write_str("\x1b[?1006l\x1b[?1000l")
    }
}

/// Takes the terminal: raw mode, the alternate screen, and the mouse.
///
/// Capture is on so the wheel can scroll a pane, which has a cost the keymap
/// page states: the terminal stops selecting text on a plain drag, and Shift
/// brings that back. It is released in `leave_terminal`, on the panic path
/// below, and by every hand-off to another program, because a shell left
/// printing escape codes for every mouse move is worse than a missing wheel.
pub fn enter_terminal() -> ratatui::DefaultTerminal {
    let terminal = ratatui::init();
    let _ = crossterm::execute!(std::io::stdout(), EnableWheel);
    // `init` hooks panics to restore the screen but knows nothing of the
    // mouse. This hook runs first and then hands on to that one, so the order
    // on a panic is: mouse off, screen restored, message printed.
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = crossterm::execute!(std::io::stdout(), DisableWheel);
        previous(info);
    }));
    terminal
}

/// Gives the terminal back as it was found. The mouse goes first, so no event
/// reaches a shell that has not asked for it.
pub fn leave_terminal() {
    let _ = crossterm::execute!(std::io::stdout(), DisableWheel);
    ratatui::restore();
}

pub async fn run_demo() -> Result<()> {
    let mut app = App::new_demo();
    let (tx, mut rx) = mpsc::unbounded_channel::<Msg>();
    spawn_input(tx.clone(), app.input_gate.clone());
    spawn_ticker(tx.clone());

    let mut terminal = enter_terminal();
    let result = demo_loop(&mut terminal, &mut app, &mut rx).await;
    leave_terminal();
    result
}

// The demo draws and reacts to keys, but never schedules work. Its Logs pane is
// the one exception: it follows the selection and gains lines on a tick, as the
// real pane does, because an empty pane says nothing about what it is for
async fn demo_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    rx: &mut mpsc::UnboundedReceiver<Msg>,
) -> Result<()> {
    let mut stop = Stop::new()?;
    terminal.draw(|f| ui::render(f, app))?;
    while let Some(msg) = next_message(rx, &mut stop).await {
        match msg {
            Msg::Key(key) => {
                if let Some(op) = app.handle_key(key) {
                    app.land_demo_op(&op);
                    app.apply(OpResult {
                        message: format!("demo: {op:?} does nothing here"),
                        ok: true,
                        zone_needed: None,
                        reload: false,
                        from_create: matches!(op, Op::Create(_)),
                        from_account: false,
                        name: None,
                        account: app.account.clone(),
                    });
                    // No runtime sits behind the demo, so no round will come
                    // to end the pending state the key put on the row
                    app.pending_ops.clear();
                    for entry in &mut app.entries {
                        entry.pending = None;
                    }
                }
                app.answer_demo_lists();
                if app.should_quit {
                    break;
                }
            }
            Msg::Mouse(mouse) => app.handle_mouse(mouse),
            Msg::Tick => {
                app.force_refresh = false;
                // A list being waited on draws a spinner frame too, so it must advance
                if app.spinner.is_running() || app.list_loading.is_some() {
                    app.spinner.tick();
                }
                app.tick_demo_logs();
            }
            _ => {}
        }
        // After every message, as the real loop does after each pass, so a move
        // of the selection and a `;` both land on the right row's log
        app.sync_demo_logs();
        terminal.draw(|f| ui::render(f, app))?;
    }
    Ok(())
}

fn spawn_input(tx: mpsc::UnboundedSender<Msg>, gate: std::sync::Arc<app::InputGate>) {
    gate.mark_live();
    // Terminal reads block, so they live on their own thread
    std::thread::spawn(move || loop {
        // An editor owns the keyboard while the gate is up, and a poll here
        // would read its keystrokes
        if gate.hold() {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        if crossterm::event::poll(Duration::from_millis(200)).unwrap_or(false) {
            match crossterm::event::read() {
                Ok(crossterm::event::Event::Key(key))
                    if key.kind == crossterm::event::KeyEventKind::Press =>
                {
                    if tx.send(Msg::Key(key)).is_err() {
                        return;
                    }
                }
                Ok(crossterm::event::Event::Mouse(mouse))
                    if matches!(
                        mouse.kind,
                        crossterm::event::MouseEventKind::ScrollUp
                            | crossterm::event::MouseEventKind::ScrollDown
                    ) =>
                {
                    if tx.send(Msg::Mouse(mouse)).is_err() {
                        return;
                    }
                }
                Ok(_) => {}
                Err(_) => return,
            }
        }
    });
}

fn spawn_ticker(tx: mpsc::UnboundedSender<Msg>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(TICK);
        // After a suspend or a stalled loop, the default replays every missed
        // tick back to back: a burst of schedule passes that did no new work
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if tx.send(Msg::Tick).is_err() {
                return;
            }
        }
    });
}

/// One slow poll: at most one round in flight, and a result is applied only
/// if it belongs to the round the poller last began.
///
/// Without the flight guard a round that takes longer than its period (a
/// `gcloud` call waiting on a login, a wedged `launchctl`) is started again on
/// every tick, and the subprocesses pile up. Without the generation, a round
/// begun for the previous account lands in the new account's list.
struct Poller {
    last: Instant,
    in_flight: bool,
    generation: u64,
}

impl Poller {
    // Due at once, so the first frame is not empty
    fn due_now() -> Self {
        Self {
            last: Instant::now() - Duration::from_secs(3600),
            in_flight: false,
            generation: 0,
        }
    }

    fn due(&self, every: Duration) -> bool {
        !self.in_flight && self.last.elapsed() >= every
    }

    fn begin(&mut self) -> u64 {
        self.in_flight = true;
        self.last = Instant::now();
        self.generation += 1;
        self.generation
    }

    /// Whether `generation` is the current round. Only that round frees the
    /// flight slot: an older one finishing must not free a newer round's.
    fn finish(&mut self, generation: u64) -> bool {
        let current = generation == self.generation;
        if current {
            self.in_flight = false;
        }
        current
    }

    /// Drop whatever is in flight: its result will no longer be accepted, and
    /// the next round may start at once.
    fn invalidate(&mut self) {
        self.generation += 1;
        self.in_flight = false;
    }

    // Make the next round due without disturbing one already running
    fn force(&mut self) {
        self.last = Instant::now() - Duration::from_secs(3600);
    }
}

struct Timers {
    entries: Poller,
    metrics: Poller,
    sample: Instant,
    health: Poller,
    lb: Instant,
    // The names the metrics round in flight was meant to measure
    metrics_targets: Vec<String>,
}

impl Timers {
    // Every timer starts due, so the first frame is not empty
    fn due() -> Self {
        let past = Instant::now() - Duration::from_secs(3600);
        Self {
            entries: Poller::due_now(),
            metrics: Poller::due_now(),
            sample: past,
            health: Poller::due_now(),
            lb: past,
            metrics_targets: Vec::new(),
        }
    }

    // Not `*self = Self::due()`: that would restart the generations, and a
    // result still in flight could then match the number of a new round
    fn force(&mut self) {
        let past = Instant::now() - Duration::from_secs(3600);
        self.entries.force();
        self.metrics.force();
        self.sample = past;
        self.health.force();
        self.lb = past;
    }

    // What an account change does to every round begun for the old account
    fn account_changed(&mut self) {
        self.entries.invalidate();
        self.metrics.invalidate();
        self.health.invalidate();
    }
}

async fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    tx: &mpsc::UnboundedSender<Msg>,
    rx: &mut mpsc::UnboundedReceiver<Msg>,
) -> Result<()> {
    let mut timers = Timers::due();
    let mut logs_for: Option<String> = None;
    // Asked once: a TUI that was not asked to take notifications from the
    // watchdog does nothing for them on a tick
    let hand_off = crate::notify::terminal_handoff_wanted();
    // Every op the keys have started. Kept, and not dropped as a handle, so
    // that a quit can wait for them: dropping the runtime cancels a task at
    // its next await, which is between two steps of a delete or a move
    let mut running: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();

    let mut stop = Stop::new()?;
    terminal.draw(|f| ui::render(f, app))?;

    while let Some(msg) = next_message(rx, &mut stop).await {
        match msg {
            Msg::Mouse(mouse) => app.handle_mouse(mouse),
            Msg::Key(key) => {
                if let Some(op) = app.handle_key(key) {
                    let account = app.account.clone();
                    // The tag rides with the result, which forgets the count
                    // when the op is done rather than here: a metrics tick
                    // landing mid-op would put the count back
                    let tag = op_tag(&account, &op);
                    app.op_started(tag.label.clone());
                    let tx = tx.clone();
                    running.spawn(async move {
                        let result = ops::execute(&account, op).await;
                        let _ = tx.send(Msg::OpDone(tag, result));
                    });
                }
                if app.take_account_switched() {
                    timers.account_changed();
                }
                if app.should_quit {
                    break;
                }
                if app.clear_screen {
                    app.clear_screen = false;
                    terminal.clear()?;
                }
                if app.suspend {
                    app.suspend = false;
                    suspend(terminal)?;
                    timers.force();
                }
            }
            Msg::Tick => {
                // Says the TUI is here and shows what the watchdog left for it
                if hand_off {
                    crate::notify::terminal_tick();
                }
                // A task that ended without its result, a panic in an op,
                // would otherwise be waited on for the whole bound
                while running.try_join_next().is_some() {}
                if running.is_empty() {
                    app.running_ops.clear();
                }
                if app.quit_ready() || app.quit_overdue() {
                    break;
                }
                // A list being waited on draws a spinner frame too, so it must advance
                if app.spinner.is_running() || app.list_loading.is_some() {
                    app.spinner.tick();
                }
                if app.force_refresh {
                    app.force_refresh = false;
                    timers.force();
                    logs_for = None;
                }
                if app.take_follow_up() {
                    timers.entries.force();
                }
                if app.want_instances {
                    app.want_instances = false;
                    let account = app.account.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let _ = tx.send(instances_msg(ops::load_instances(&account).await));
                    });
                }
                if app.want_configurations {
                    app.want_configurations = false;
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let _ = tx.send(configurations_msg(ops::load_configurations().await));
                    });
                }
                if app.want_zones {
                    app.want_zones = false;
                    let account = app.account_draft.name.clone();
                    let project = app.account_draft.project.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result = ops::load_zones(&account, &project).await;
                        let _ = tx.send(zones_msg(&account, &project, result));
                    });
                }
                if app.want_projects {
                    app.want_projects = false;
                    let account = app.account_draft.name.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result = ops::load_projects(&account).await;
                        let _ = tx.send(projects_msg(&account, result));
                    });
                }
                schedule(app, &mut timers, tx);
                // The logs panel follows the selection, so it reloads with it
                let selected = app.selected_entry().map(|e| e.tunnel.clone());
                if let Some(tunnel) = selected
                    && (logs_for.as_deref() != Some(tunnel.name.as_str())
                        || timers_logs_due(&timers))
                {
                    logs_for = Some(tunnel.name.clone());
                    let tx = tx.clone();
                    tokio::task::spawn_blocking(move || {
                        let lines = ops::read_logs(&tunnel, ui::LOG_LINES);
                        let _ = tx.send(Msg::Logs(tunnel.name.clone(), lines));
                    });
                }
            }
            msg @ (Msg::Entries(..)
            | Msg::EntriesFailed(..)
            | Msg::Metrics(..)
            | Msg::Health(..)) => apply_polled(app, &mut timers, msg),
            Msg::Samples(samples) => app.record_samples(samples),
            Msg::Watchdog(installed) => {
                app.watchdog_installed = Some(installed);
                if installed {
                    // The offer asked for this; it no longer applies
                    app.withdraw_offer();
                }
                if watchdog_offer_due(installed, app.status.is_none(), app.notifications_on) {
                    app.set_offer(WATCHDOG_OFFER);
                }
            }
            Msg::Logs(name, lines) => {
                if app.selected_entry().map(|e| e.name().to_string()) == Some(name) {
                    app.set_logs(lines);
                }
            }
            Msg::Instances(instances) => app.instances_arrived(instances),
            Msg::InstancesFailed(reason) => app.instances_failed(&reason),
            Msg::Projects(account, projects) => app.projects_arrived(&account, projects),
            Msg::ProjectsFailed(account, reason) => app.projects_failed(&account, &reason),
            Msg::Configurations(list) => app.configurations_arrived(list),
            Msg::ConfigurationsFailed(reason) => app.configurations_failed(&reason),
            Msg::Zones(account, project, zones) => app.zones_arrived(&account, &project, zones),
            Msg::ZonesFailed(account, project, reason) => {
                app.zones_failed(&account, &project, &reason)
            }
            Msg::OpDone(tag, result) => {
                app.op_finished(&tag.label);
                // Rounds begun for the previous account must not land in the
                // new one's list
                if result.from_account {
                    timers.account_changed();
                }
                forget_for(app, &tag);
                // An account op wrote config.toml, so what the header, the
                // accounts page and the Add dialog hold is a copy of a file
                // that has moved on. Read before `apply`, which is what puts
                // the result on the page the reload may have reshaped.
                if result.from_account
                    && let Ok(config) = load_config()
                {
                    app.reload_config(&config);
                }
                // A round begun before the op describes the tunnel as it was,
                // so it is dropped and the next one is begun at once. The
                // generation is what makes the drop certain: `force` alone
                // would leave the old round free to land after the op.
                let acted_on_a_row = result.name.is_some();
                if acted_on_a_row {
                    timers.entries.invalidate();
                    timers.entries.force();
                }
                app.apply(result);
                // The ops that mark a row print nothing, and a full clear
                // after each one flashes the screen. The others run CLI
                // commands that write to this terminal.
                if !acted_on_a_row {
                    terminal.clear()?;
                }
                if app.quit_ready() {
                    break;
                }
            }
        }
        terminal.draw(|f| ui::render(f, app))?;
        show_terminal_notifications();
    }
    Ok(())
}

/// What an op's result needs to remember about the key press that began it.
/// Carried by the message and not kept in a slot of the loop, so two ops in
/// flight cannot overwrite each other's.
struct OpTag {
    label: String,
    // The tunnel whose last measurement the op made meaningless
    forgets: Option<(String, String)>,
}

fn op_tag(account: &str, op: &Op) -> OpTag {
    OpTag {
        label: op.label(),
        forgets: empties_the_log(op).map(|n| (account.to_string(), n.to_string())),
    }
}

// Only the account on screen has rows to forget
fn forget_for(app: &mut App, tag: &OpTag) {
    if let Some((account, name)) = &tag.forgets
        && *account == app.account
    {
        app.forget_metrics(name);
    }
}

fn timers_logs_due(timers: &Timers) -> bool {
    timers.metrics.last.elapsed() < Duration::from_millis(200)
}

// The result of a poller round, applied only when it is the round the poller
// last began. A round invalidated by an account switch, or overtaken by a
// newer one, is dropped whole.
fn apply_polled(app: &mut App, timers: &mut Timers, msg: Msg) {
    match msg {
        Msg::Entries(account, generation, entries, used_ports) => {
            if timers.entries.finish(generation) && account == app.account {
                app.replace_entries(entries, used_ports);
                // A tunnel that went from running to dead shows up here, and
                // no health round will ever say so: it is not probed
                announce_round(app);
            }
        }
        Msg::EntriesFailed(generation, error) => {
            if timers.entries.finish(generation) {
                app.load_failed(&error);
            }
        }
        Msg::Metrics(account, generation, metrics) => {
            // The slot is freed either way; whose numbers these are decides
            // only whether they are applied
            if !timers.metrics.finish(generation) || account != app.account {
                return;
            }
            // When the round began: its probes were taken from then on
            let began = timers.metrics.last;
            // Whoever the round was meant to measure and came back without a
            // verdict is owed a health probe; the others had theirs from it.
            // The round's own targets, not today's rows: one that appeared
            // since has not been asked yet.
            for entry in app.entries.iter_mut() {
                let owed = timers.metrics_targets.iter().any(|n| n == entry.name())
                    && !metrics
                        .iter()
                        .any(|(n, m)| n == entry.name() && m.health.is_some());
                entry.needs_health_probe = owed;
            }
            for (name, mut m) in metrics {
                if let Some(entry) = app.entries.iter_mut().find(|e| e.name() == name) {
                    // Microseconds: a fast hop is a real measurement, and
                    // whole milliseconds would record it as nothing
                    if let Some(d) = m.latency {
                        entry.history.record(d.as_micros() as u64);
                    }
                    entry.crash_looping = entry
                        .restart_watch
                        .observe(std::time::SystemTime::now(), m.restarts);
                    // The probe that timed the hop also says whether it
                    // answered; the health round skipped this tunnel for it
                    // Unless a round that began later already said otherwise:
                    // this one can outlast it, and its older answer would undo
                    // the newer one and announce a recovery that never was
                    if let Some(health) = m.health
                        && entry.health_at.is_none_or(|at| at <= began)
                    {
                        entry.health = settled_health(entry.crash_looping, health);
                        entry.health_at = Some(began);
                    }
                    // A round that did not probe has no latency of its own: the
                    // last measured one stays on screen, as the last verdict
                    // does, and the chart gets no sample it did not measure
                    if m.health.is_none() && m.latency.is_none() {
                        m.latency = entry.metrics.as_ref().and_then(|p| p.latency);
                    }
                    entry.metrics = Some(m);
                }
            }
            announce_round(app);
        }
        Msg::Health(account, generation, round) => {
            if !timers.health.finish(generation) || account != app.account {
                return;
            }
            let began = timers.health.last;
            for (name, health) in round.results {
                let Some(entry) = app.entries.iter_mut().find(|e| e.name() == name) else {
                    continue;
                };
                if entry.health_at.is_some_and(|at| at > began) {
                    continue;
                }
                entry.health_at = Some(began);
                let counted = !round.uncounted.contains(&name);
                entry.health_failures =
                    next_failures(entry.health_failures, health, round.judged, counted);
                entry.health = settled_health(entry.crash_looping, health);
            }
            announce_round(app);
        }
        _ => {}
    }
}

// A probe that passed or failed cannot say the service is restarting in a
// loop, and that is the more useful thing to tell the reader; expired
// credentials and the other verdicts are kept. One rule for both rounds that
// carry a verdict, or the same probe would read differently by who sent it.
fn settled_health(crash_looping: bool, probed: HealthStatus) -> HealthStatus {
    if crash_looping && matches!(probed, HealthStatus::Healthy | HealthStatus::Unhealthy) {
        HealthStatus::CrashLooping
    } else {
        probed
    }
}

// The ops that empty a tunnel's log: start and restart both reinstall the
// service, which truncates, and clear-log is the user asking for it. The
// count measured before one of these belongs to lines that are gone.
fn empties_the_log(op: &Op) -> Option<&str> {
    match op {
        Op::Start(name) | Op::Restart(name) | Op::ClearLog(name) => Some(name),
        _ => None,
    }
}

// What the TUI knows about notifications, in one place so a test can hand it
// a directory and a recorder in place of the real ones.
struct Observer<'a> {
    dir: &'a std::path::Path,
    notifier: &'a dyn crate::notify::Notifier,
    cfg: crate::config::NotifyConfig,
    // The watchdog notifies for every account, TUI open or not, so while it is
    // alive the TUI saying the same thing would be the double alert the ledger
    // exists to prevent
    watchdog_fresh: bool,
    // Failed probes in a row before a running tunnel is announced unhealthy:
    // the watchdog's `watch_degraded_after`, so both judge alike
    threshold: u32,
}

// A health round and a status change are the same question asked of one row:
// what state is it in now? The answer goes through the shared ledger, so what
// comes out is only what nobody has announced yet, for the account on screen,
// as one notification. A failed probe counts against the watchdog's threshold;
// a verdict read from the log (expired credentials, a crash loop) is final.
fn observe_lifecycle(obs: &Observer, account: &str, entries: &[TunnelEntry]) {
    if obs.watchdog_fresh {
        return;
    }
    let mut edges = Vec::new();
    for entry in entries {
        // Only rows gtunnel owns, and not one it is in the middle of changing:
        // a start in flight reads as stopped until the job is loaded
        if entry.kind != TunnelKind::Managed || entry.pending.is_some() {
            continue;
        }
        let healthy = match entry.health {
            HealthStatus::Healthy => Some(true),
            HealthStatus::Unhealthy
            | HealthStatus::AuthExpired
            | HealthStatus::CredentialsRefused
            | HealthStatus::CrashLooping => Some(false),
            HealthStatus::Unknown | HealthStatus::Checking => None,
        };
        // Only read when the row is failing: a failed probe has its run, and
        // a verdict read from the log is already past the threshold
        let failures = if matches!(entry.health, HealthStatus::Unhealthy) {
            entry.health_failures
        } else {
            obs.threshold
        };
        let Some(to) = lifecycle::observe(entry.status, healthy, failures, obs.threshold) else {
            continue;
        };
        edges.extend(
            lifecycle::transition_in(
                obs.dir,
                account,
                entry.name(),
                to,
                lifecycle::Cause::Observed,
            )
            .ok()
            .flatten(),
        );
    }
    lifecycle::announce_with(obs.notifier, &edges, &obs.cfg);
}

#[cfg(not(test))]
fn announce_round(app: &App) {
    let Ok(dir) = crate::config::config_dir() else {
        return;
    };
    let cfg = load_config().map(|c| c.notifications).unwrap_or_default();
    observe_lifecycle(
        &Observer {
            dir: &dir,
            notifier: &crate::notify::Desktop,
            cfg,
            watchdog_fresh: crate::lifecycle::watchdog_is_fresh(),
            threshold: crate::settings::current().watch_degraded_after,
        },
        &app.account,
        &app.entries,
    );
}

// Under test there is no config directory of its own and no desktop to
// notify; `observe_lifecycle` is what is tested, with both supplied
#[cfg(test)]
fn announce_round(_: &App) {}

fn schedule(app: &mut App, timers: &mut Timers, tx: &mpsc::UnboundedSender<Msg>) {
    let account = app.account.clone();

    if timers.entries.due(app::DISCOVERY_EVERY) {
        let generation = timers.entries.begin();
        // One small file read, so a check that finishes while the TUI is open
        // shows up within a round
        app.update = crate::update::available_update();
        app.update_check_failed = crate::update::last_check_failed();
        let tx = tx.clone();
        let account = account.clone();
        spawn_round(
            tx,
            Msg::EntriesFailed(generation, "the discovery round failed".to_string()),
            async move {
                match ops::load_entries(&account).await {
                    Ok((entries, used_ports)) => {
                        Msg::Entries(account, generation, entries, used_ports)
                    }
                    Err(e) => Msg::EntriesFailed(generation, format!("{e:#}")),
                }
            },
        );
    }

    // Blocking: `lsof` is a process, and it runs ten times per metrics round
    if timers.sample.elapsed() >= app::SAMPLE_EVERY && ports_worth_sampling(app) {
        timers.sample = Instant::now();
        let tx = tx.clone();
        tokio::task::spawn_blocking(move || {
            let _ = tx.send(Msg::Samples(crate::probe::established_by_port()));
        });
    }

    let polls = plan_probes(app, timers);
    if let Some(round) = polls.metrics {
        let tx = tx.clone();
        let generation = round.generation;
        let account = account.clone();
        spawn_round(
            tx,
            Msg::Metrics(account.clone(), generation, Vec::new()),
            async move {
                let include_lb = round.include_lb;
                let peaks = std::sync::Arc::new(round.peaks);
                let targets = round
                    .targets
                    .into_iter()
                    .map(|t| (t.tunnel.name.clone(), t));
                let out = collect_round(targets, move |target| {
                    let peaks = peaks.clone();
                    async move { ops::collect(&target, include_lb, Some(&peaks)).await }
                })
                .await;
                Msg::Metrics(account, generation, out)
            },
        );
    }

    let targets = polls.health;
    if !targets.is_empty() {
        let generation = timers.health.begin();
        let tx = tx.clone();
        spawn_round(
            tx,
            Msg::Health(account.clone(), generation, Vec::new().into()),
            async move {
                let probes = targets.into_iter().map(|(name, tunnel)| async move {
                    let health = ops::probe_health(&tunnel).await;
                    (name, tunnel, health)
                });
                let probed = futures_join(probes).await;
                Msg::Health(account, generation, gate_round(probed).await)
            },
        );
    }
}

/// Runs one poller round and always reports back.
///
/// The flight guard is cleared only when the round's message lands, so a round
/// that dies without sending one would hold its slot for good and freeze every
/// row it feeds. The round runs as an inner task: a panic comes back as a
/// `JoinError` here and `empty` is sent in its place. `empty` is the round's
/// own "nothing to report" message, which `apply_polled` already treats as
/// rows keeping their last values: it releases the guard and touches nothing
/// else. This covers unwinding builds only (test and debug): the release
/// profile is `panic = "abort"`, so a panic there ends the process before the
/// `JoinError` can exist.
fn spawn_round<F>(tx: mpsc::UnboundedSender<Msg>, empty: Msg, round: F)
where
    F: std::future::Future<Output = Msg> + Send + 'static,
{
    tokio::spawn(async move {
        let msg = tokio::spawn(round).await.unwrap_or(empty);
        let _ = tx.send(msg);
    });
}

// The probing one tick starts, decided before any of it runs
struct Probes {
    metrics: Option<MetricsRound>,
    health: Vec<(String, crate::state::PersistentTunnel)>,
}

/// Which rounds start this tick, and for whom.
///
/// A probe costs one IAP connection to the instance, and the metrics probe already
/// carries a verdict (`TunnelMetrics::health`), so a tunnel the metrics round
/// starts this tick is left out of the health round instead of being asked
/// twice. Everything the metrics round does not cover keeps the health probe on
/// its own clock: a tunnel with no local port of its own, a stopped one is not
/// probed at all, and a metrics round still in flight leaves every tunnel to
/// the health round rather than leaving the rows without a verdict.
fn plan_probes(app: &mut App, timers: &mut Timers) -> Probes {
    let metrics = metrics_round(app, timers);
    if let Some(round) = &metrics {
        // Only a target this round probes can come back owing a verdict
        timers.metrics_targets = round
            .targets
            .iter()
            .filter(|t| t.probe)
            .map(|t| t.tunnel.name.clone())
            .collect();
        // The two clocks share a tick, so the tunnels the metrics round covers
        // are left out of the health round on every period and the ones it
        // does not cover are still probed. A health round already out keeps
        // its slot, and its begin instant is what its verdicts are dated by.
        if !timers.health.in_flight {
            timers.health.force();
        }
    }
    let mut health = health_round(app, timers);
    if let Some(round) = &metrics {
        let covered: std::collections::HashSet<&str> = round
            .targets
            .iter()
            .map(|t| t.tunnel.name.as_str())
            .collect();
        let owed: std::collections::HashSet<&str> = app
            .entries
            .iter()
            .filter(|e| e.needs_health_probe)
            .map(|e| e.name())
            .collect();
        health.retain(|(name, _)| !covered.contains(name.as_str()) || owed.contains(name.as_str()));
    }
    Probes { metrics, health }
}

// Whether any port on screen can have clients at all. The sampler runs ten
// times per metrics round, and a screen of stopped tunnels, or of public ones
// that have no local port, is no reason to spawn `lsof` twice a second.
fn ports_worth_sampling(app: &App) -> bool {
    app.entries.iter().any(|e| {
        e.status == crate::state::TunnelStatus::Running
            && matches!(
                e.tunnel.spec,
                crate::state::TunnelSpec::Access { local_port, .. } if local_port != 0
            )
    })
}

// What one metrics round measures, and the sampler window it reports
struct MetricsRound {
    generation: u64,
    targets: Vec<ops::MetricTarget>,
    include_lb: bool,
    peaks: std::collections::HashMap<u16, u64>,
}

/// The round due now, or `None` when the clock has not come round yet.
///
/// Taking the peaks is what ends the sampler's window: `active` is the most
/// clients seen since the last round, so a round that left them in place would
/// report the same burst every five seconds until a larger one replaced it.
fn metrics_round(app: &mut App, timers: &mut Timers) -> Option<MetricsRound> {
    if !timers.metrics.due(app::METRICS_EVERY) {
        return None;
    }
    // Entries arrive asynchronously, so the first tick finds none. A round
    // begun on nothing would spend the clock, and the round the list needs
    // once it lands would then come round a period later than the health one,
    // for good: the two would never share a tick and every tunnel would be
    // probed twice per period.
    let selected = app.selected_entry().map(|e| e.name().to_string());
    let targets = ops::metric_targets(&app.entries, selected.as_deref(), Instant::now());
    if targets.is_empty() {
        return None;
    }
    let generation = timers.metrics.begin();
    let include_lb = timers.lb.elapsed() >= app::LB_EVERY;
    if include_lb {
        timers.lb = Instant::now();
    }
    Some(MetricsRound {
        generation,
        targets,
        include_lb,
        peaks: app.take_peaks(),
    })
}

/// The tunnels to probe this round, empty when the round is not due or has
/// nothing to probe.
///
/// The clock is spent only when there is something to spend it on. Every timer
/// starts due, but entries arrive asynchronously, so the first tick sees an
/// empty list; resetting the timer there bought a whole period of `?` for rows
/// that were about to appear. `health_stale` covers the same hole after `;`,
/// which clears the list, and after a tunnel is added under a new name.
///
/// A row still waiting for its first verdict is marked `Checking`, so `?` goes
/// back to meaning the probe had nothing to measure — a tunnel with no local
/// port of its own. A verdict already on screen stands until the next one
/// lands, rather than blinking back to `…` every round.
fn health_round(
    app: &mut App,
    timers: &mut Timers,
) -> Vec<(String, crate::state::PersistentTunnel)> {
    // A round already out keeps its slot; a stale row stays owed until it lands
    if timers.health.in_flight || (!timers.health.due(app::HEALTH_EVERY) && !app.health_stale) {
        return Vec::new();
    }
    let running = |e: &&mut TunnelEntry| e.status == crate::state::TunnelStatus::Running;
    // Every running tunnel whose probe is due is probed at once; one slow host
    // must not delay the rest. The same rule as the metrics round, or a probe
    // that round skipped would come back through this one
    let selected = app.selected_entry().map(|e| e.name().to_string());
    let now = Instant::now();
    let mut targets = Vec::new();
    for entry in app.entries.iter_mut().filter(running) {
        if !ops::probe_due(entry, selected.as_deref() == Some(entry.name()), now) {
            continue;
        }
        if entry.health == HealthStatus::Unknown {
            entry.health = HealthStatus::Checking;
        }
        targets.push((entry.name().to_string(), entry.tunnel.clone()));
    }
    // The debt is settled by looking, but the clock only moves when there was
    // something to probe: an account whose tunnels are all stopped must not
    // re-ask every tick, and a list that has not loaded yet must not lose its
    // turn.
    app.health_stale = false;
    if !targets.is_empty() {
        timers.health.last = Instant::now();
    }
    targets
}

/// One metrics round: every target measured at once, in target order, with a
/// target that yields nothing, or does not answer in time, left out.
///
/// The round is bounded, not as slow as its slowest tunnel. Measured one after
/// another, a stalled probe held back every other row; measured together but
/// unbounded, a `launchctl` or `lsof` that hung still did, for as long as it
/// took to give up, and `Msg::Metrics` is the only thing that moves the numbers.
async fn collect_round<T, R, F, Fut>(
    targets: impl IntoIterator<Item = (String, T)>,
    collect: F,
) -> Vec<(String, R)>
where
    F: Fn(T) -> Fut,
    Fut: std::future::Future<Output = Option<R>> + Send + 'static,
    R: Send + 'static,
{
    collect_round_within(targets, collect, app::METRICS_TARGET_BOUND).await
}

// The bound is a parameter so a test can use a few milliseconds of real time:
// tokio's paused clock needs the `test-util` feature, which the build does not
// otherwise carry.
async fn collect_round_within<T, R, F, Fut>(
    targets: impl IntoIterator<Item = (String, T)>,
    collect: F,
    bound: std::time::Duration,
) -> Vec<(String, R)>
where
    F: Fn(T) -> Fut,
    Fut: std::future::Future<Output = Option<R>> + Send + 'static,
    R: Send + 'static,
{
    let measured = targets.into_iter().map(|(name, target)| {
        let measuring = collect(target);
        async move {
            let measured = tokio::time::timeout(bound, measuring).await.ok()??;
            Some((name, measured))
        }
    });
    futures_join(measured).await.into_iter().flatten().collect()
}

// All probes in flight together, without pulling in a futures crate
async fn futures_join<F, T>(tasks: impl IntoIterator<Item = F>) -> Vec<T>
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let handles: Vec<_> = tasks.into_iter().map(tokio::spawn).collect();
    let mut out = Vec::new();
    for handle in handles {
        if let Ok(value) = handle.await {
            out.push(value);
        }
    }
    out
}

// SIGTERM and SIGHUP end the loop through its normal exit, because that exit
// is the only path that calls `ratatui::restore()`. The default action kills
// the process where it stands, with the terminal still raw on the alternate
// screen: `pkill gtunnel` and a closed terminal window both do that.
struct Stop {
    term: tokio::signal::unix::Signal,
    hup: tokio::signal::unix::Signal,
}

impl Stop {
    // Built before the screen is: a failure to register leaves the terminal
    // as it was found
    fn new() -> Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};
        Ok(Self {
            term: signal(SignalKind::terminate())?,
            hup: signal(SignalKind::hangup())?,
        })
    }

    async fn requested(&mut self) {
        tokio::select! {
            _ = self.term.recv() => {}
            _ = self.hup.recv() => {}
        }
    }
}

// The next message, or None when the loop is to end: the channel closed or a
// termination signal arrived
async fn next_message(rx: &mut mpsc::UnboundedReceiver<Msg>, stop: &mut Stop) -> Option<Msg> {
    tokio::select! {
        msg = rx.recv() => msg,
        () = stop.requested() => None,
    }
}

fn suspend(terminal: &mut ratatui::DefaultTerminal) -> Result<()> {
    leave_terminal();
    // SAFETY: raising SIGTSTP on our own process group is what Ctrl+Z does
    unsafe {
        libc::raise(libc::SIGTSTP);
    }
    *terminal = enter_terminal();
    terminal.clear()?;
    Ok(())
}

#[cfg(test)]
mod accounts_page_tests;
#[cfg(test)]
mod config_page_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod stop_tests {
    use super::*;

    const ALONE: &str = "GTUNNEL_TEST_SIGNAL_ALONE";
    const THIS_TEST: &str =
        "tui::stop_tests::a_termination_signal_ends_the_loop_instead_of_the_process";

    // Raised at the process, as `pkill gtunnel` and a closing terminal do. The
    // handler Stop installs is what keeps the default action from killing the
    // test run, so reaching the assertion is part of the proof.
    //
    // A signal reaches every handler in the process, and the supervisor tests
    // running beside this one read a SIGTERM as a stop and cut their child
    // short (#460). So the signal is raised in a copy of the test binary that
    // runs this test and nothing else.
    #[tokio::test]
    async fn a_termination_signal_ends_the_loop_instead_of_the_process() {
        if std::env::var_os(ALONE).is_none() {
            let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args(["--exact", THIS_TEST, "--test-threads=1"])
                .env(ALONE, "1")
                .output()
                .expect("run the test alone");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success(), "{stdout}");
            // A filter that matched nothing would pass with nothing proved
            assert!(stdout.contains("1 passed"), "{stdout}");
            return;
        }
        for signal in [libc::SIGTERM, libc::SIGHUP] {
            let (_tx, mut rx) = mpsc::unbounded_channel::<Msg>();
            let mut stop = Stop::new().expect("register");
            // SAFETY: raise(3) takes one integer and no pointer
            unsafe { libc::raise(signal) };
            let next = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                next_message(&mut rx, &mut stop),
            )
            .await
            .expect("the signal was noticed");
            assert!(next.is_none(), "signal {signal} ends the loop");
        }
    }

    #[tokio::test]
    async fn a_message_still_arrives_when_no_signal_does() {
        let (tx, mut rx) = mpsc::unbounded_channel::<Msg>();
        let mut stop = Stop::new().expect("register");
        tx.send(Msg::Tick).unwrap();
        assert!(matches!(
            next_message(&mut rx, &mut stop).await,
            Some(Msg::Tick)
        ));
    }
}
