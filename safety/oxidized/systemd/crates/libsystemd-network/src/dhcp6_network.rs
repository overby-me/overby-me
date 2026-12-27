//! The socket of the DHCPv6 client.

use std::net::{Ipv6Addr, SocketAddrV6};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use nix::sys::socket::{MsgFlags, SockaddrIn6, sendto};
use sd_basic::Result;
use sd_basic::socket_address::{Sockaddr, bind, setsockopt_int};
use sd_basic::socket_util::socket;

use crate::dhcp6_protocol::{DHCP6_PORT_CLIENT, DHCP6_PORT_SERVER};

pub fn dhcp6_network_bind_udp_socket(ifindex: i32, local_address: Ipv6Addr) -> Result<OwnedFd> {
    #[cfg(test)]
    if let Some(hook) = hook::HOOK.with_borrow(Option::clone) {
        return (hook.bind)(ifindex, local_address);
    }

    let s = socket(
        libc::AF_INET6,
        libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        libc::IPPROTO_UDP,
    )?;
    setsockopt_int(s.as_fd(), libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, 1)?;
    setsockopt_int(s.as_fd(), libc::IPPROTO_IPV6, libc::IPV6_MULTICAST_LOOP, 0)?;
    setsockopt_int(s.as_fd(), libc::SOL_SOCKET, libc::SO_REUSEADDR, 1)?;
    setsockopt_int(s.as_fd(), libc::SOL_SOCKET, libc::SO_TIMESTAMP, 1)?;
    let src = SocketAddrV6::new(local_address, DHCP6_PORT_CLIENT, 0, ifindex as u32);
    bind(s.as_fd(), &Sockaddr::Inet6(src))?;
    Ok(s)
}

pub fn dhcp6_network_send_udp_socket(
    s: BorrowedFd<'_>,
    server_address: Ipv6Addr,
    packet: &[u8],
) -> Result {
    #[cfg(test)]
    if let Some(hook) = hook::HOOK.with_borrow(Option::clone) {
        return (hook.send)(server_address, packet);
    }

    let dest = SockaddrIn6::from(SocketAddrV6::new(server_address, DHCP6_PORT_SERVER, 0, 0));
    sendto(s.as_raw_fd(), packet, &dest, MsgFlags::empty()).map(drop)
}

/// What tests replace the functions of this module with.
#[cfg(test)]
pub(crate) mod hook {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    type Bind = dyn Fn(i32, Ipv6Addr) -> Result<OwnedFd>;
    type Send = dyn Fn(Ipv6Addr, &[u8]) -> Result;

    #[derive(Clone)]
    pub struct Hook {
        pub bind: Rc<Bind>,
        pub send: Rc<Send>,
    }

    thread_local! {
        pub static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }
}
