//! Noticing that the network changed, while a supervisor waits out an outage.
//!
//! The kernel announces every route, address and link change on a routing
//! socket: `PF_ROUTE` on macOS, `NETLINK_ROUTE` on Linux. Most of what it says
//! is noise for this purpose (a busy LAN clones a host route for every
//! neighbour it talks to), so the parsers below keep only what can mean "the
//! way out changed": a default route, an address, a link.
//!
//! Both parsers are plain byte walks with no `unsafe`, compiled and tested on
//! every platform, so a Linux fixture is checked on a Mac and the other way round.
//!
//! The socket is open only while a supervisor waits out an outage
//! ([`route_events`]), so a healthy tunnel holds no extra descriptor.

// Each parser reads only its own platform's socket, and is compiled
// everywhere so its tests run everywhere

/// Constants from `<net/route.h>` (macOS). Kept local so the parser compiles
/// on every platform; a macOS-only test checks each against `libc`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod darwin {
    pub const RTM_ADD: u8 = 0x1;
    pub const RTM_DELETE: u8 = 0x2;
    pub const RTM_CHANGE: u8 = 0x3;
    pub const RTM_NEWADDR: u8 = 0xc;
    pub const RTM_DELADDR: u8 = 0xd;
    pub const RTM_IFINFO: u8 = 0xe;
    #[cfg(test)]
    pub const RTF_UP: i32 = 0x1;
    pub const RTF_GATEWAY: i32 = 0x2;
    pub const RTF_HOST: i32 = 0x4;
    #[cfg(test)]
    pub const RTF_STATIC: i32 = 0x800;
    pub const RTF_WASCLONED: i32 = 0x20000;
    /// `rtm_msglen` (u16), `rtm_version` (u8), `rtm_type` (u8): the prefix
    /// every message on the socket shares, `ifa_msghdr` and `if_msghdr` too
    pub const PREFIX: usize = 4;
}

/// Constants from `<linux/netlink.h>` and `<linux/rtnetlink.h>`, local for the
/// same reason; a Linux-only test checks each against `libc`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod netlink {
    pub const RTM_NEWLINK: u16 = 16;
    pub const RTM_DELLINK: u16 = 17;
    pub const RTM_NEWADDR: u16 = 20;
    pub const RTM_DELADDR: u16 = 21;
    pub const RTM_NEWROUTE: u16 = 24;
    pub const RTM_DELROUTE: u16 = 25;
    pub const RT_TABLE_MAIN: u8 = 254;
    /// `sizeof(struct nlmsghdr)`
    pub const HEADER: usize = 16;
    /// `rtm_dst_len` and `rtm_table` of the `rtmsg` after the header
    pub const DST_LEN: usize = HEADER + 1;
    pub const TABLE: usize = HEADER + 4;
    /// `NLMSG_ALIGNTO`
    pub const ALIGN: usize = 4;
}

/// Whether one read from a macOS routing socket holds a change worth a
/// gate check. Walks the `rt_msghdr`s by `rtm_msglen`; a length shorter than
/// the shared prefix or past the buffer ends the walk.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn darwin_relevant(buf: &[u8]) -> bool {
    use darwin::*;
    let mut rest = buf;
    while let Some(len) = read_u16(rest, 0).map(usize::from) {
        if len < PREFIX || len > rest.len() {
            return false;
        }
        let msg = &rest[..len];
        let relevant = match msg[3] {
            RTM_NEWADDR | RTM_DELADDR | RTM_IFINFO => true,
            // A route matters only when it is a way out: a gateway route that
            // the kernel did not clone for one neighbour (ARP and ND entries
            // arrive all the time on a busy LAN)
            RTM_ADD | RTM_DELETE | RTM_CHANGE => read_i32(msg, 8).is_some_and(|flags| {
                flags & RTF_GATEWAY != 0 && flags & (RTF_HOST | RTF_WASCLONED) == 0
            }),
            _ => false,
        };
        if relevant {
            return true;
        }
        rest = &rest[len..];
    }
    false
}

