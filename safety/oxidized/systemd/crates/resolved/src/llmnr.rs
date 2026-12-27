//! The sockets for Link-Local Multicast Name Resolution, RFC 4795.

use std::os::fd::FromRawFd;

use sd_basic::errno::errno_is_accept_again;
use sd_basic::socket_address::{Sockaddr, bind, setsockopt_int, socket_ipv6_is_enabled};
use sd_basic::socket_util::{
    SOMAXCONN_DELUXE, socket, socket_set_recvpktinfo, socket_set_recvttl, socket_set_ttl,
};
use sd_dns::dns_packet::{dns_packet_validate_query, dns_packet_validate_reply};

use crate::dns_scope::{dns_scope_check_conflicts, dns_scope_process_query};
use crate::dns_stream::{DNS_STREAM_DEFAULT_TIMEOUT_USEC, DnsStreamType, dns_stream_new};
use crate::dns_transaction::dns_transaction_process_reply;
use crate::link::link_get_llmnr_support;
use crate::manager::{manager_find_scope, manager_packet_from_local_address, manager_recv};
use crate::prelude::*;

pub const LLMNR_PORT: u16 = 5355;

/// A socket for one of the multicast protocols while it is set up. Whatever fails is logged.
pub(crate) struct ResponderSocket {
    /// What messages begin with.
    prefix: &'static str,
    protocol: &'static str,
    family: i32,
    fd: OwnedFd,
}

impl ResponderSocket {
    pub(crate) fn new(
        prefix: &'static str,
        protocol: &'static str,
        family: i32,
        type_: i32,
    ) -> Result<Self> {
        let fd = socket(family, type_ | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0)
            .map_err(|r| log_error_errno!(r, "{prefix}: Failed to create socket"))?;
        Ok(Self {
            prefix,
            protocol,
            family,
            fd,
        })
    }

    pub(crate) fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    fn failed(&self, what: &str) -> impl Fn(Errno) -> Errno {
        move |r| log_error_errno!(r, "{}: Failed to {what}", self.prefix)
    }

    /// Sets each option of `IPPROTO_IP` or `IPPROTO_IPV6`, whichever the family has.
    pub(crate) fn set(&self, options: &[(i32, i32, &str)]) -> Result {
        let level = if self.family == AF_INET {
            libc::IPPROTO_IP
        } else {
            libc::IPPROTO_IPV6
        };
        options.iter().try_for_each(|(option, value, name)| {
            setsockopt_int(self.fd(), level, *option, *value)
                .map_err(self.failed(&format!("set {name}")))
        })
    }

    pub(crate) fn bind(&self, port: u16) -> Result {
        let any = if self.family == AF_INET {
            Ipv4Addr::UNSPECIFIED.into()
        } else {
            Ipv6Addr::UNSPECIFIED.into()
        };
        let sa = Sockaddr::from_in_addr(any, port);
        let reuse_address = || {
            setsockopt_int(self.fd(), libc::SOL_SOCKET, libc::SO_REUSEADDR, 1)
                .map_err(self.failed("set SO_REUSEADDR"))
        };

        // First try to bind without SO_REUSEADDR to detect another responder.
        match bind(self.fd(), &sa) {
            // For the case that the user really wants multiple responders.
            Ok(()) => reuse_address(),
            Err(Errno::EADDRINUSE) => {
                log_warning!(
                    "{}: There appears to be another {} responder running, or previously systemd-resolved crashed with some outstanding transfers.",
                    self.prefix,
                    self.protocol
                );

                reuse_address()?;
                bind(self.fd(), &sa).map_err(self.failed("bind socket"))
            }
            Err(r) => Err(self.failed("bind socket")(r)),
        }
    }

    fn listen(&self) -> Result {
        // SAFETY: only takes numbers.
        Errno::result(unsafe { libc::listen(self.fd.as_raw_fd(), SOMAXCONN_DELUXE) })
            .map(drop)
            .map_err(self.failed("listen the stream"))
    }

