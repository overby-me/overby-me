//! Parsing of socket addresses that involves interface names, and a few queries through netlink.

use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::in_addr_util::{in_addr_from_string, in_addr_port_ifindex_name_to_string};
use crate::namespace_util::{NamespaceType, namespace_open_by_type};
use crate::parse_util::{parse_ifindex, parse_ip_port, safe_atou};
use crate::socket_label::{SocketListenOptions, socket_address_listen};
use crate::socket_util::{
    IfnameValidFlags, Sockaddr, SocketAddress, bind, ifname_valid, ifname_valid_full,
    netlink_family_from_string, recvmsg_safe, sendmsg_fds, setsockopt_int, socket,
    socket_address_equal, socket_address_family, socket_address_parse_unix,
    socket_address_parse_vsock, socket_address_print, socket_get_cookie, socket_ipv6_is_supported,
};
use crate::stat_util::stat_verify_socket;
use crate::{Errno, Result};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV6};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

fn any_type(sockaddr: Sockaddr) -> SocketAddress {
    SocketAddress {
        sockaddr,
        socket_type: 0,
        protocol: 0,
    }
}

/// Everything `ListenStream=` and the like accept: a path, an abstract name, an `AF_VSOCK`
/// address, a port, or an IP address with a port. The type is left open.
pub fn socket_address_parse(s: &str) -> Result<SocketAddress> {
    for parse in [socket_address_parse_unix, socket_address_parse_vsock] {
        match parse(s) {
            Err(Errno::EPROTO) => {}
            r => return r,
        }
    }
    match parse_ip_port(s) {
        // A number, but not one for a port.
        Err(Errno::ERANGE) => return Err(Errno::ERANGE),
        Ok(port) => {
            let any = if socket_ipv6_is_supported() {
                IpAddr::V6(Ipv6Addr::UNSPECIFIED)
            } else {
                IpAddr::V4(Ipv4Addr::UNSPECIFIED)
            };
            return Ok(any_type(Sockaddr::from_in_addr(any, port)));
        }
        Err(_) => {}
    }
    let a = parse_full(s, true, true, false)?;
    if a.port == 0 {
        return Err(Errno::EINVAL);
    }
    Ok(any_type(match a.address {
        IpAddr::V6(v6) => Sockaddr::Inet6(SocketAddrV6::new(v6, a.port, 0, a.ifindex as u32)),
        IpAddr::V4(_) => Sockaddr::from_in_addr(a.address, a.port),
    }))
}

/// Like [`socket_address_parse`], but `EAFNOSUPPORT` with a warning for IPv6 addresses if the
/// kernel does not support that.
pub fn socket_address_parse_and_warn(s: &str) -> Result<SocketAddress> {
    let a = socket_address_parse(s)?;
    if socket_address_family(&a) == libc::AF_INET6 && !socket_ipv6_is_supported() {
        log_warning!("Binding to IPv6 address not available since kernel does not support IPv6.");
        return Err(Errno::EAFNOSUPPORT);
    }
    Ok(a)
}

/// `family [groups]`, as in `ListenNetlink=`.
pub fn socket_address_parse_netlink(s: &str) -> Result<SocketAddress> {
    let mut p = Some(s);
    let word = extract_first_word(&mut p, None, ExtractFlags::empty())?.ok_or(Errno::EINVAL)?;
    let protocol = netlink_family_from_string(&word)?;
    let groups = p.filter(|p| !p.is_empty()).map_or(Ok(0), safe_atou)?;
    Ok(SocketAddress {
        sockaddr: Sockaddr::Netlink { pid: 0, groups },
        socket_type: libc::SOCK_RAW,
        protocol,
    })
}

pub fn socket_address_is(a: &SocketAddress, s: &str, socket_type: i32) -> bool {
    socket_address_parse(s)
        .is_ok_and(|b| socket_address_equal(a, &SocketAddress { socket_type, ..b }))
}

pub fn socket_address_is_netlink(a: &SocketAddress, s: &str) -> bool {
    socket_address_parse_netlink(s).is_ok_and(|b| socket_address_equal(a, &b))
}

