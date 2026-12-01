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

// Only the tests reach the parsers until the supervisor watches for changes
#![cfg_attr(not(test), allow(dead_code))]

/// Constants from `<net/route.h>` (macOS). Kept local so the parser compiles
/// on every platform; a macOS-only test checks each against `libc`.
mod darwin {
    pub const RTM_ADD: u8 = 0x1;
    pub const RTM_DELETE: u8 = 0x2;
    pub const RTM_CHANGE: u8 = 0x3;
    pub const RTM_NEWADDR: u8 = 0xc;
    pub const RTM_DELADDR: u8 = 0xd;
    pub const RTM_IFINFO: u8 = 0xe;
    pub const RTF_UP: i32 = 0x1;
    pub const RTF_GATEWAY: i32 = 0x2;
    pub const RTF_HOST: i32 = 0x4;
    pub const RTF_STATIC: i32 = 0x800;
    pub const RTF_WASCLONED: i32 = 0x20000;
    /// `rtm_msglen` (u16), `rtm_version` (u8), `rtm_type` (u8): the prefix
    /// every message on the socket shares, `ifa_msghdr` and `if_msghdr` too
    pub const PREFIX: usize = 4;
}

/// Constants from `<linux/netlink.h>` and `<linux/rtnetlink.h>`, local for the
/// same reason; a Linux-only test checks each against `libc`.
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

fn read_u32(buf: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

fn read_i32(buf: &[u8], at: usize) -> Option<i32> {
    Some(i32::from_ne_bytes(buf.get(at..at + 4)?.try_into().ok()?))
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
