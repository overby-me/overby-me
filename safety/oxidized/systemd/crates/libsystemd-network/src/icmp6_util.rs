use std::net::{Ipv6Addr, SocketAddrV6};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use nix::sys::socket::{MsgFlags, SockaddrIn6, sendto};
use sd_basic::in_addr_util::in6_addr_is_link_local;
use sd_basic::socket_address::{Sockaddr, setsockopt_int};
use sd_basic::socket_util::{
    cmsg_space, recvmsg_safe, socket, socket_bind_to_ifindex, socket_set_recvpktinfo,
};
use sd_basic::time::TripleTimestamp;
use sd_basic::{Errno, Result};

use crate::network_common::triple_timestamp_from_cmsg;
use crate::sd_ndisc_protocol::{
    ND_NEIGHBOR_ADVERT, ND_REDIRECT, ND_ROUTER_ADVERT, ND_ROUTER_SOLICIT,
};
use crate::socket_util::setsockopt;

pub const IN6_ADDR_ALL_ROUTERS_MULTICAST: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 2);
pub const IN6_ADDR_ALL_NODES_MULTICAST: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1);

const ICMP6_FILTER: i32 = 1;

pub fn icmp6_bind(ifindex: i32, is_router: bool) -> Result<OwnedFd> {
    #[cfg(test)]
    if let Some(r) = crate::tests::icmp6_test_util::icmp6_bind(ifindex, is_router) {
        return r;
    }

    let (group, pass): (_, &[u8]) = if is_router {
        (IN6_ADDR_ALL_ROUTERS_MULTICAST, &[ND_ROUTER_SOLICIT])
    } else {
        (
            IN6_ADDR_ALL_NODES_MULTICAST,
            &[ND_ROUTER_ADVERT, ND_NEIGHBOR_ADVERT, ND_REDIRECT],
        )
    };
    // A set bit blocks the type.
    let mut filter = [u32::MAX; 8];
    for t in pass {
        filter[usize::from(t >> 5)] &= !(1 << (t & 31));
    }
    let mreq = libc::ipv6_mreq {
        ipv6mr_multiaddr: libc::in6_addr {
            s6_addr: group.octets(),
        },
        ipv6mr_interface: ifindex as libc::c_uint,
    };

    let s = socket(
        libc::AF_INET6,
        libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        libc::IPPROTO_ICMPV6,
    )?;
    let fd = s.as_fd();
    setsockopt(fd, libc::IPPROTO_ICMPV6, ICMP6_FILTER, &filter)?;
    setsockopt(fd, libc::IPPROTO_IPV6, libc::IPV6_ADD_MEMBERSHIP, &mreq)?;
    // RFC 3315, section 6.7, bullet point 2 may indicate that IPV6_PKTINFO applies to ICMPv6 multicast as well. Experiments indicate
    // otherwise.
    setsockopt_int(fd, libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_IF, ifindex)?;
    setsockopt_int(fd, libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_LOOP, 0)?;
    setsockopt_int(fd, libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_HOPS, 255)?;
    setsockopt_int(fd, libc::IPPROTO_IPV6, libc::IPV6_UNICAST_HOPS, 255)?;
    setsockopt_int(fd, libc::IPPROTO_IPV6, libc::IPV6_RECVHOPLIMIT, 1)?;
    socket_set_recvpktinfo(fd, libc::AF_INET6, true)?;
    setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_TIMESTAMP, 1)?;
    socket_bind_to_ifindex(fd, ifindex)?;
    Ok(s)
}

pub fn icmp6_send(fd: BorrowedFd<'_>, dst: Ipv6Addr, packet: &[u8]) -> Result {
    #[cfg(test)]
    if let Some(r) = crate::tests::icmp6_test_util::icmp6_send(fd, packet) {
        return r;
    }

    let sa = SockaddrIn6::from(SocketAddrV6::new(dst, 0, 0, 0));
    sendto(fd.as_raw_fd(), packet, &sa, MsgFlags::empty()).map(drop)
}

/// Reads a message that has exactly the size of the buffer. Returns the sender, which may be the null address, the interface, or 0
/// if it is not known, and the time.
pub fn icmp6_receive(
    fd: BorrowedFd<'_>,
    buffer: &mut [u8],
) -> Result<(Ipv6Addr, i32, TripleTimestamp)> {
    #[cfg(test)]
    if let Some(r) = crate::tests::icmp6_test_util::icmp6_receive(fd, buffer) {
        return r;
    }

    const CONTROL_SIZE: usize = cmsg_space(size_of::<libc::c_int>())
        + cmsg_space(size_of::<libc::in6_pktinfo>())
        + cmsg_space(size_of::<libc::timeval>())
        + cmsg_space(2 * size_of::<u64>());
    let size = buffer.len();
    let m = recvmsg_safe(fd, buffer, CONTROL_SIZE, libc::MSG_DONTWAIT)?;
    if m.size != size {
        return Err(Errno::EINVAL);
    }
    let Some(Sockaddr::Inet6(sa)) = &m.sender else {
        return Err(Errno::EPFNOSUPPORT);
    };
    let sender = *sa.ip();
    if !in6_addr_is_link_local(sender) && !sender.is_unspecified() {
        return Err(Errno::EADDRNOTAVAIL);
    }

    let hops = m
        .find(libc::IPPROTO_IPV6, libc::IPV6_HOPLIMIT)
        .and_then(|d| d.try_into().ok())
        .map(i32::from_ne_bytes);
    if hops.is_some_and(|h| h != 255) {
        return Err(Errno::EMULTIHOP);
    }
    let ifindex = match m
        .find(libc::IPPROTO_IPV6, libc::IPV6_PKTINFO)
        .map(|d| d.split_first_chunk::<16>())
    {
        Some(Some((_, i))) => i.try_into().map_or(0, i32::from_ne_bytes),
        _ => 0,
    };
    Ok((sender, ifindex, triple_timestamp_from_cmsg(&m)))
}