/// Creates a listening socket for an address in text form. `flags` are those of `socket()`.
pub fn make_socket_fd(
    log_level: i32,
    address: &str,
    socket_type: i32,
    flags: i32,
) -> Result<OwnedFd> {
    let a = socket_address_parse(address)
        .map_err(|e| log_error_errno!(e, "Failed to parse socket address \"{address}\""))?;
    let a = SocketAddress { socket_type, ..a };
    let options = SocketListenOptions {
        flags,
        socket_mode: 0o644,
        ..Default::default()
    };
    let fd = socket_address_listen(&a, &options);
    let p = socket_address_print(&a).map_err(|e| log_error_errno!(e, "socket_address_print()"))?;
    match &fd {
        Err(e) => {
            log_error_errno!(*e, "Failed to listen on {p}");
        }
        Ok(_) => log_full!(log_level, "Listening on {p}"),
    }
    fd
}

/// An IP address with everything one can say about a server at it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct InAddrFull {
    pub address: IpAddr,
    /// 0 if not specified.
    pub port: u16,
    /// 0 if not specified.
    pub ifindex: i32,
    pub server_name: Option<String>,
}

impl std::fmt::Display for InAddrFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = self.server_name.as_deref();
        f.pad(&in_addr_port_ifindex_name_to_string(
            self.address,
            self.port,
            self.ifindex,
            name,
        ))
    }
}

/// `address`, `address:port` or `[address]:port`, followed by `%interface` and `#name`. What is
/// not accepted is `EINVAL`, an interface that does not exist `ENODEV`.
fn parse_full(
    s: &str,
    accept_port: bool,
    accept_ifindex: bool,
    accept_name: bool,
) -> Result<InAddrFull> {
    let accept = |yes: bool| if yes { Ok(()) } else { Err(Errno::EINVAL) };

    let (s, server_name) = match s.split_once('#') {
        Some((s, name)) => {
            accept(accept_name && !name.is_empty())?;
            (s, Some(name.to_string()))
        }
        None => (s, None),
    };
    let (s, ifindex) = match s.split_once('%') {
        Some((s, name)) => {
            let flags = IfnameValidFlags::ALTERNATIVE | IfnameValidFlags::NUMERIC;
            accept(accept_ifindex && ifname_valid_full(name, flags))?;
            (s, rtnl_resolve_interface(name)?)
        }
        None => (s, 0),
    };
    let (address, port) = match s.rsplit_once(':') {
        None => (in_addr_from_string(libc::AF_INET, s)?, 0),
        Some((address, port)) if s.starts_with('[') => {
            accept(accept_port)?;
            let address = address[1..].strip_suffix(']').ok_or(Errno::EINVAL)?;
            let port = parse_ip_port(port)?;
            (in_addr_from_string(libc::AF_INET6, address)?, port)
        }
        Some((address, port)) => match in_addr_from_string(libc::AF_INET6, s) {
            Ok(a) => (a, 0),
            Err(_) => {
                accept(accept_port)?;
                (
                    in_addr_from_string(libc::AF_INET, address)?,
                    parse_ip_port(port)?,
                )
            }
        },
    };
    Ok(InAddrFull {
        address,
        port,
        ifindex,
        server_name,
    })
}

pub fn in_addr_port_ifindex_name_from_string_auto(s: &str) -> Result<InAddrFull> {
    parse_full(s, true, true, true)
}

/// Accepts neither interface nor name.
pub fn in_addr_port_from_string_auto(s: &str) -> Result<(IpAddr, u16)> {
    parse_full(s, true, false, false).map(|a| (a.address, a.port))
}

/// Does not accept a port.
pub fn in_addr_ifindex_name_from_string_auto(s: &str) -> Result<InAddrFull> {
    parse_full(s, false, true, true)
}

/// Accepts neither port nor name.
pub fn in_addr_ifindex_from_string_auto(s: &str) -> Result<(IpAddr, i32)> {
    parse_full(s, false, true, false).map(|a| (a.address, a.ifindex))
}

const RTM_GETLINK: u16 = libc::RTM_GETLINK;
const RTM_GETNSID: u16 = 90;
const SOCK_DIAG_BY_FAMILY: u16 = 20;
const NLMSG_HDRLEN: usize = 16;

