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
            Ok(read) => match read_outcome(read, &buf) {
                Some(changed) => changed,
                None => return,
            },
            // Readiness was stale; `try_io` cleared it
            Err(_would_block) => false,
        };
        if changed && let Err(TrySendError::Closed(())) = tx.try_send(()) {
            return;
        }
    }
}

/// What one `recv` into `buf` means: whether it holds a change, or None when
/// the socket has failed and the reader should end.
fn read_outcome(read: io::Result<usize>, buf: &[u8]) -> Option<bool> {
    match read {
        Ok(n) => Some(relevant(&buf[..n])),
        Err(e) if e.kind() == io::ErrorKind::Interrupted => Some(false),
        // The kernel dropped messages because the socket's buffer was full:
        // so many changes that some were lost is a change
        Err(e) if e.raw_os_error() == Some(libc::ENOBUFS) => Some(true),
        Err(_) => None,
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

    #[test]
    fn an_interrupted_read_is_retried_and_a_dropped_batch_is_a_change() {
        let err = io::Error::from_raw_os_error;
        assert_eq!(
            read_outcome(Err(io::Error::from(io::ErrorKind::Interrupted)), &[]),
            Some(false)
        );
        // The kernel dropped messages: so many changes that some were lost
        assert_eq!(read_outcome(Err(err(libc::ENOBUFS)), &[]), Some(true));
        // Any other failure ends the reader
        assert_eq!(read_outcome(Err(err(libc::EBADF)), &[]), None);
        assert_eq!(read_outcome(Ok(0), &[]), Some(false));
    }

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

    /// Runs `f` on a thread of its own and waits five seconds for it. A walk
    /// that never leaves its loop on a short length field then fails the test
    /// where it would otherwise hang it, which a mutation run counts as a
    /// timeout, not as caught.
    fn within_five_seconds<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the walk over the buffer never ended")
    }

    #[test]
    fn a_darwin_message_exactly_as_long_as_the_shared_prefix_is_still_read() {
        let mut m = u16::try_from(darwin::PREFIX)
            .unwrap()
            .to_ne_bytes()
            .to_vec();
        m.extend([5, RTM_NEWADDR]);
        assert_eq!(m.len(), 4);
        assert!(darwin_relevant(&m));
    }

    #[test]
    fn a_darwin_length_shorter_than_the_prefix_ends_the_walk_whatever_follows() {
        let mut m = vec![0u8; 32];
        m[0..2].copy_from_slice(&3u16.to_ne_bytes());
        m[3] = RTM_NEWADDR;
        assert!(!within_five_seconds(move || darwin_relevant(&m)));
        assert!(!within_five_seconds(|| darwin_relevant(&[0u8; 32])));
    }

    #[test]
    fn a_route_is_a_change_only_when_it_is_a_gateway_route_the_kernel_did_not_clone() {
        // A route to a directly connected network has no gateway
        assert!(!darwin_relevant(&darwin_msg(RTM_ADD, RTF_UP | RTF_STATIC)));
        // A gateway route to one host is a neighbour, not a way out
        assert!(!darwin_relevant(&darwin_msg(
            RTM_ADD,
            RTF_UP | RTF_GATEWAY | RTF_HOST
        )));
        assert!(!darwin_relevant(&darwin_msg(
            RTM_ADD,
            RTF_UP | RTF_GATEWAY | RTF_WASCLONED
        )));
    }

    /// An `nlmsghdr` and an `rtmsg` with each field at the offset the kernel
    /// puts it, written out here and not read from the parser's own constants
    fn netlink_route(dst_len: u8, table: u8) -> Vec<u8> {
        let mut m = vec![0u8; 28];
        m[0..4].copy_from_slice(&28u32.to_ne_bytes());
        m[4..6].copy_from_slice(&24u16.to_ne_bytes()); // RTM_NEWROUTE
        m[16] = 2; // rtm_family: AF_INET
        m[17] = dst_len;
        m[20] = table;
        m
    }

    #[test]
    fn a_default_route_is_found_where_the_kernel_puts_its_prefix_length_and_table() {
        assert!(netlink_relevant(&netlink_route(0, 254)));
        // A prefix length is read from its own byte, not from a neighbour's
        assert!(!netlink_relevant(&netlink_route(24, 254)));
        // And so is the table
        assert!(!netlink_relevant(&netlink_route(0, 255)));
        assert!(!netlink_relevant(&netlink_route(0, 0)));
    }

    #[test]
    fn a_netlink_message_with_nothing_after_its_header_is_still_read() {
        let mut m = vec![0u8; 16];
        m[0..4].copy_from_slice(&16u32.to_ne_bytes());
        m[4..6].copy_from_slice(&20u16.to_ne_bytes()); // RTM_NEWADDR
        assert!(netlink_relevant(&m));
    }

    #[test]
    fn a_netlink_length_shorter_than_the_header_ends_the_walk_whatever_follows() {
        let mut m = vec![0u8; 32];
        m[0..4].copy_from_slice(&8u32.to_ne_bytes());
        m[4..6].copy_from_slice(&20u16.to_ne_bytes()); // RTM_NEWADDR
        assert!(!within_five_seconds(move || netlink_relevant(&m)));
        assert!(!within_five_seconds(|| netlink_relevant(&[0u8; 32])));
    }

    // ---- the reader and the socket ----

    /// A message this platform's parser takes for a change, and one it does not
    #[cfg(target_os = "linux")]
    fn change_message() -> Vec<u8> {
        netlink_msg(netlink::RTM_NEWADDR, 0, 0)
    }
    #[cfg(target_os = "linux")]
    fn noise_message() -> Vec<u8> {
        netlink_msg(RTM_NEWROUTE, 24, RT_TABLE_MAIN)
    }
    #[cfg(target_os = "macos")]
    fn change_message() -> Vec<u8> {
        darwin_msg(RTM_NEWADDR, 0)
    }
    #[cfg(target_os = "macos")]
    fn noise_message() -> Vec<u8> {
        darwin_msg(RTM_ADD, RTF_HOST | RTF_WASCLONED)
    }

    /// What a reader task did, seen from the test's own thread
    struct Reader {
        changes: Receiver<()>,
        ended: std::sync::mpsc::Receiver<()>,
    }

    #[derive(Debug, PartialEq)]
    enum Heard {
        Change,
        Silence,
        Closed,
    }

    impl Reader {
        /// `read_changes` over `fd`, on a thread and a runtime of its own: a
        /// reader that spins on a failing socket then never takes the test's
        /// runtime down with it
        fn start(fd: OwnedFd) -> Self {
            let (tx, changes) = channel(1);
            let (done, ended) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime");
                rt.block_on(async move {
                    // SAFETY: the `OwnedFd` is moved into the `AsyncFd`, which
                    // is then the descriptor's only owner, as in `spawn_reader`.
                    let fd = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }
                        .expect("register");
                    read_changes(fd, tx).await;
                    let _ = done.send(());
                });
            });
            Self { changes, ended }
        }

        /// A datagram socket the test writes to, read as a routing socket is
        fn over_a_socket_pair() -> (std::os::unix::net::UnixDatagram, Self) {
            let (kernel, ours) = std::os::unix::net::UnixDatagram::pair().expect("pair");
            ours.set_nonblocking(true).expect("nonblocking");
            (kernel, Self::start(OwnedFd::from(ours)))
        }

        fn hear(&mut self, wait: Duration) -> Heard {
            let until = std::time::Instant::now() + wait;
            loop {
                match self.changes.try_recv() {
                    Ok(()) => return Heard::Change,
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                        return Heard::Closed
                    }
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {}
                }
                if std::time::Instant::now() >= until {
                    return Heard::Silence;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn has_ended(&self, within: Duration) -> bool {
            self.ended.recv_timeout(within).is_ok()
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_relevant_read_is_one_change_and_the_reader_ends_with_its_receiver() {
        let (kernel, mut reader) = Reader::over_a_socket_pair();
        kernel.send(&change_message()).expect("send");
        assert_eq!(reader.hear(Duration::from_secs(5)), Heard::Change);
        let Reader { changes, ended } = reader;
        drop(changes);
        assert!(
            ended.recv_timeout(Duration::from_secs(5)).is_ok(),
            "the reader outlived its receiver"
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_read_of_noise_is_no_change_and_the_next_relevant_one_still_is() {
        let (kernel, mut reader) = Reader::over_a_socket_pair();
        kernel.send(&noise_message()).expect("send");
        assert_eq!(reader.hear(Duration::from_millis(300)), Heard::Silence);
        // Not a reader that gave up: the next message is read
        kernel.send(&change_message()).expect("send");
        assert_eq!(reader.hear(Duration::from_secs(5)), Heard::Change);
    }

    #[test]
    fn a_socket_that_fails_ends_the_reader_and_says_nothing_changed() {
        use std::io::Write;
        // `recv` on a pipe fails with ENOTSOCK: neither an interrupted call
        // nor a full buffer, so the reader has no business going on
        let (read, mut write) = std::io::pipe().expect("pipe");
        write.write_all(b"x").expect("write");
        let mut reader = Reader::start(OwnedFd::from(read));
        assert!(
            reader.has_ended(Duration::from_secs(5)),
            "the reader kept going on a socket that fails"
        );
        assert_eq!(reader.hear(Duration::from_millis(50)), Heard::Closed);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn the_route_socket_is_non_blocking_and_closed_on_exec() {
        let fd = open_route_socket().expect("open");
        // SAFETY: `fcntl` with these commands takes an integer and no pointer,
        // and `fd` is open for the calls.
        let (status, descriptor) = unsafe {
            (
                libc::fcntl(fd.as_raw_fd(), libc::F_GETFL),
                libc::fcntl(fd.as_raw_fd(), libc::F_GETFD),
            )
        };
        assert!(status >= 0 && status & libc::O_NONBLOCK != 0, "{status:#x}");
        assert!(
            descriptor >= 0 && descriptor & libc::FD_CLOEXEC != 0,
            "{descriptor:#x}"
        );
    }

    /// One integer socket option, or the errno
    #[cfg(target_os = "linux")]
    fn sock_opt(fd: &OwnedFd, name: libc::c_int) -> libc::c_int {
        let mut value: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: `value` and `len` are live and `len` is the size of `value`.
        let rc = unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                name,
                (&raw mut value).cast(),
                &raw mut len,
            )
        };
        assert_eq!(rc, 0, "{}", io::Error::last_os_error());
        value
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_route_socket_is_a_raw_netlink_route_socket_subscribed_to_the_five_groups() {
        let fd = open_route_socket().expect("open");
        assert_eq!(sock_opt(&fd, libc::SO_DOMAIN), libc::AF_NETLINK);
        assert_eq!(sock_opt(&fd, libc::SO_TYPE), libc::SOCK_RAW);
        assert_eq!(sock_opt(&fd, libc::SO_PROTOCOL), libc::NETLINK_ROUTE);
        // SAFETY: `addr` and `len` are live and `len` is the size of `addr`.
        let groups = unsafe {
            let mut addr: libc::sockaddr_nl = std::mem::zeroed();
            let mut len = std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t;
            let rc = libc::getsockname(fd.as_raw_fd(), (&raw mut addr).cast(), &raw mut len);
            assert_eq!(rc, 0, "{}", io::Error::last_os_error());
            addr.nl_groups
        };
        // RTMGRP_LINK, RTMGRP_IPV4_IFADDR, RTMGRP_IPV4_ROUTE,
        // RTMGRP_IPV6_IFADDR and RTMGRP_IPV6_ROUTE, from <linux/rtnetlink.h>
        assert_eq!(groups, 0x1 | 0x10 | 0x40 | 0x100 | 0x400, "{groups:#x}");
    }

    // The two failures of `socket(2)` that `open_route_socket` has to tell
    // apart from success, each in a copy of this binary that has had its
    // descriptors arranged first: closing descriptor 0, or lowering the limit
    // on open descriptors, in the shared test process would hit every test
    // running beside this one.
    const SCENARIO: &str = "GTUNNEL_TEST_ROUTE_SOCKET_SCENARIO";
    const THIS_SCENARIO_TEST: &str = "netwatch::tests::the_route_socket_scenarios_run_in_a_child";

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn in_a_child(scenario: &str) {
        let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", THIS_SCENARIO_TEST, "--test-threads=1"])
            .env(SCENARIO, scenario)
            .output()
            .expect("run the scenario alone");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stdout}{stderr}");
        // A filter that matched nothing would pass with nothing proved
        assert!(stdout.contains("1 passed"), "{stdout}");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_route_socket_may_be_descriptor_zero() {
        in_a_child("descriptor-zero");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_route_socket_the_process_has_no_descriptor_for_is_an_error_not_a_descriptor() {
        in_a_child("no-descriptor-left");
    }

    // Does nothing unless a parent test set SCENARIO for it
    #[test]
    fn the_route_socket_scenarios_run_in_a_child() {
        let Some(scenario) = std::env::var_os(SCENARIO) else {
            return;
        };
        match scenario.to_str() {
            Some("descriptor-zero") => {
                // SAFETY: closing the descriptor of the child's own stdin, which
                // nothing here reads
                unsafe { libc::close(0) };
                let fd = open_route_socket().expect("a socket at descriptor 0 is a socket");
                assert_eq!(fd.as_raw_fd(), 0);
            }
            Some("no-descriptor-left") => {
                // SAFETY: `dup`, `close` and `setrlimit` take integers and a
                // pointer to a live `rlimit`
                unsafe {
                    let next = libc::dup(0);
                    assert!(next > 0);
                    libc::close(next);
                    let mut limit: libc::rlimit = std::mem::zeroed();
                    assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit), 0);
                    limit.rlim_cur = next as libc::rlim_t;
                    assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit), 0);
                }
                let err = open_route_socket().expect_err("no descriptor was left");
                assert_eq!(err.raw_os_error(), Some(libc::EMFILE), "{err}");
            }
            other => panic!("no scenario {other:?}"),
        }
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
