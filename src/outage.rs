//! When a failed probe says nothing about the tunnel. The watchdog and the
//! TUI's own notifications both judge through these, so a network drop reads
//! the same to either.

use std::time::{Duration, SystemTime};

/// The fewest tunnels that can make a partial outage. With one or two, every
/// tunnel failing is as likely to be that tunnel as the network, and a single
/// tunnel must always be judged as it was.
const PARTIAL_OUTAGE_MIN: usize = 3;

/// More than half of the tunnels probed this pass failed, and there were
/// enough of them for that to mean something.
pub(crate) fn mostly_failed(failed: usize, total: usize) -> bool {
    total >= PARTIAL_OUTAGE_MIN && failed * 2 > total
}

/// What gcloud logs for each attempt to resume a dropped IAP session.
const RECONNECT_MARK: &str = "Reconnecting with URL";
/// A failed probe is not counted while the newest attempt is this recent, and
/// attempts closer together than this are one streak.
pub(crate) const RECONNECT_GRACE: Duration = Duration::from_secs(60);
/// A streak older than this is no longer grace: a tunnel that cannot reconnect
/// in five minutes is reported like any other that fails.
pub(crate) const RECONNECT_CAP: Duration = Duration::from_secs(300);
/// How much of the end of the log is read for attempts. gcloud logs one line
/// per attempt, 1.5 to 20 seconds apart, so this holds far more than the cap.
pub(crate) const RECONNECT_TAIL: u64 = 64 * 1024;

/// When the reconnect streak that is still going on began, or `None` when
/// gcloud is not reconnecting, or has been for longer than `cap`.
///
/// The log's own timestamps say when, not the clock at the time of reading:
/// a log read late must not make an old attempt look recent.
pub(crate) fn reconnect_streak(
    tail: &str,
    now: SystemTime,
    grace: Duration,
    cap: Duration,
) -> Option<SystemTime> {
    let mut stamps: Vec<SystemTime> = tail
        .lines()
        .filter(|line| line.contains(RECONNECT_MARK))
        .filter_map(|line| line.split_whitespace().next())
        .filter_map(|stamp| crate::timefmt::parse_rfc3339(stamp).ok())
        .collect();
    stamps.sort();
    let newest = *stamps.last()?;
    let age = |t: SystemTime| now.duration_since(t).unwrap_or_default();
    if age(newest) > grace {
        return None;
    }
    let mut start = newest;
    for pair in stamps.windows(2).rev() {
        let gap = pair[1].duration_since(pair[0]).unwrap_or_default();
        if gap > grace {
            break;
        }
        start = pair[0];
    }
    (age(start) < cap).then_some(start)
}

