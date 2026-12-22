#[cfg(target_os = "macos")]
use super::backend::osascript_body;
use super::backend::{chain, Step};
#[cfg(target_os = "linux")]
use super::check::bus_unseen_by_manager;
#[cfg(target_os = "macos")]
use super::check::check;
use super::dispatch::{spawn_chain, Chain, Pending};
#[cfg(target_os = "linux")]
use super::linux_bus;

#[cfg(target_os = "macos")]
#[test]
fn the_applescript_payload_escapes_quotes_and_backslashes() {
    let script = osascript_body("he said \"hi\"", "path C:\\tmp");
    assert!(script.contains("\\\"hi\\\""), "{script}");
    assert!(script.contains("C:\\\\tmp"), "{script}");
    assert!(script.starts_with("display notification"), "{script}");
}

#[test]
fn notify_returns_before_the_notifier_finishes() {
    let chain = vec![Step::new("sleep", &["1"])];
    let started = std::time::Instant::now();
    let handle = spawn_chain(chain);
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "the caller waited {:?} for the notifier",
        started.elapsed()
    );
    handle.join().unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn macos_tries_terminal_notifier_then_osascript() {
    let steps = chain("t", "b", true);
    assert_eq!(steps.len(), 2, "{steps:?}");
    assert_eq!(
        steps[0],
        Step::new("terminal-notifier", &["-title", "t", "-message", "b"])
    );
    assert_eq!(
        steps[1],
        Step::new("osascript", &["-e", &osascript_body("t", "b")])
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_speaks_the_bus_first_and_never_tries_the_macos_programs() {
    let steps = chain("t", "b", true);
    assert_eq!(
        steps,
        vec![
            Step::Bus {
                title: "t".into(),
                body: "b".into(),
                hints: linux_bus::Hints::default(),
                rich: None,
            },
            Step::new("notify-send", &["t", "b"]),
        ]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn the_bus_call_has_the_signature_the_specification_names() {
    use zbus::Type;
    assert_eq!(
        <linux_bus::NotifyArgs as Type>::SIGNATURE.to_string(),
        "(susssasa{sv}i)"
    );
    let (app, replaces, _, summary, body, _, _, timeout) =
        linux_bus::args("t", "b", &linux_bus::Hints::default(), "", 0);
    assert_eq!(
        (app, replaces, summary, body, timeout),
        ("gtunnel", 0, "t", "b", -1)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn the_bus_step_fails_fast_when_there_is_no_bus() {
    let started = std::time::Instant::now();
    let missing = zbus::connection::Builder::address("unix:path=/nonexistent/gtunnel-bus");
    let err = linux_bus::send_on(
        missing,
        "t",
        "b",
        &linux_bus::Hints::default(),
        &linux_bus::Look::default(),
        std::time::Duration::from_secs(2),
    )
    .unwrap_err();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "{err:#}"
    );
}

#[test]
fn flush_waits_for_a_chain_that_is_still_delivering() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("delivered");
    let script = format!("sleep 0.3; touch '{}'", marker.display());
    let pending = Pending::new();
    pending.track(spawn_chain(vec![Step::new("sh", &["-c", &script])]));
    assert!(!marker.exists(), "the chain had not run yet");
    pending.flush_within(std::time::Duration::from_secs(5));
    assert!(marker.exists(), "flush returned before the chain finished");
}

#[test]
fn flush_abandons_a_chain_that_outlives_the_bound() {
    let pending = Pending::new();
    pending.track(spawn_chain(vec![Step::new("sleep", &["3"])]));
    let started = std::time::Instant::now();
    pending.flush_within(std::time::Duration::from_millis(200));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "flush waited {:?} past its bound",
        started.elapsed()
    );
}

#[test]
fn flush_with_nothing_pending_returns_at_once() {
    let started = std::time::Instant::now();
    Pending::new().flush_within(std::time::Duration::from_secs(5));
    assert!(started.elapsed() < std::time::Duration::from_millis(100));
}

#[test]
fn a_finished_chain_is_not_kept() {
    let pending = Pending::new();
    let done = spawn_chain(vec![Step::new("true", &[])]);
    while !done.is_finished() {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    pending.track(done);
    pending.track(spawn_chain(vec![Step::new("true", &[])]));
    assert_eq!(pending.lock().running.len(), 1);
}

fn finished(chain: Chain) -> Option<String> {
    chain.join().unwrap()
}

#[test]
fn a_chain_that_delivers_reports_nothing() {
    let steps = vec![Step::new("false", &[]), Step::new("true", &[])];
    assert_eq!(finished(spawn_chain(steps)), None);
}

#[test]
fn a_chain_that_delivers_nothing_names_every_step_and_why() {
    let steps = vec![
        Step::new("gtunnel-no-such-notifier", &[]),
        Step::new("sh", &["-c", "echo 'no display' >&2; exit 3"]),
    ];
    let line = finished(spawn_chain(steps)).expect("a failure line");
    assert_eq!(
        line,
        "notification not delivered: gtunnel-no-such-notifier: not installed; \
         sh: exit status: 3: no display"
    );
}

#[test]
fn a_failing_program_with_nothing_on_stderr_says_only_its_status() {
    let line = finished(spawn_chain(vec![Step::new("false", &[])])).unwrap();
    assert_eq!(line, "notification not delivered: false: exit status: 1");
}

#[test]
fn flush_returns_the_failure_once_and_a_finished_chain_keeps_it() {
    let pending = Pending::new();
    let failed = spawn_chain(vec![Step::new("false", &[])]);
    while !failed.is_finished() {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    pending.track(failed);
    // Reaps the finished one: its failure must outlive it
    pending.track(spawn_chain(vec![Step::new("true", &[])]));
    let bound = std::time::Duration::from_secs(5);
    assert_eq!(
        pending.flush_within(bound).as_deref(),
        Some("notification not delivered: false: exit status: 1")
    );
    assert_eq!(pending.flush_within(bound), None, "said once");
}

#[cfg(target_os = "linux")]
#[test]
fn the_watchdog_sees_the_bus_the_shell_sees() {
    let at_runtime_dir = |p: &std::path::Path| p == std::path::Path::new("/run/user/1000/bus");
    let manager = "HOME=/home/you\nXDG_RUNTIME_DIR=/run/user/1000\n";
    // The standard socket, reached through the runtime directory
    assert_eq!(
        bus_unseen_by_manager(
            Some("unix:path=/run/user/1000/bus"),
            manager,
            at_runtime_dir
        ),
        None
    );
    // No address in the shell: zbus uses the runtime directory there too
    assert_eq!(bus_unseen_by_manager(None, manager, at_runtime_dir), None);
    // A bus launched by the X session, which systemd never heard of
    let launched = "unix:abstract=/tmp/dbus-XYZ,guid=1";
    assert_eq!(
        bus_unseen_by_manager(Some(launched), manager, at_runtime_dir),
        Some(launched)
    );
    // Imported into the manager: seen
    let imported = format!("{manager}DBUS_SESSION_BUS_ADDRESS={launched}\n");
    assert_eq!(
        bus_unseen_by_manager(Some(launched), &imported, at_runtime_dir),
        None
    );
    // No socket in the runtime directory and nothing imported
    assert_eq!(
        bus_unseen_by_manager(Some("unix:path=/run/user/1000/bus"), manager, |_| false),
        Some("unix:path=/run/user/1000/bus")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn the_service_check_fails_fast_when_there_is_no_bus() {
    let missing = zbus::connection::Builder::address("unix:path=/nonexistent/gtunnel-bus");
    assert!(linux_bus::has_service(missing, std::time::Duration::from_secs(2)).is_err());
}

#[cfg(target_os = "macos")]
#[test]
fn macos_can_notify() {
    assert_eq!(check(), Ok(()));
}

#[test]
fn severity_runs_from_least_to_most_serious() {
    use super::Severity::*;
    assert!(Info < Recovered && Recovered < Warning && Warning < Failure);
    assert_eq!([Recovered, Failure, Info].into_iter().max(), Some(Failure));
}

#[test]
fn a_notification_is_titled_for_the_program_and_grouped_only_when_asked() {
    use super::{Notification, Severity};
    let plain = Notification::new(Severity::Warning, "db is unhealthy");
    assert_eq!(plain.title(), "gtunnel");
    assert_eq!(plain.group, None);
    let about = plain.about("dev/db");
    assert_eq!(about.group.as_deref(), Some("dev/db"));
    assert_eq!(about.body, "db is unhealthy");
}

#[test]
fn every_severity_has_a_style_that_a_server_will_accept() {
    use super::{style, Severity::*};
    for severity in [Info, Recovered, Warning, Failure] {
        let s = style::of(severity);
        assert!(s.urgency <= 2, "{severity:?}: urgency is 0, 1 or 2");
        assert!(s.category.starts_with("network."), "{severity:?}");
        assert!(!s.glyph.is_empty() && !s.label.is_empty() && !s.sound.is_empty());
    }
    // Only a failure is critical, so only a failure outlasts its banner
    assert_eq!(style::of(Failure).urgency, 2);
    assert!([Info, Recovered, Warning]
        .into_iter()
        .all(|s| style::of(s).urgency < 2));
}

#[test]
fn the_title_leads_with_the_glyph_of_the_severity() {
    use super::{style, Severity};
    let s = style::of(Severity::Failure);
    assert_eq!(style::title(&s, "gtunnel"), format!("{} gtunnel", s.glyph));
}

#[test]
fn plain_is_the_chain_notifications_always_had() {
    use super::{steps_for, Notification, Options, Severity};
    for severity in [Severity::Info, Severity::Warning, Severity::Failure] {
        let n = Notification::new(severity, "db is unhealthy");
        assert_eq!(
            steps_for(&n, &Options::default()),
            chain("gtunnel", "db is unhealthy", true),
            "{severity:?}"
        );
    }
}

#[test]
fn rich_asks_the_same_notifiers_in_the_same_order_but_not_the_same_words() {
    use super::{steps_for, Notification, Options, Severity};
    let n = Notification::new(Severity::Failure, "db failed");
    let plain = steps_for(&n, &Options::default());
    let rich = steps_for(
        &n,
        &Options {
            style: crate::config::NotifyStyle::Rich,
            ..Options::default()
        },
    );
    assert_eq!(plain.len(), rich.len());
    let names = |steps: &[Step]| {
        steps
            .iter()
            .map(|s| s.name().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&plain), names(&rich));
    assert_ne!(plain, rich);
}

#[cfg(target_os = "macos")]
#[test]
fn a_rich_macos_notification_carries_a_subtitle_and_a_sound() {
    use super::backend::osascript_body_rich;
    use super::{style, Severity};
    let s = style::of(Severity::Warning);
    let script = osascript_body_rich("t", "he said \"hi\"", &s);
    assert!(script.starts_with("display notification"), "{script}");
    assert!(script.contains("\\\"hi\\\""), "{script}");
    assert!(
        script.contains(&format!("subtitle \"{}\"", s.label)),
        "{script}"
    );
    assert!(
        script.contains(&format!("sound name \"{}\"", s.sound)),
        "{script}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_rich_linux_notification_sends_urgency_and_category_as_hints() {
    let hints = linux_bus::Hints {
        urgency: Some(2),
        category: Some("network.error"),
    };
    let (_, _, _, _, _, _, sent, _) = linux_bus::args("t", "b", &hints, "", 0);
    let mut keys: Vec<_> = sent.keys().copied().collect();
    keys.sort_unstable();
    assert_eq!(keys, ["category", "urgency"]);
    let (_, _, _, _, _, _, none, _) =
        linux_bus::args("t", "b", &linux_bus::Hints::default(), "", 0);
    assert!(none.is_empty(), "plain sends no hints, as before");
}

#[cfg(target_os = "macos")]
#[test]
fn osascript_is_the_last_notifier_and_only_when_allowed() {
    let with = chain("t", "b", true);
    let without = chain("t", "b", false);
    let names = |steps: &[Step]| {
        steps
            .iter()
            .map(|s| s.name().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&with), ["terminal-notifier", "osascript"]);
    assert_eq!(names(&without), ["terminal-notifier"]);
    // Rich takes the same decision
    let rich = super::style::of(super::Severity::Failure);
    let rich_without = super::backend::chain_rich("t", "b", &rich, None, false);
    assert_eq!(names(&rich_without), ["terminal-notifier"]);
}

#[cfg(target_os = "linux")]
#[test]
fn the_osascript_switch_changes_nothing_on_linux() {
    assert_eq!(chain("t", "b", true), chain("t", "b", false));
}

#[cfg(unix)]
#[test]
fn a_notifier_ended_by_a_signal_is_reported_as_probably_blocked() {
    let step = Step::new("sh", &["-c", "kill -KILL $$"]);
    let why = step.run().unwrap_err();
    assert!(why.starts_with("killed by signal 9"), "{why}");
    assert!(why.contains("endpoint security"), "{why}");
    // An ordinary non-zero exit is still just its status
    let plain = Step::new("sh", &["-c", "exit 3"]).run().unwrap_err();
    assert_eq!(plain, "exit status: 3");
}

#[cfg(target_os = "macos")]
#[test]
fn on_path_finds_an_executable_file_and_nothing_else() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let tool = dir.path().join("terminal-notifier");
    std::fs::write(&tool, "#!/bin/sh\n").unwrap();
    let path = std::env::join_paths([dir.path()]).unwrap();
    // Present but not executable is not installed
    assert!(!super::check::on_path("terminal-notifier", Some(&path)));
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(super::check::on_path("terminal-notifier", Some(&path)));
    assert!(!super::check::on_path("other", Some(&path)));
    assert!(!super::check::on_path("terminal-notifier", None));
    // A directory of that name is not a program
    std::fs::remove_file(&tool).unwrap();
    std::fs::create_dir(&tool).unwrap();
    assert!(!super::check::on_path("terminal-notifier", Some(&path)));
}

#[test]
fn auto_is_the_chain_notifications_always_had_and_terminal_goes_first() {
    use super::{steps_for, Notification, Options, Severity};
    let n = Notification::new(Severity::Failure, "db failed");
    let auto = steps_for(&n, &Options::default());
    let terminal = steps_for(
        &n,
        &Options {
            backend: crate::config::NotifyBackend::Terminal,
            ..Options::default()
        },
    );
    assert_eq!(terminal.len(), auto.len() + 1);
    assert_eq!(
        terminal[0],
        Step::Terminal {
            title: "gtunnel".into(),
            body: "db failed".into()
        }
    );
    // Behind it, the same notifiers in the same order: a terminal that cannot
    // show the notification costs nothing
    assert_eq!(terminal[1..], auto[..]);
}

#[test]
fn a_rich_terminal_notification_carries_the_glyph_in_its_title() {
    use super::{steps_for, style, Notification, Options, Severity};
    let n = Notification::new(Severity::Warning, "db is unhealthy");
    let steps = steps_for(
        &n,
        &Options {
            style: crate::config::NotifyStyle::Rich,
            backend: crate::config::NotifyBackend::Terminal,
            ..Options::default()
        },
    );
    let glyph = style::of(Severity::Warning).glyph;
    assert_eq!(
        steps[0],
        Step::Terminal {
            title: format!("{glyph} gtunnel"),
            body: "db is unhealthy".into()
        }
    );
}

#[test]
fn a_terminal_step_that_cannot_deliver_says_why_and_the_chain_goes_on() {
    // No TUI is open in a test, so the step fails with its reason, and the
    // chain that follows it is what delivers
    let steps = vec![
        Step::Terminal {
            title: "t".into(),
            body: "b".into(),
        },
        Step::new("true", &[]),
    ];
    assert_eq!(spawn_chain(steps).join().unwrap(), None);
    let alone = spawn_chain(vec![Step::Terminal {
        title: "t".into(),
        body: "b".into(),
    }])
    .join()
    .unwrap();
    assert_eq!(
        alone.as_deref(),
        Some("notification not delivered: terminal: the TUI is not open")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_rich_linux_notification_carries_the_icon_and_the_banner_it_replaces() {
    let (app, replaces, icon, ..) = linux_bus::args(
        "t",
        "b",
        &linux_bus::Hints::default(),
        "/home/you/.local/share/gtunnel/gtunnel.svg",
        41,
    );
    assert_eq!(app, "gtunnel");
    assert_eq!(replaces, 41);
    assert_eq!(icon, "/home/you/.local/share/gtunnel/gtunnel.svg");
    // Plain sends neither
    let (_, replaces, icon, ..) = linux_bus::args("t", "b", &linux_bus::Hints::default(), "", 0);
    assert_eq!((replaces, icon), (0, ""));
}

#[cfg(target_os = "linux")]
#[test]
fn only_a_rich_bus_step_is_asked_to_carry_an_icon_and_replace_a_banner() {
    use super::{steps_for, Notification, Options, Severity};
    let n = Notification::new(Severity::Failure, "db failed").about("dev/db");
    let plain = steps_for(&n, &Options::default());
    let rich = steps_for(
        &n,
        &Options {
            style: crate::config::NotifyStyle::Rich,
            ..Options::default()
        },
    );
    let rich_of = |steps: &[Step]| match &steps[0] {
        Step::Bus { rich, .. } => rich.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(rich_of(&plain), None);
    assert_eq!(
        rich_of(&rich).and_then(|r| r.group).as_deref(),
        Some("dev/db")
    );
}

mod routing {
    use super::super::spool;
    use super::super::{
        handoff_wanted, route, shown, style, tick_in, Notification, Options, Route, Severity,
    };
    use super::Step;
    use crate::config::{NotifyBackend, NotifyStyle};

    fn terminal() -> Options {
        Options {
            backend: NotifyBackend::Terminal,
            ..Options::default()
        }
    }

    fn down() -> Notification {
        Notification::new(Severity::Failure, "demo/db stopped")
    }

    #[test]
    fn notifications_off_route_nowhere() {
        let dir = tempfile::tempdir().unwrap();
        spool::beat(dir.path(), 100).unwrap();
        let r = route(&down(), false, &terminal(), false, Some(dir.path()), 101);
        assert!(matches!(r, Route::Off), "{r:?}");
        assert!(spool::take_all(dir.path()).is_empty());
    }

    #[test]
    fn a_fresh_tui_takes_the_notification_into_its_spool() {
        let dir = tempfile::tempdir().unwrap();
        spool::beat(dir.path(), 100).unwrap();
        let r = route(&down(), true, &terminal(), false, Some(dir.path()), 101);
        assert!(matches!(r, Route::Spooled), "{r:?}");
        let taken = spool::take_all(dir.path());
        assert_eq!(taken.len(), 1, "{taken:?}");
        assert_eq!(taken[0].body, "demo/db stopped");
    }

    // A notification spooled for a TUI that has gone is never shown
    #[test]
    fn a_stale_tui_heartbeat_sends_it_down_the_chain() {
        let dir = tempfile::tempdir().unwrap();
        spool::beat(dir.path(), 100).unwrap();
        let now = 100 + spool::FRESH_SECS + 1;
        assert!(!spool::tui_fresh(dir.path(), now));
        match route(&down(), true, &terminal(), false, Some(dir.path()), now) {
            Route::Chain(steps) => {
                assert!(matches!(steps[0], Step::Terminal { .. }), "{steps:?}")
            }
            other => panic!("not a chain: {other:?}"),
        }
        assert!(spool::take_all(dir.path()).is_empty(), "nothing spooled");
    }

    #[test]
    fn the_tui_itself_never_spools_to_itself() {
        let dir = tempfile::tempdir().unwrap();
        spool::beat(dir.path(), 100).unwrap();
        let r = route(&down(), true, &terminal(), true, Some(dir.path()), 101);
        assert!(matches!(r, Route::Chain(_)), "{r:?}");
        assert!(spool::take_all(dir.path()).is_empty());
    }

    #[test]
    fn the_desktop_backend_never_spools() {
        let dir = tempfile::tempdir().unwrap();
        spool::beat(dir.path(), 100).unwrap();
        let r = route(
            &down(),
            true,
            &Options::default(),
            false,
            Some(dir.path()),
            101,
        );
        assert!(matches!(r, Route::Chain(_)), "{r:?}");
        assert!(spool::take_all(dir.path()).is_empty());
    }

    fn spool_two(dir: &std::path::Path) {
        spool::write(dir, &Notification::new(Severity::Failure, "first"), 100).unwrap();
        spool::write(dir, &Notification::new(Severity::Recovered, "second"), 101).unwrap();
    }

    #[test]
    fn a_tick_shows_each_spooled_entry_with_its_styled_title() {
        let dir = tempfile::tempdir().unwrap();
        spool_two(dir.path());
        let seen = std::cell::RefCell::new(Vec::new());
        let failed = tick_in(dir.path(), &|| NotifyStyle::Rich, 102, &|title, body| {
            seen.borrow_mut()
                .push((title.to_string(), body.to_string()));
            Ok(())
        });
        assert!(failed.is_empty(), "{failed:?}");
        let seen = seen.into_inner();
        assert_eq!(
            seen.iter().map(|(_, b)| b.as_str()).collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert_eq!(
            seen[0].0,
            style::title(&style::of(Severity::Failure), "gtunnel")
        );
        assert!(spool::tui_fresh(dir.path(), 102), "the tick beats");
        assert!(spool::take_all(dir.path()).is_empty(), "the tick drains");
    }

    #[test]
    fn an_empty_tick_beats_and_never_asks_the_style() {
        let dir = tempfile::tempdir().unwrap();
        let asked = std::cell::Cell::new(false);
        let failed = tick_in(
            dir.path(),
            &|| {
                asked.set(true);
                NotifyStyle::Plain
            },
            102,
            &|_, _| Ok(()),
        );
        assert!(failed.is_empty());
        assert!(!asked.get(), "the settings were read for nothing");
        assert!(spool::tui_fresh(dir.path(), 102));
    }

    #[test]
    fn a_tick_hands_back_what_the_terminal_could_not_show() {
        let dir = tempfile::tempdir().unwrap();
        spool_two(dir.path());
        let failed = tick_in(dir.path(), &|| NotifyStyle::Plain, 102, &|_, _| {
            Err("not a terminal".to_string())
        });
        assert_eq!(
            failed.iter().map(|n| n.body.as_str()).collect::<Vec<_>>(),
            ["first", "second"]
        );
    }

    #[test]
    fn handoff_needs_the_terminal_backend_and_a_terminal_that_speaks_it() {
        let kitty = |name: &str| (name == "KITTY_WINDOW_ID").then(|| "1".to_string());
        let plain = |name: &str| (name == "TERM").then(|| "xterm".to_string());
        assert!(handoff_wanted(true, NotifyBackend::Terminal, &kitty));
        assert!(!handoff_wanted(true, NotifyBackend::Auto, &kitty));
        assert!(!handoff_wanted(false, NotifyBackend::Terminal, &kitty));
        assert!(!handoff_wanted(true, NotifyBackend::Terminal, &plain));
    }

    #[test]
    fn plain_shows_the_bare_title_and_rich_the_glyph() {
        let n = down();
        assert_eq!(shown(&n, NotifyStyle::Plain).0, "gtunnel");
        assert_eq!(
            shown(&n, NotifyStyle::Rich).0,
            style::title(&style::of(n.severity), "gtunnel")
        );
    }
}

/// What the process-wide flush waits for: a chain that is still delivering when
/// the process is about to exit
#[test]
fn the_process_flush_waits_for_the_chains_it_has_been_handed() {
    let dir = tempfile::tempdir().unwrap();
    let hand_over = |name: &str| {
        let marker = dir.path().join(name);
        let script = format!("sleep 0.3; touch '{}'", marker.display());
        super::dispatch::PENDING.track(spawn_chain(vec![Step::new("sh", &["-c", &script])]));
        marker
    };
    let first = hand_over("first");
    assert!(!first.exists(), "the chain had not run yet");
    super::dispatch::flush();
    assert!(first.exists(), "dispatch::flush returned before the chain");

    let second = hand_over("second");
    assert!(!second.exists(), "the chain had not run yet");
    super::flush();
    assert!(second.exists(), "notify::flush returned before the chain");

    // What a command that succeeded calls before the process ends
    let third = hand_over("third");
    assert!(!third.exists(), "the chain had not run yet");
    crate::dispatch::finish();
    assert!(third.exists(), "dispatch::finish returned before the chain");
}

#[test]
fn a_program_that_is_not_installed_is_told_apart_from_one_that_failed_to_start() {
    use super::backend::run_outcome;
    let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
    assert_eq!(
        run_outcome(Err(anyhow::Error::new(missing))),
        Err("not installed".to_string())
    );
    let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    let why = run_outcome(Err(anyhow::Error::new(denied))).unwrap_err();
    assert_ne!(why, "not installed");
    assert_eq!(
        run_outcome(Err(anyhow::anyhow!("no answer within 5s"))),
        Err("no answer within 5s".to_string())
    );
}

/// With the session bus pointed at nothing, every way of speaking to it says
/// so: a notification is never reported as sent, and `doctor` never reports a
/// machine that cannot show one as ready. One test, because the variable is the
/// process's.
#[cfg(target_os = "linux")]
#[test]
fn nothing_is_reported_as_sent_or_ready_when_there_is_no_session_bus() {
    let before = std::env::var_os("DBUS_SESSION_BUS_ADDRESS");
    // SAFETY: this is the only test that sets the variable, and it puts it back
    unsafe {
        std::env::set_var(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/gtunnel-bus",
        )
    };

    let ready = super::check();
    let sent = linux_bus::send(
        "t",
        "b",
        &linux_bus::Hints::default(),
        &linux_bus::Look::default(),
        std::time::Duration::from_secs(2),
    );
    let plain = Step::Bus {
        title: "t".into(),
        body: "b".into(),
        hints: linux_bus::Hints::default(),
        rich: None,
    }
    .run();
    let rich = Step::Bus {
        title: "t".into(),
        body: "b".into(),
        hints: linux_bus::Hints::default(),
        rich: Some(super::backend::Rich {
            group: Some("dev/db".into()),
        }),
    }
    .run();

    // SAFETY: as above
    unsafe {
        match before {
            Some(value) => std::env::set_var("DBUS_SESSION_BUS_ADDRESS", value),
            None => std::env::remove_var("DBUS_SESSION_BUS_ADDRESS"),
        }
    }

    let why = ready.unwrap_err();
    assert!(why.contains("no session D-Bus"), "{why}");
    assert!(sent.is_err());
    assert!(plain.is_err());
    assert!(rich.is_err());
}

/// What a TUI left untaken goes down the chain at exit only when the terminal
/// is the backend and notifications are on: otherwise nothing was spooled for
/// a TUI, and what is there is not this process's to send.
#[test]
fn the_stale_spool_is_left_alone_unless_the_terminal_backend_is_on() {
    for config in [
        "[notifications]\nenabled = true\nbackend = \"auto\"\n",
        "[notifications]\nenabled = false\nbackend = \"terminal\"\n",
    ] {
        let _dir = crate::config::testing::TempConfigDir::new();
        let root = crate::config::config_dir().unwrap();
        std::fs::write(root.join("config.toml"), config).unwrap();
        let n = super::Notification::new(super::Severity::Failure, "demo/db stopped");
        // Written at the epoch, so it is long stale
        super::spool::write(&root, &n, 0).unwrap();
        super::deliver_stale_spool();
        assert_eq!(super::spool::take_all(&root).len(), 1, "{config}");
    }
}