/// Whether one read from a netlink route socket holds a change worth a gate
/// check. Walks the `nlmsghdr`s by `nlmsg_len`, 4-byte aligned; a length
/// shorter than the header or past the buffer ends the walk.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn netlink_relevant(buf: &[u8]) -> bool {
    use netlink::*;
    let mut rest = buf;
    while let Some(len) = read_u32(rest, 0).and_then(|l| usize::try_from(l).ok()) {
        if len < HEADER || len > rest.len() {
            return false;
        }
        let msg = &rest[..len];
        let relevant = match read_u16(msg, 4) {
            Some(RTM_NEWADDR | RTM_DELADDR | RTM_NEWLINK | RTM_DELLINK) => true,
            // Only a default route (no destination prefix) in the main table:
            // subnet routes come and go with every address, and other tables
            // are policy routing the way out does not depend on
            Some(RTM_NEWROUTE | RTM_DELROUTE) => {
                msg.get(DST_LEN) == Some(&0) && msg.get(TABLE) == Some(&RT_TABLE_MAIN)
            }
            _ => false,
        };
        if relevant {
            return true;
        }
        // The last message of a read may end unpadded
        let next = len.next_multiple_of(ALIGN).min(rest.len());
        rest = &rest[next..];
    }
    false
}

fn read_u16(buf: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(buf.get(at..at + 2)?.try_into().ok()?))
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn read_u32(buf: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn read_i32(buf: &[u8], at: usize) -> Option<i32> {
    Some(i32::from_ne_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

use std::future::Future;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::Duration;
use tokio::io::unix::AsyncFd;
use tokio::io::Interest;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::{channel, Receiver, Sender};
use tokio::time::{sleep, sleep_until, Instant};

/// How long the routing socket must be quiet before the gate is asked: a
/// Wi-Fi join is a burst of link, address and route messages, and one check
/// is all it is worth.
pub const SETTLE: Duration = Duration::from_secs(2);

/// The longest a settle lasts from its first message, so a socket that never
/// goes quiet (a flapping link) still gets its gate checks.
pub const SETTLE_MAX: Duration = Duration::from_secs(10);

/// The most a supervisor waits after a passing gate. Every supervisor on the
/// machine sees the same message at the same instant, so each draws its own
/// share of this and they do not start gcloud together.
pub const CHANGE_SPREAD: Duration = Duration::from_secs(5);

/// How an outage wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitEnd {
    /// The whole wait ran, as it always did.
    Elapsed,
    /// The network changed and the gate passed, so the wait ended early.
    NetworkBack,
}

/// Wait `after`, unless the network changes and IAP answers first.
///
/// `events` yields one `()` per batch of relevant routing messages; `None`, or
/// a channel that closes, is the plain wait. A change is settled (see
/// [`SETTLE`]), then `gate` is asked once. A pass waits a draw of
/// [`CHANGE_SPREAD`] (`unit` in `[0, 1]`), never past the original deadline,
/// and returns [`WaitEnd::NetworkBack`]; a failure calls `on_unreachable` and
/// keeps the deadline, so only another change can end the wait early.
pub async fn outage_wait<G, F>(
    after: Duration,
    mut events: Option<&mut Receiver<()>>,
    mut gate: G,
    unit: f64,
    mut on_unreachable: impl FnMut(),
) -> WaitEnd
where
    G: FnMut() -> F,
    F: Future<Output = bool>,
{
    let deadline = Instant::now() + after;
    loop {
        let Some(rx) = events.as_deref_mut() else {
            sleep_until(deadline).await;
            return WaitEnd::Elapsed;
        };
        tokio::select! {
            () = sleep_until(deadline) => return WaitEnd::Elapsed,
            got = rx.recv() => if got.is_none() {
                events = None;
                continue;
            },
        }
        let cap = Instant::now() + SETTLE_MAX;
        let mut quiet = Instant::now() + SETTLE;
        while let Some(rx) = events.as_deref_mut() {
            tokio::select! {
                () = sleep_until(quiet.min(cap).min(deadline)) => break,
                got = rx.recv() => match got {
                    Some(()) => quiet = Instant::now() + SETTLE,
                    // The change was seen; the gate still decides it
                    None => events = None,
                },
            }
        }
        if events.is_none() {
            sleep_until(quiet.min(cap).min(deadline)).await;
        }
        if Instant::now() >= deadline {
            return WaitEnd::Elapsed;
        }
        // The gate's own timeout must not stretch the wait either
        let passed = tokio::select! {
            passed = gate() => passed,
            () = sleep_until(deadline) => return WaitEnd::Elapsed,
        };
        if passed {
            let left = deadline.saturating_duration_since(Instant::now());
            sleep(crate::daemon::backoff::spread_at(CHANGE_SPREAD, unit).min(left)).await;
            return WaitEnd::NetworkBack;
        }
        on_unreachable();
    }
}

/// One `()` per read from the routing socket that holds a relevant change.
///
/// The channel holds one: a burst while nobody is reading is one change, which
/// is all [`outage_wait`] needs to know. The reader task, and the socket with
/// it, end when the receiver is dropped.
///
/// A debug build reads `GTUNNEL_TEST_NETWORK_CHANGE_MS`: one change that many
/// milliseconds from now and no socket, so a test of the real binary changes
/// the network without touching the machine's.
pub fn route_events() -> io::Result<Receiver<()>> {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("GTUNNEL_TEST_NETWORK_CHANGE_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        let (tx, rx) = channel(1);
        tokio::spawn(async move {
            sleep(Duration::from_millis(ms)).await;
            let _ = tx.try_send(());
            tx.closed().await;
        });
        return Ok(rx);
    }
    spawn_reader().map(|(rx, _task)| rx)
}

/// `route_events` with the reader task's handle, so a test can see it end.
fn spawn_reader() -> io::Result<(Receiver<()>, tokio::task::JoinHandle<()>)> {
    let fd = open_route_socket()?;
    // SAFETY: the `OwnedFd` is moved into the `AsyncFd`, so the descriptor is
    // open, stays open and is the same one for as long as the `AsyncFd` lives;
    // `OwnedFd::as_raw_fd` always returns that one descriptor.
    let fd = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }?;
    let (tx, rx) = channel(1);
    Ok((rx, tokio::spawn(read_changes(fd, tx))))
}

/// Read the socket until the receiver goes away or the socket fails.
async fn read_changes(fd: AsyncFd<OwnedFd>, tx: Sender<()>) {
    let mut buf = [0u8; 8192];
    loop {
        let ready = tokio::select! {
            ready = fd.readable() => ready,
            () = tx.closed() => return,
        };
        let Ok(mut guard) = ready else { return };
        let changed = match guard.try_io(|inner| recv(inner.get_ref().as_raw_fd(), &mut buf)) {
            Ok(Ok(n)) => relevant(&buf[..n]),
            Ok(Err(e)) if e.kind() == io::ErrorKind::Interrupted => false,
            // The kernel dropped messages because the socket's buffer was
            // full: so many changes that some were lost is a change
            Ok(Err(e)) if e.raw_os_error() == Some(libc::ENOBUFS) => true,
            Ok(Err(_)) => return,
            // Readiness was stale; `try_io` cleared it
            Err(_would_block) => false,
        };
        if changed && let Err(TrySendError::Closed(())) = tx.try_send(()) {
            return;
        }
    }
}

fn recv(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: `buf` is a live, exclusively borrowed slice and `recv` writes at
    // most `buf.len()` bytes into it; `fd` stays open for the call because the
    // `AsyncFd` that owns it is borrowed by the caller.
    let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), 0) };
    usize::try_from(n).map_err(|_| io::Error::last_os_error())
}