fn align4(n: usize) -> usize {
    n.next_multiple_of(4)
}

/// Sends one request and returns the first message of the reply that is of interest: its type and
/// its contents. A reply that is an error is returned as such.
fn netlink_call(
    protocol: i32,
    message_type: u16,
    body: &[u8],
    attribute: Option<(u16, &[u8])>,
) -> Result<(u16, Vec<u8>)> {
    let fd = socket(
        libc::AF_NETLINK,
        libc::SOCK_RAW | libc::SOCK_CLOEXEC,
        protocol,
    )?;
    let fd = fd.as_fd();
    let _ = setsockopt_int(fd, libc::SOL_NETLINK, libc::NETLINK_EXT_ACK, 1);
    bind(fd, &Sockaddr::Netlink { pid: 0, groups: 0 })?;

    let mut m = vec![0u8; NLMSG_HDRLEN];
    m.extend_from_slice(body);
    m.resize(align4(m.len()), 0);
    if let Some((attribute_type, data)) = attribute {
        m.extend_from_slice(&(4 + data.len() as u16).to_ne_bytes());
        m.extend_from_slice(&attribute_type.to_ne_bytes());
        m.extend_from_slice(data);
        m.resize(align4(m.len()), 0);
    }
    let len = m.len() as u32;
    m[0..4].copy_from_slice(&len.to_ne_bytes());
    m[4..6].copy_from_slice(&message_type.to_ne_bytes());
    m[6..8].copy_from_slice(&((libc::NLM_F_REQUEST | libc::NLM_F_ACK) as u16).to_ne_bytes());
    m[8..12].copy_from_slice(&1u32.to_ne_bytes());
    sendmsg_fds(
        fd,
        &[&m],
        &[],
        Some(&Sockaddr::Netlink { pid: 0, groups: 0 }),
        0,
    )?;

    loop {
        // Large enough for any single message about a link.
        let mut buf = vec![0u8; 128 * 1024];
        let n = recvmsg_safe(fd, &mut buf, 0, 0)?.size;
        let mut rest = &buf[..n];
        while rest.len() >= NLMSG_HDRLEN {
            let u32_at =
                |i: usize| u32::from_ne_bytes([rest[i], rest[i + 1], rest[i + 2], rest[i + 3]]);
            let len = u32_at(0) as usize;
            let reply_type = u16::from_ne_bytes([rest[4], rest[5]]);
            if len < NLMSG_HDRLEN || len > rest.len() {
                return Err(Errno::EBADMSG);
            }
            if i32::from(reply_type) == libc::NLMSG_ERROR {
                if len < NLMSG_HDRLEN + 4 {
                    return Err(Errno::EBADMSG);
                }
                return match u32_at(NLMSG_HDRLEN) as i32 {
                    // Only the acknowledgment, but no data.
                    0 => Err(Errno::ENODATA),
                    e => Err(Errno::from_raw(-e)),
                };
            }
            if i32::from(reply_type) != libc::NLMSG_NOOP {
                return Ok((reply_type, rest[NLMSG_HDRLEN..len].to_vec()));
            }
            rest = &rest[align4(len).min(rest.len())..];
        }
    }
}

/// Finds an attribute in what follows the fixed part of a message.
fn find_attribute(mut data: &[u8], wanted: u16) -> Option<&[u8]> {
    while data.len() >= 4 {
        let len = usize::from(u16::from_ne_bytes([data[0], data[1]]));
        let kind = u16::from_ne_bytes([data[2], data[3]]) & !(libc::NLA_F_NESTED as u16);
        if len < 4 || len > data.len() {
            return None;
        }
        if kind == wanted {
            return Some(&data[4..len]);
        }
        data = &data[align4(len).min(data.len())..];
    }
    None
}