/// When the reconnect streak in this log began, read from the end of the
/// file, or `None` when gcloud is not reconnecting or the log cannot be read.
pub(crate) fn reconnecting_since(log: &std::path::Path, now: SystemTime) -> Option<SystemTime> {
    let len = std::fs::metadata(log).map(|m| m.len()).ok()?;
    let tail = crate::daemon::read_from(log, len.saturating_sub(RECONNECT_TAIL));
    reconnect_streak(&tail, now, RECONNECT_GRACE, RECONNECT_CAP)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn more_than_half_of_at_least_three_is_a_partial_outage() {
        // One or two tunnels are judged as they always were
        assert!(!mostly_failed(1, 1));
        assert!(!mostly_failed(2, 2));
        assert!(!mostly_failed(0, 0));
        // Exactly half is not more than half
        assert!(!mostly_failed(2, 4));
        assert!(mostly_failed(2, 3));
        assert!(mostly_failed(3, 4));
        assert!(mostly_failed(3, 5));
        assert!(!mostly_failed(2, 5));
        assert!(mostly_failed(5, 5));
    }

    // A log line as gcloud's supervisor writes it: a UTC stamp, then the text
    fn attempt(at: SystemTime) -> String {
        format!(
            "{} INFO: [3] Reconnecting with URL ['wss://tunnel.cloudproxy.app/v4/reconnect?sid=a4003b']",
            crate::timefmt::format_rfc3339_seconds(at)
        )
    }

    fn streak_in(attempts: &[u64], now: u64) -> Option<u64> {
        // Seconds after an arbitrary epoch, so a test reads as a timeline
        let epoch = SystemTime::UNIX_EPOCH + secs(1_800_000_000);
        let log: Vec<String> = attempts.iter().map(|t| attempt(epoch + secs(*t))).collect();
        reconnect_streak(
            &log.join("\n"),
            epoch + secs(now),
            RECONNECT_GRACE,
            RECONNECT_CAP,
        )
        .map(|start| start.duration_since(epoch).unwrap().as_secs())
    }

    #[test]
    fn a_fresh_attempt_is_a_streak_that_began_with_it() {
        assert_eq!(streak_in(&[100], 110), Some(100));
        assert_eq!(streak_in(&[100, 105, 112], 115), Some(100));
    }

    #[test]
    fn an_attempt_older_than_the_grace_is_not_reconnecting() {
        assert_eq!(
            streak_in(&[100], 160),
            Some(100),
            "exactly the grace still counts"
        );
        assert_eq!(streak_in(&[100], 161), None);
    }

    #[test]
    fn a_streak_that_outlives_the_cap_stops_being_grace() {
        // An attempt every 20 s from 100 to 380, so no gap is longer than the grace
        let attempts: Vec<u64> = (0..=14).map(|i| 100 + i * 20).collect();
        assert_eq!(
            streak_in(&attempts, 399),
            Some(100),
            "299 s old: still grace"
        );
        assert_eq!(streak_in(&attempts, 400), None, "five minutes: reported");
    }

    #[test]
    fn a_gap_longer_than_the_grace_starts_a_new_streak() {
        // Reconnected at 100, fine for ten minutes, dropped again at 700
        assert_eq!(streak_in(&[90, 100, 700, 710], 715), Some(700));
    }

    #[test]
    fn attempts_exactly_the_grace_apart_are_one_streak() {
        assert_eq!(streak_in(&[100, 160], 165), Some(100));
    }

    #[test]
    fn an_attempt_a_few_kilobytes_from_the_end_is_read() {
        // A tail of 64 KiB, not a few hundred bytes: a quiet stretch of other
        // lines after the last attempt must not hide it
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("db.log");
        let now = SystemTime::UNIX_EPOCH + secs(1_800_000_000);
        let after = "y".repeat(4 * 1024);
        std::fs::write(&log, format!("{}\n{after}\n", attempt(now - secs(5)))).unwrap();
        assert_eq!(reconnecting_since(&log, now), Some(now - secs(5)));
    }

    #[test]
    fn a_log_whose_tail_holds_a_fresh_attempt_is_reconnecting() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("db.log");
        let now = SystemTime::UNIX_EPOCH + secs(1_800_000_000);
        // Older than the tail that is read, so only the end of the file counts
        let filler = "x".repeat(RECONNECT_TAIL as usize);
        std::fs::write(&log, format!("{}\n{filler}\n", attempt(now))).unwrap();
        assert_eq!(reconnecting_since(&log, now), None, "past the tail");

        std::fs::write(&log, format!("{filler}\n{}\n", attempt(now - secs(5)))).unwrap();
        assert_eq!(reconnecting_since(&log, now), Some(now - secs(5)));
        assert_eq!(reconnecting_since(&dir.path().join("none.log"), now), None);
    }

    #[test]
    fn no_attempt_lines_and_unreadable_stamps_are_not_reconnecting() {
        let epoch = SystemTime::UNIX_EPOCH + secs(1_800_000_000);
        for log in [
            "",
            "plain line\nanother",
            "not-a-stamp INFO: [3] Reconnecting with URL ['x']",
        ] {
            assert_eq!(
                reconnect_streak(log, epoch, RECONNECT_GRACE, RECONNECT_CAP),
                None,
                "{log:?}"
            );
        }
    }
}