#[cfg(target_os = "macos")]
fn relevant(buf: &[u8]) -> bool {
    darwin_relevant(buf)
}

#[cfg(target_os = "linux")]
fn relevant(buf: &[u8]) -> bool {
    netlink_relevant(buf)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn relevant(_: &[u8]) -> bool {
    false
}

/// A `PF_ROUTE` socket: every route, address and interface message the
/// kernel sends, non-blocking and closed on exec.
#[cfg(target_os = "macos")]
fn open_route_socket() -> io::Result<OwnedFd> {
    // SAFETY: `socket` takes no pointers; a negative return is checked below.
    let raw = unsafe { libc::socket(libc::PF_ROUTE, libc::SOCK_RAW, libc::AF_UNSPEC) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` was just returned by `socket` and is owned by nothing else.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let flags = fcntl(&fd, libc::F_GETFL, 0)?;
    fcntl(&fd, libc::F_SETFL, flags | libc::O_NONBLOCK)?;
    fcntl(&fd, libc::F_SETFD, libc::FD_CLOEXEC)?;
    Ok(fd)
}

/// `fcntl` with an integer argument, its failure an error.
#[cfg(target_os = "macos")]
fn fcntl(fd: &OwnedFd, cmd: libc::c_int, arg: libc::c_int) -> io::Result<libc::c_int> {
    // SAFETY: `fd` is a live descriptor borrowed for the call, and every
    // command passed here (`F_GETFL`, `F_SETFL`, `F_SETFD`) takes an integer,
    // never a pointer.
    let rc = unsafe { libc::fcntl(fd.as_raw_fd(), cmd, arg) };
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

/// A `NETLINK_ROUTE` socket subscribed to link, address and route changes
/// for IPv4 and IPv6, non-blocking and closed on exec.
#[cfg(target_os = "linux")]
fn open_route_socket() -> io::Result<OwnedFd> {
    // SAFETY: `socket` takes no pointers; a negative return is checked below.
    let raw = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            libc::NETLINK_ROUTE,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` was just returned by `socket` and is owned by nothing else.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    // SAFETY: `sockaddr_nl` is plain old data, for which all zeroes is valid
    // (and is what the kernel expects of the fields not set below).
    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    addr.nl_groups = (libc::RTMGRP_LINK
        | libc::RTMGRP_IPV4_IFADDR
        | libc::RTMGRP_IPV6_IFADDR
        | libc::RTMGRP_IPV4_ROUTE
        | libc::RTMGRP_IPV6_ROUTE) as u32;
    let len = std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t;
    // SAFETY: `addr` is a live `sockaddr_nl` and `len` is exactly its size, so
    // the kernel reads only memory this frame owns.
    let rc = unsafe { libc::bind(fd.as_raw_fd(), (&raw const addr).cast(), len) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn open_route_socket() -> io::Result<OwnedFd> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

#[cfg(test)]
mod tests {
    use super::darwin::{
        RTF_GATEWAY, RTF_HOST, RTF_STATIC, RTF_UP, RTF_WASCLONED, RTM_ADD, RTM_DELADDR, RTM_NEWADDR,
    };
    use super::netlink::{RTM_NEWROUTE, RT_TABLE_MAIN};
    use super::*;

    /// `sizeof(struct rt_msghdr)` on macOS, so a fixture has the real length
    const RT_MSGHDR: usize = 92;

    fn darwin_msg(kind: u8, flags: i32) -> Vec<u8> {
        let mut m = vec![0u8; RT_MSGHDR];
        m[0..2].copy_from_slice(&(RT_MSGHDR as u16).to_ne_bytes());
        m[2] = 5; // RTM_VERSION
        m[3] = kind;
        m[8..12].copy_from_slice(&flags.to_ne_bytes());
        m
    }

    /// A `nlmsghdr` and an `rtmsg`: 16 + 12 bytes, already aligned
    fn netlink_msg(kind: u16, dst_len: u8, table: u8) -> Vec<u8> {
        let len = netlink::HEADER + 12;
        let mut m = vec![0u8; len];
        m[0..4].copy_from_slice(&(len as u32).to_ne_bytes());
        m[4..6].copy_from_slice(&kind.to_ne_bytes());
        m[netlink::DST_LEN] = dst_len;
        m[netlink::TABLE] = table;
        m
    }

    #[test]
    fn a_new_default_gateway_route_is_a_change() {
        assert!(darwin_relevant(&darwin_msg(
            RTM_ADD,
            RTF_UP | RTF_GATEWAY | RTF_STATIC
        )));
    }

    #[test]
    fn a_cloned_host_route_is_not_a_change() {
        assert!(!darwin_relevant(&darwin_msg(
            RTM_ADD,
            RTF_UP | RTF_HOST | RTF_WASCLONED
        )));
        // A gateway flag does not rescue a cloned one
        assert!(!darwin_relevant(&darwin_msg(
            RTM_ADD,
            RTF_UP | RTF_GATEWAY | RTF_HOST | RTF_WASCLONED
        )));
    }

    #[test]
    fn an_address_appearing_is_a_change() {
        assert!(darwin_relevant(&darwin_msg(RTM_NEWADDR, 0)));
    }

    #[test]
    fn the_second_message_in_one_read_is_seen() {
        let mut buf = darwin_msg(RTM_ADD, RTF_HOST | RTF_WASCLONED);
        buf.extend(darwin_msg(RTM_DELADDR, 0));
        assert!(darwin_relevant(&buf));
    }

    #[test]
    fn a_truncated_darwin_message_is_ignored() {
        assert!(!darwin_relevant(&darwin_msg(RTM_NEWADDR, 0)[..3]));
        // A length that claims more than the read holds ends the walk too
        assert!(!darwin_relevant(&darwin_msg(RTM_NEWADDR, 0)[..40]));
    }

    #[test]
    fn a_zero_length_header_ends_the_walk() {
        assert!(!darwin_relevant(&[0u8; 32]));
        assert!(!netlink_relevant(&[0u8; 32]));
    }

    #[test]
    fn a_new_default_route_in_main_is_a_change() {
        assert!(netlink_relevant(&netlink_msg(
            RTM_NEWROUTE,
            0,
            RT_TABLE_MAIN
        )));
    }

    #[test]
    fn a_subnet_route_is_not_a_change() {
        assert!(!netlink_relevant(&netlink_msg(
            RTM_NEWROUTE,
            24,
            RT_TABLE_MAIN
        )));
    }

    #[test]
    fn a_route_in_another_table_is_not_a_change() {
        assert!(!netlink_relevant(&netlink_msg(RTM_NEWROUTE, 0, 255)));
    }

    #[test]
    fn a_netlink_address_change_is_a_change() {
        assert!(netlink_relevant(&netlink_msg(netlink::RTM_NEWADDR, 0, 0)));
    }

    #[test]
    fn the_second_netlink_message_in_one_read_is_seen() {
        let mut buf = netlink_msg(RTM_NEWROUTE, 24, RT_TABLE_MAIN);
        buf.extend(netlink_msg(netlink::RTM_DELLINK, 0, 0));
        assert!(netlink_relevant(&buf));
        assert!(!netlink_relevant(&buf[..buf.len() - 1]));
    }

    #[tokio::test]
    async fn the_route_socket_opens_and_closes_with_its_receiver() {
        // The reader task owns the socket, so its end is the socket's close
        for _ in 0..50 {
            let (rx, task) = spawn_reader().expect("open");
            drop(rx);
            tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .expect("the reader outlived its receiver")
                .expect("the reader panicked");
        }
    }

    // ---- outage_wait ----

    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use tokio::sync::mpsc::{channel, Sender};
    use tokio::time::Instant;

    const S: fn(u64) -> Duration = Duration::from_secs;

    /// A gate that answers `pass` and records when it was asked
    fn gate(
        pass: bool,
    ) -> (
        Rc<RefCell<Vec<Instant>>>,
        impl FnMut() -> std::future::Ready<bool>,
    ) {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let seen = calls.clone();
        (calls, move || {
            seen.borrow_mut().push(Instant::now());
            std::future::ready(pass)
        })
    }

    /// Send one change at each offset from now, then keep or drop the sender
    fn send_at(tx: Sender<()>, offsets: Vec<Duration>, then_drop: bool) {
        let start = Instant::now();
        tokio::spawn(async move {
            for at in offsets {
                tokio::time::sleep_until(start + at).await;
                let _ = tx.try_send(());
            }
            if !then_drop {
                std::future::pending::<()>().await;
            }
        });
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_with_no_change_runs_to_its_end() {
        let (_tx, mut rx) = channel(1);
        let (calls, g) = gate(true);
        let t = Instant::now();
        let end = outage_wait(S(300), Some(&mut rx), g, 0.5, || {}).await;
        assert_eq!(end, WaitEnd::Elapsed);
        assert_eq!(t.elapsed(), S(300));
        assert!(calls.borrow().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn no_watcher_is_the_plain_wait() {
        let (_, g) = gate(true);
        let t = Instant::now();
        assert_eq!(
            outage_wait(S(40), None, g, 0.5, || {}).await,
            WaitEnd::Elapsed
        );
        assert_eq!(t.elapsed(), S(40));
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_with_iap_reachable_ends_after_settle_and_spread() {
        let (tx, mut rx) = channel(1);
        send_at(tx, vec![S(10)], false);
        let (calls, g) = gate(true);
        let t = Instant::now();
        let end = outage_wait(S(300), Some(&mut rx), g, 0.5, || {}).await;
        assert_eq!(end, WaitEnd::NetworkBack);
        assert_eq!(t.elapsed(), S(10) + SETTLE + CHANGE_SPREAD / 2);
        assert_eq!(t.elapsed(), Duration::from_millis(14_500));
        assert_eq!(calls.borrow().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_while_iap_is_unreachable_keeps_the_deadline() {
        let (tx, mut rx) = channel(1);
        send_at(tx, vec![S(10)], false);
        let (calls, g) = gate(false);
        let unreachable = Cell::new(0);
        let t = Instant::now();
        let end = outage_wait(S(300), Some(&mut rx), g, 0.5, || {
            unreachable.set(unreachable.get() + 1);
        })
        .await;
        assert_eq!(end, WaitEnd::Elapsed);
        assert_eq!(t.elapsed(), S(300));
        assert_eq!(calls.borrow().len(), 1);
        assert_eq!(unreachable.get(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_of_changes_is_checked_once() {
        let (tx, mut rx) = channel(1);
        let burst = (0..5)
            .map(|i| S(10) + Duration::from_millis(100 * i))
            .collect();
        send_at(tx, burst, false);
        let (calls, g) = gate(false);
        let t = Instant::now();
        outage_wait(S(300), Some(&mut rx), g, 0.5, || {}).await;
        let calls = calls.borrow();
        assert_eq!(calls.len(), 1, "one check per burst");
        assert_eq!(calls[0] - t, Duration::from_millis(10_400) + SETTLE);
    }

    #[tokio::test(start_paused = true)]
    async fn settling_never_outlasts_its_cap() {
        let (tx, mut rx) = channel(1);
        send_at(tx, (10..70).map(S).collect(), false);
        let (calls, g) = gate(false);
        let t = Instant::now();
        outage_wait(S(300), Some(&mut rx), g, 0.5, || {}).await;
        assert_eq!(calls.borrow()[0] - t, S(10) + SETTLE_MAX);
    }

    #[tokio::test(start_paused = true)]
    async fn the_spread_never_runs_past_the_original_deadline() {
        let (tx, mut rx) = channel(1);
        send_at(tx, vec![Duration::ZERO], false);
        let (_, g) = gate(true);
        let t = Instant::now();
        let end = outage_wait(S(3), Some(&mut rx), g, 1.0, || {}).await;
        assert_eq!(end, WaitEnd::NetworkBack);
        assert!(t.elapsed() <= S(3), "ran to {:?}", t.elapsed());
    }

    #[tokio::test(start_paused = true)]
    async fn a_flapping_link_never_stretches_the_wait() {
        let (tx, mut rx) = channel(1);
        send_at(tx, (9..30).map(S).collect(), false);
        let (_, g) = gate(true);
        let t = Instant::now();
        let end = outage_wait(S(10), Some(&mut rx), g, 0.5, || {}).await;
        assert_eq!(end, WaitEnd::Elapsed);
        assert_eq!(t.elapsed(), S(10));
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_gate_never_stretches_the_wait() {
        let (tx, mut rx) = channel(1);
        send_at(tx, vec![Duration::from_millis(7_900)], false);
        let t = Instant::now();
        let slow = || async {
            tokio::time::sleep(S(3)).await;
            true
        };
        let end = outage_wait(S(10), Some(&mut rx), slow, 0.5, || {}).await;
        assert_eq!(end, WaitEnd::Elapsed);
        assert_eq!(t.elapsed(), S(10));
    }

    #[tokio::test(start_paused = true)]
    async fn a_watcher_that_closes_falls_back_to_the_plain_wait() {
        let (tx, mut rx) = channel(1);
        tokio::spawn(async move {
            tokio::time::sleep(S(5)).await;
            drop(tx);
        });
        let (calls, g) = gate(true);
        let t = Instant::now();
        let end = outage_wait(S(60), Some(&mut rx), g, 0.5, || {}).await;
        assert_eq!(end, WaitEnd::Elapsed);
        assert_eq!(t.elapsed(), S(60));
        assert!(calls.borrow().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_captive_portal_ends_one_wait_and_the_next_needs_a_new_change() {
        let (tx, mut rx) = channel(1);
        send_at(tx, vec![S(1)], false);
        let (calls, mut g) = gate(true);
        let first = outage_wait(S(300), Some(&mut rx), &mut g, 0.0, || {}).await;
        assert_eq!(first, WaitEnd::NetworkBack);
        let t = Instant::now();
        let second = outage_wait(S(20), Some(&mut rx), &mut g, 0.0, || {}).await;
        assert_eq!(second, WaitEnd::Elapsed);
        assert_eq!(t.elapsed(), S(20));
        assert_eq!(calls.borrow().len(), 1, "the second wait asked the gate");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn darwin_constants_match_libc() {
        use super::darwin::*;
        assert_eq!(i32::from(RTM_ADD), libc::RTM_ADD);
        assert_eq!(i32::from(RTM_DELETE), libc::RTM_DELETE);
        assert_eq!(i32::from(RTM_CHANGE), libc::RTM_CHANGE);
        assert_eq!(i32::from(RTM_NEWADDR), libc::RTM_NEWADDR);
        assert_eq!(i32::from(RTM_DELADDR), libc::RTM_DELADDR);
        assert_eq!(i32::from(RTM_IFINFO), libc::RTM_IFINFO);
        assert_eq!(RTF_UP, libc::RTF_UP);
        assert_eq!(RTF_GATEWAY, libc::RTF_GATEWAY);
        assert_eq!(RTF_HOST, libc::RTF_HOST);
        assert_eq!(RTF_STATIC, libc::RTF_STATIC);
        assert_eq!(RTF_WASCLONED, libc::RTF_WASCLONED);
        assert_eq!(RT_MSGHDR, std::mem::size_of::<libc::rt_msghdr>());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn netlink_constants_match_libc() {
        use super::netlink::*;
        assert_eq!(RTM_NEWLINK, libc::RTM_NEWLINK);
        assert_eq!(RTM_DELLINK, libc::RTM_DELLINK);
        assert_eq!(RTM_NEWADDR, libc::RTM_NEWADDR);
        assert_eq!(RTM_DELADDR, libc::RTM_DELADDR);
        assert_eq!(RTM_NEWROUTE, libc::RTM_NEWROUTE);
        assert_eq!(RTM_DELROUTE, libc::RTM_DELROUTE);
        assert_eq!(RT_TABLE_MAIN, libc::RT_TABLE_MAIN);
        assert_eq!(HEADER, std::mem::size_of::<libc::nlmsghdr>());
    }
}