    /// Hands over the descriptor and what watches it.
    pub(crate) fn watch(
        self,
        m: &mut Manager,
        handler: fn(&mut Manager, BorrowedFd<'_>) -> Result,
        description: &'static str,
    ) -> Result<(Rc<OwnedFd>, SourceId)> {
        let failed = self.prefix;
        let fd = Rc::new(self.fd);
        let watched = fd.clone();
        let source = m
            .event_loop()
            .add_io(
                fd.as_raw_fd(),
                libc::EPOLLIN as u32,
                Rc::new(move |m, _, _| handler(m, watched.as_fd())),
            )
            .map_err(|r| log_error_errno!(r, "{failed}: Failed to create event source"))?;
        m.event_loop().set_description(source, description);
        Ok((fd, source))
    }
}

pub fn manager_llmnr_stop(m: &mut Manager) {
    let event = &mut m.daemon.event;

    event.drop_source(&mut m.llmnr_ipv4_udp_event_source);
    m.llmnr_ipv4_udp_fd = None;

    event.drop_source(&mut m.llmnr_ipv6_udp_event_source);
    m.llmnr_ipv6_udp_fd = None;

    event.drop_source(&mut m.llmnr_ipv4_tcp_event_source);
    m.llmnr_ipv4_tcp_fd = None;

    event.drop_source(&mut m.llmnr_ipv6_tcp_event_source);
    m.llmnr_ipv6_tcp_fd = None;
}

/// Stops LLMNR only when no interface enables it.
pub fn manager_llmnr_maybe_stop(m: &mut Manager) {
    if m.links()
        .iter()
        .any(|l| link_get_llmnr_support(m, l) != ResolveSupport::No)
    {
        return;
    }

    manager_llmnr_stop(m);
}

pub fn manager_llmnr_start(m: &mut Manager) -> Result {
    if m.llmnr_support == ResolveSupport::No {
        return Ok(());
    }

    match open_sockets(m) {
        Err(Errno::EADDRINUSE) => {
            log_warning!(
                "Another LLMNR responder prohibits binding the socket to the same port. Turning off LLMNR support."
            );
            m.llmnr_support = ResolveSupport::No;
            manager_llmnr_stop(m);

            Ok(())
        }
        r => r,
    }
}

fn open_sockets(m: &mut Manager) -> Result {
    manager_llmnr_ipv4_udp_fd(m)?;
    manager_llmnr_ipv4_tcp_fd(m)?;

    if socket_ipv6_is_enabled() {
        manager_llmnr_ipv6_udp_fd(m)?;
        manager_llmnr_ipv6_tcp_fd(m)?;
    }

    Ok(())
}

fn on_llmnr_packet(m: &mut Manager, fd: BorrowedFd<'_>) -> Result {
    let Some(p) = manager_recv(m, fd, DnsProtocol::Llmnr)? else {
        return Ok(());
    };

    if manager_packet_from_local_address(m, &p) {
        return Ok(());
    }

    let Some(scope) = manager_find_scope(m, &p) else {
        log_debug!("Got LLMNR UDP packet on unknown scope. Ignoring.");
        return Ok(());
    };

    if dns_packet_validate_reply(&p) == Ok(true) {
        log_debug!("Got LLMNR UDP reply packet for id {}", p.id());

        dns_scope_check_conflicts(m, &scope, &p);

        if let Some(t) = m.dns_transactions.get(&p.id()).cloned() {
            dns_transaction_process_reply(m, &t, &p, false);
        }
    } else if dns_packet_validate_query(&p) == Ok(true) {
        log_debug!("Got LLMNR UDP query packet for id {}", p.id());

        dns_scope_process_query(m, &scope, None, &p);
    } else {
        log_debug!("Invalid LLMNR UDP packet, ignoring.");
    }

    Ok(())
}

fn set_llmnr_common_socket_options(s: &ResponderSocket) -> Result {
    socket_set_recvpktinfo(s.fd(), s.family, true)
        .and_then(|()| socket_set_recvttl(s.fd(), s.family, true))
        .map_err(s.failed("set common socket options"))
}

fn set_llmnr_common_udp_socket_options(s: &ResponderSocket) -> Result {
    // RFC 4795, section 2.5 recommends setting the TTL of UDP packets to 255.
    socket_set_ttl(s.fd(), s.family, 255).map_err(s.failed("set common UDP socket options"))
}

/// These four open the socket when it is needed for the first time, and return the descriptor, which the manager keeps as well.
pub fn manager_llmnr_ipv4_udp_fd(m: &mut Manager) -> Result<Rc<OwnedFd>> {
    if let Some(fd) = &m.llmnr_ipv4_udp_fd {
        return Ok(fd.clone());
    }

    let s = ResponderSocket::new("LLMNR-IPv4(UDP)", "LLMNR", AF_INET, libc::SOCK_DGRAM)?;
    set_llmnr_common_socket_options(&s)?;
    set_llmnr_common_udp_socket_options(&s)?;
    s.set(&[
        (libc::IP_MULTICAST_TTL, 255, "IP_MULTICAST_TTL"),
        (libc::IP_MULTICAST_LOOP, 1, "IP_MULTICAST_LOOP"),
        // Without the Don't-Fragment bit in the IP header
        (
            libc::IP_MTU_DISCOVER,
            libc::IP_PMTUDISC_DONT,
            "IP_MTU_DISCOVER",
        ),
    ])?;
    s.bind(LLMNR_PORT)?;

    let (fd, source) = s.watch(m, on_llmnr_packet, "llmnr-ipv4-udp")?;
    m.llmnr_ipv4_udp_event_source = Some(source);
    m.llmnr_ipv4_udp_fd = Some(fd.clone());
    Ok(fd)
}

pub fn manager_llmnr_ipv6_udp_fd(m: &mut Manager) -> Result<Rc<OwnedFd>> {
    if let Some(fd) = &m.llmnr_ipv6_udp_fd {
        return Ok(fd.clone());
    }

    let s = ResponderSocket::new("LLMNR-IPv6(UDP)", "LLMNR", AF_INET6, libc::SOCK_DGRAM)?;
    set_llmnr_common_socket_options(&s)?;
    set_llmnr_common_udp_socket_options(&s)?;
    s.set(&[
        // RFC 4795, section 2.5 recommends setting the TTL of UDP packets to 255.
        (libc::IPV6_MULTICAST_HOPS, 255, "IPV6_MULTICAST_HOPS"),
        (libc::IPV6_MULTICAST_LOOP, 1, "IPV6_MULTICAST_LOOP"),
        (libc::IPV6_V6ONLY, 1, "IPV6_V6ONLY"),
    ])?;
    s.bind(LLMNR_PORT)?;

    let (fd, source) = s.watch(m, on_llmnr_packet, "llmnr-ipv6-udp")?;
    m.llmnr_ipv6_udp_event_source = Some(source);
    m.llmnr_ipv6_udp_fd = Some(fd.clone());
    Ok(fd)
}

fn on_llmnr_stream_packet(m: &mut Manager, s: &Rc<DnsStream>, p: &Rc<DnsPacket>) -> Result {
    let Some(scope) = manager_find_scope(m, p) else {
        log_debug!("Got LLMNR TCP packet on unknown scope. Ignoring.");
        return Ok(());
    };

    if dns_packet_validate_query(p) == Ok(true) {
        log_debug!("Got LLMNR TCP query packet for id {}", p.id());

        dns_scope_process_query(m, &scope, Some(s), p);
    } else {
        log_debug!("Invalid LLMNR TCP packet, ignoring.");
    }

    Ok(())
}

fn on_llmnr_stream(m: &mut Manager, fd: BorrowedFd<'_>) -> Result {
    // SAFETY: both pointers may be NULL.
    let cfd = Errno::result(unsafe {
        libc::accept4(
            fd.as_raw_fd(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
        )
    });
    let cfd = match cfd {
        // SAFETY: the descriptor is new and owned by nobody else.
        Ok(cfd) => unsafe { OwnedFd::from_raw_fd(cfd) },
        Err(r) if errno_is_accept_again(r) => return Ok(()),
        Err(r) => return Err(r),
    };

    // We don't configure a "complete" handler here, we rely on the default handler, thus freeing it
    dns_stream_new(
        m,
        DnsStreamType::LlmnrRecv,
        DnsProtocol::Llmnr,
        cfd,
        None,
        on_llmnr_stream_packet,
        None,
        DNS_STREAM_DEFAULT_TIMEOUT_USEC,
    )
    .map(drop)
}

fn set_llmnr_common_tcp_socket_options(s: &ResponderSocket) -> Result {
    // RFC 4795, section 2.5. requires setting the TTL of TCP streams to 1
    socket_set_ttl(s.fd(), s.family, 1).map_err(s.failed("set common TCP socket options"))?;

    // Everybody appears to pick qlen=5, let's do the same here.
    if let Err(r) = setsockopt_int(s.fd(), libc::IPPROTO_TCP, libc::TCP_FASTOPEN, 5) {
        log_debug_errno!(
            r,
            "Failed to enable TCP_FASTOPEN on TCP listening socket, ignoring"
        );
    }

    if let Err(r) = setsockopt_int(s.fd(), libc::IPPROTO_TCP, libc::TCP_NODELAY, 1) {
        log_debug_errno!(r, "Failed to enable TCP_NODELAY mode, ignoring");
    }

    Ok(())
}

pub fn manager_llmnr_ipv4_tcp_fd(m: &mut Manager) -> Result<Rc<OwnedFd>> {
    if let Some(fd) = &m.llmnr_ipv4_tcp_fd {
        return Ok(fd.clone());
    }

    let s = ResponderSocket::new("LLMNR-IPv4(TCP)", "LLMNR", AF_INET, libc::SOCK_STREAM)?;
    set_llmnr_common_socket_options(&s)?;
    set_llmnr_common_tcp_socket_options(&s)?;
    // Without the Don't-Fragment bit in the IP header
    s.set(&[(
        libc::IP_MTU_DISCOVER,
        libc::IP_PMTUDISC_DONT,
        "IP_MTU_DISCOVER",
    )])?;
    s.bind(LLMNR_PORT)?;
    s.listen()?;

    let (fd, source) = s.watch(m, on_llmnr_stream, "llmnr-ipv4-tcp")?;
    m.llmnr_ipv4_tcp_event_source = Some(source);
    m.llmnr_ipv4_tcp_fd = Some(fd.clone());
    Ok(fd)
}

pub fn manager_llmnr_ipv6_tcp_fd(m: &mut Manager) -> Result<Rc<OwnedFd>> {
    if let Some(fd) = &m.llmnr_ipv6_tcp_fd {
        return Ok(fd.clone());
    }

    let s = ResponderSocket::new("LLMNR-IPv6(TCP)", "LLMNR", AF_INET6, libc::SOCK_STREAM)?;
    s.set(&[(libc::IPV6_V6ONLY, 1, "IPV6_V6ONLY")])?;
    set_llmnr_common_socket_options(&s)?;
    set_llmnr_common_tcp_socket_options(&s)?;
    s.bind(LLMNR_PORT)?;
    s.listen()?;

    let (fd, source) = s.watch(m, on_llmnr_stream, "llmnr-ipv6-tcp")?;
    m.llmnr_ipv6_tcp_event_source = Some(source);
    m.llmnr_ipv6_tcp_fd = Some(fd.clone());
    Ok(fd)
}