/// The number of an interface by its name, one of its alternative names, or its number. `ENODEV`
/// if there is none.
pub fn rtnl_resolve_interface(name: &str) -> Result<i32> {
    const IFLA_ALT_IFNAME: u16 = 53;
    let get_link = |ifindex: i32, attribute| -> Result<i32> {
        // struct ifinfomsg, where the index is at offset 4.
        let mut m = [0; 16];
        m[4..8].copy_from_slice(&ifindex.to_ne_bytes());
        let (_, m) = netlink_call(libc::NETLINK_ROUTE, RTM_GETLINK, &m, attribute)?;
        let ifindex = m.get(4..).and_then(|m| m.first_chunk());
        ifindex
            .map(|i| i32::from_ne_bytes(*i))
            .ok_or(Errno::EBADMSG)
    };
    let nul_terminated = [name.as_bytes(), &[0]].concat();
    for (attribute, acceptable) in [
        (libc::IFLA_IFNAME, ifname_valid(name)),
        (
            IFLA_ALT_IFNAME,
            ifname_valid_full(name, IfnameValidFlags::ALTERNATIVE),
        ),
    ] {
        if !acceptable {
            continue;
        }
        match get_link(0, Some((attribute, &nul_terminated))) {
            Err(Errno::ENODEV) => {}
            r => return r,
        }
    }
    get_link(parse_ifindex(name).map_err(|_e| Errno::ENODEV)?, None)
}

pub fn rtnl_resolve_interface_or_warn(name: &str) -> Result<i32> {
    rtnl_resolve_interface(name)
        .map_err(|e| log_error_errno!(e, "Failed to resolve interface \"{name}\""))
}

/// The ID of a network namespace (our own for `None`) as seen from ours. `ENODATA` if it has none.
pub fn netns_get_nsid(netnsfd: Option<BorrowedFd<'_>>) -> Result<u32> {
    const NETNSA_NSID: u16 = 1;
    const NETNSA_FD: u16 = 3;
    let ours;
    let netnsfd = match netnsfd {
        Some(fd) => fd,
        None => {
            ours = namespace_open_by_type(NamespaceType::Net)?;
            ours.as_fd()
        }
    };
    let fd = netnsfd.as_raw_fd().to_ne_bytes();
    // The body is struct rtgenmsg, padded to 4 bytes.
    let (_, m) = netlink_call(
        libc::NETLINK_ROUTE,
        RTM_GETNSID,
        &[0; 4],
        Some((NETNSA_FD, &fd)),
    )?;
    let nsid = m
        .get(4..)
        .and_then(|a| find_attribute(a, NETNSA_NSID))
        .ok_or(Errno::ENXIO)?;
    match nsid.try_into().map(i32::from_ne_bytes) {
        Ok(-1) => Err(Errno::ENODATA),
        Ok(id) => Ok(id as u32),
        Err(_) => Err(Errno::EBADMSG),
    }
}

/// How many connections wait on a listening `AF_UNIX` socket.
pub fn af_unix_get_qlen(fd: BorrowedFd<'_>) -> Result<u32> {
    const NETLINK_SOCK_DIAG: i32 = 4;
    const UDIAG_SHOW_RQLEN: u32 = 0x10;
    const UNIX_DIAG_RQLEN: u16 = 4;

    let st = nix::sys::stat::fstat(fd)?;
    stat_verify_socket(&st)?;
    let cookie = socket_get_cookie(fd)?;
    // struct unix_diag_req: family, protocol and padding, states, inode, show, cookie.
    let mut request = vec![libc::AF_UNIX as u8, 0, 0, 0];
    for field in [
        0,
        st.st_ino as u32,
        UDIAG_SHOW_RQLEN,
        cookie as u32,
        (cookie >> 32) as u32,
    ] {
        request.extend_from_slice(&field.to_ne_bytes());
    }
    let (_, m) = netlink_call(NETLINK_SOCK_DIAG, SOCK_DIAG_BY_FAMILY, &request, None)?;
    // struct unix_diag_msg has 16 bytes. The attribute starts with the length of the receive queue.
    let rqlen = m
        .get(16..)
        .and_then(|a| find_attribute(a, UNIX_DIAG_RQLEN))
        .ok_or(Errno::ENODATA)?;
    let rqueue = rqlen.get(..4).ok_or(Errno::EBADMSG)?;
    Ok(u32::from_ne_bytes([
        rqueue[0], rqueue[1], rqueue[2], rqueue[3],
    ]))
}

#[cfg(test)]
#[path = "tests/socket_netlink.rs"]
mod tests;
