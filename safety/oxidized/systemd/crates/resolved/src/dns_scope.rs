//! A scope is where names can be looked up: all of classic DNS as the system or a link or a delegate has it, or one of the
//! multicast protocols on one link and with one address family.

use std::collections::HashMap;
use std::io::Write;

use sd_basic::af_list::af_to_name;
use sd_basic::errno::errno_is_disconnect;
use sd_basic::hostname_util::{
    is_dns_proxy_stub_hostname, is_dns_stub_hostname, is_gateway_hostname, is_localhost,
    is_outbound_hostname,
};
use sd_basic::in_addr_util::{
    in_addr_family, in_addr_is_link_local, in_addr_is_localhost, in_addr_is_null,
    in_addr_prefix_covers,
};
use sd_basic::random_util::{random_u64, random_u64_range};
use sd_basic::socket_address::{Sockaddr, connect, setsockopt_int};
use sd_basic::socket_util::{
    socket, socket_bind_to_ifindex, socket_get_mtu, socket_set_recverr, socket_set_recvfragsize,
    socket_set_recvpktinfo, socket_set_ttl, socket_set_unicast_if,
};
use sd_basic::string_table;
use sd_basic::time::RateLimit;
use sd_dns::dns_answer::{
    DnsAnswerFlags, dns_answer_add, dns_answer_new, dns_answer_order_by_scope,
};
use sd_dns::dns_domain::{
    dns_name_address, dns_name_count_labels, dns_name_dont_resolve, dns_name_endswith,
    dns_name_equal, dns_name_is_root, dns_name_is_single_label,
};
use sd_dns::dns_packet::{
    DNS_PACKET_HEADER_SIZE, DNS_PACKET_SIZE_MAX, DNS_PACKET_UNICAST_SIZE_MAX, DNS_RCODE_SUCCESS,
    LLMNR_MULTICAST_IPV4_ADDRESS, LLMNR_MULTICAST_IPV6_ADDRESS, MDNS_MULTICAST_IPV4_ADDRESS,
    MDNS_MULTICAST_IPV6_ADDRESS, dns_packet_append_answer, dns_packet_append_key,
    dns_packet_append_question, dns_packet_append_rr, dns_packet_extract, dns_packet_make_flags,
    dns_packet_new, sd_resolved_flags_make, udp_header_size,
};
use sd_dns::dns_question::{dns_question_first_key, dns_question_first_name};
use sd_dns::dns_rr::{
    DnsRData, dns_resource_key_is_address, dns_resource_key_is_dnssd_ptr,
    dns_resource_key_is_dnssd_two_label_ptr, dns_resource_key_new, dns_resource_record_new_full,
};
use sd_dns::dns_type::*;
use sd_dns::resolved_def::*;
use sd_varlink::json::{Builder, Value};

use crate::dns_browse_services::dns_browse_services_purge;
use crate::dns_cache::{
    DnsCache, dns_cache_check_conflicts, dns_cache_dump, dns_cache_dump_to_json, dns_cache_flush,
    dns_cache_is_empty,
};
use crate::dns_delegate::{dns_delegate_get_dns_server, dns_delegate_next_dns_server};
use crate::dns_query::{
    DnsQueryCandidate, dns_query_candidate_unref, dns_query_question_for_protocol,
};
use crate::dns_server::{
    dns_server_ifindex, dns_server_is_fallback, dns_server_port, manager_get_dns_server,
    manager_next_dns_server,
};
use crate::dns_stream::{dns_stream_queued, dns_stream_ref, dns_stream_write_packet};
use crate::dns_synthesize::shall_synthesize_own_hostname_rrs;
use crate::dns_transaction::{dns_transaction_complete, dns_transaction_free};
use crate::dns_zone::{
    DnsZone, DnsZoneItemState, MDNS_DEFAULT_TTL, dns_zone_check_conflicts, dns_zone_contains_name,
    dns_zone_dump, dns_zone_flush, dns_zone_is_empty, dns_zone_lookup, dns_zone_put,
    dns_zone_remove_rr, dns_zone_remove_rrs_by_key, dns_zone_verify_conflicts,
};
use crate::link::{
    link_get_dns_over_tls_mode, link_get_dns_server, link_get_dnssec_mode, link_next_dns_server,
};
use crate::llmnr::{LLMNR_PORT, manager_llmnr_ipv4_udp_fd, manager_llmnr_ipv6_udp_fd};
use crate::manager::{
    manager_find_link_address, manager_find_mtu, manager_get_dns_over_tls_mode,
    manager_get_dnssec_mode, manager_is_own_hostname, manager_next_dnssd_names,
    manager_packet_from_local_address, manager_routable, manager_send, manager_write,
    socket_disable_pmtud,
};
use crate::mdns::{MDNS_ANNOUNCE_DELAY, MDNS_PORT, manager_mdns_ipv4_fd, manager_mdns_ipv6_fd};
use crate::prelude::*;
use crate::timeouts::LLMNR_JITTER_INTERVAL_USEC;

const MULTICAST_RATELIMIT_INTERVAL_USEC: Usec = USEC_PER_SEC;
const MULTICAST_RATELIMIT_BURST: u32 = 1000;

/// After how much time to repeat LLMNR requests, see RFC 4795 Section 7
const MULTICAST_RESEND_TIMEOUT_MIN_USEC: Usec = 100 * USEC_PER_MSEC;
const MULTICAST_RESEND_TIMEOUT_MAX_USEC: Usec = USEC_PER_SEC;

/// How much a scope is responsible for a name, compared by size.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DnsScopeMatch {
    No,
    LastResort,
    Maybe,
    /// With the number of labels that match, at most `DNS_N_LABELS_MAX`.
    Yes(u32),
}

string_table! {
    pub enum DnsScopeOrigin { Global = "global", Link = "link", Delegate = "delegate" }
}

pub struct DnsScope {
    pub origin: DnsScopeOrigin,

    pub protocol: DnsProtocol,
    pub family: i32,

    /// As the link or the manager had it when the scope was made.
    pub dnssec_mode: Cell<DnssecMode>,
    pub dns_over_tls_mode: Cell<DnsOverTlsMode>,

    pub link: Option<Rc<Link>>,
    pub delegate: Option<Rc<DnsDelegate>>,

    /// Its functions do not need the manager, so that it can be borrowed for each of them.
    pub cache: RefCell<DnsCache>,
    pub zone: DnsZone,

    pub conflict_queue: RefCell<IndexMap<Rc<DnsResourceKey>, Rc<DnsResourceRecord>>>,
    pub conflict_event_source: Cell<Option<SourceId>>,

    pub announce_event_source: Cell<Option<SourceId>>,

    pub mdns_goodbye_event_source: Cell<Option<SourceId>>,

    pub ratelimit: RefCell<RateLimit>,

    pub resend_timeout: Cell<Usec>,
    pub max_rtt: Cell<Usec>,

    pub query_candidates: List<DnsQueryCandidate>,

    /// All transactions, with those that ask for the same key but have other flags. The latest is the first one.
    pub transactions_by_key: RefCell<HashMap<Rc<DnsResourceKey>, Vec<Rc<DnsTransaction>>>>,
    pub transactions: List<DnsTransaction>,

    pub announced: Cell<bool>,
}

impl DnsScope {
    /// Not in the list of the manager, and in no multicast group. [`dns_scope_new`] starts from here.
    pub fn with_defaults(
        origin: DnsScopeOrigin,
        link: Option<&Rc<Link>>,
        delegate: Option<&Rc<DnsDelegate>>,
        protocol: DnsProtocol,
        family: i32,
    ) -> Self {
        Self {
            origin,
            protocol,
            family,
            dnssec_mode: Cell::new(DnssecMode::No),
            dns_over_tls_mode: Cell::new(DnsOverTlsMode::No),
            link: link.cloned(),
            delegate: delegate.cloned(),
            cache: RefCell::default(),
            zone: DnsZone::default(),
            conflict_queue: RefCell::default(),
            conflict_event_source: Cell::new(None),
            announce_event_source: Cell::new(None),
            mdns_goodbye_event_source: Cell::new(None),
            // Enforce ratelimiting for the multicast protocols
            ratelimit: RefCell::new(RateLimit::new(
                MULTICAST_RATELIMIT_INTERVAL_USEC,
                MULTICAST_RATELIMIT_BURST,
            )),
            resend_timeout: Cell::new(MULTICAST_RESEND_TIMEOUT_MIN_USEC),
            max_rtt: Cell::new(0),
            query_candidates: List::default(),
            transactions_by_key: RefCell::default(),
            transactions: List::default(),
            announced: Cell::new(false),
        }
    }
}

fn log_scope(what: &str, s: &DnsScope) {
    log_debug!(
        "{what} scope on link {}, protocol {}, family {}, origin {}, delegate {}",
        s.link
            .as_ref()
            .map_or_else(|| Rc::from("*"), |l| l.ifname()),
        s.protocol,
        af_to_name(s.family)
            .filter(|_| s.family != AF_UNSPEC)
            .unwrap_or("*"),
        s.origin,
        s.delegate.as_ref().map_or("n/a", |d| &d.id)
    );
}

/// # Panics
/// If a link or a delegate does not go with the origin.
#[expect(clippy::panic_in_result_fn, reason = "C asserts these as well")]
pub fn dns_scope_new(
    m: &mut Manager,
    origin: DnsScopeOrigin,
    link: Option<&Rc<Link>>,
    delegate: Option<&Rc<DnsDelegate>>,
    protocol: DnsProtocol,
    family: i32,
) -> Result<Rc<DnsScope>> {
    assert_eq!(
        link.is_some(),
        origin == DnsScopeOrigin::Link,
        "only a scope of a link has one"
    );
    assert_eq!(
        delegate.is_some(),
        origin == DnsScopeOrigin::Delegate,
        "only a scope of a delegate has one"
    );

    let s = Rc::new(DnsScope::with_defaults(
        origin, link, delegate, protocol, family,
    ));
    s.cache.borrow_mut().cache_max = m.cache_max[protocol as usize];

    if protocol == DnsProtocol::Dns {
        // This is done only here: later changes of the setting do not matter for an existing scope.
        let (dnssec_mode, dns_over_tls_mode) = match link {
            Some(l) => (link_get_dnssec_mode(m, l), link_get_dns_over_tls_mode(m, l)),
            None => (manager_get_dnssec_mode(m), manager_get_dns_over_tls_mode(m)),
        };
        s.dnssec_mode.set(dnssec_mode);
        s.dns_over_tls_mode.set(dns_over_tls_mode);
    }

    m.dns_scopes.prepend(&s);

    let _ = dns_scope_llmnr_membership(m, &s, true);
    let _ = dns_scope_mdns_membership(m, &s, true);

    log_scope("New", &s);

    Ok(s)
}

fn dns_scope_abort_transactions(m: &mut Manager, s: &Rc<DnsScope>) {
    while let Some(t) = s.transactions.first() {
        // It must not go away while it is completed.
        t.block_gc.set(t.block_gc.get() + 1);
        if t.state.get().is_live() {
            dns_transaction_complete(m, &t, DnsTransactionState::Aborted);
        }
        t.block_gc.set(t.block_gc.get() - 1);

        dns_transaction_free(m, &t);
    }
}

pub fn dns_scope_free(m: &mut Manager, s: &Rc<DnsScope>) {
    log_scope("Removing", s);

    let _ = dns_scope_llmnr_membership(m, s, false);
    let _ = dns_scope_mdns_membership(m, s, false);
    dns_scope_abort_transactions(m, s);

    while let Some(c) = s.query_candidates.first() {
        dns_query_candidate_unref(m, c);
    }

    s.transactions_by_key.take();

    s.conflict_queue.take();
    event_source_disable_unref(m.event_loop(), &s.conflict_event_source);

    event_source_disable_unref(m.event_loop(), &s.announce_event_source);

    event_source_disable_unref(m.event_loop(), &s.mdns_goodbye_event_source);

    dns_cache_flush(&mut s.cache.borrow_mut());
    dns_zone_flush(m, &s.zone);

    // Clear records of mDNS service browse subscriber, since cache has been flushed
    dns_browse_services_purge(m, s.family);

    m.dns_scopes.remove(s);
}

pub fn dns_scope_get_dns_server(m: &mut Manager, s: &Rc<DnsScope>) -> Option<Rc<DnsServer>> {
    if s.protocol != DnsProtocol::Dns {
        return None;
    }

    if let Some(l) = &s.link {
        link_get_dns_server(m, l)
    } else if let Some(d) = &s.delegate {
        dns_delegate_get_dns_server(m, d)
    } else {
        manager_get_dns_server(m)
    }
}

pub fn dns_scope_get_n_dns_servers(m: &Manager, s: &DnsScope) -> usize {
    if s.protocol != DnsProtocol::Dns {
        return 0;
    }

    if let Some(l) = &s.link {
        l.dns_servers.len()
    } else if let Some(d) = &s.delegate {
        d.dns_servers.len()
    } else {
        m.n_dns_servers()
    }
}

/// Changes to the next DNS server in the list. With `if_current` it does so only if that is still the current one.
pub fn dns_scope_next_dns_server(
    m: &mut Manager,
    s: &Rc<DnsScope>,
    if_current: Option<&Rc<DnsServer>>,
) {
    if s.protocol != DnsProtocol::Dns {
        return;
    }

    if let Some(l) = &s.link {
        link_next_dns_server(m, l, if_current);
    } else if let Some(d) = &s.delegate {
        dns_delegate_next_dns_server(m, d, if_current);
    } else {
        manager_next_dns_server(m, if_current);
    }
}

pub fn dns_scope_packet_received(s: &DnsScope, rtt: Usec) {
    if rtt <= s.max_rtt.get() {
        return;
    }

    s.max_rtt.set(rtt);
    s.resend_timeout.set(
        MULTICAST_RESEND_TIMEOUT_MIN_USEC
            .max(rtt.saturating_mul(2))
            .min(MULTICAST_RESEND_TIMEOUT_MAX_USEC),
    );
}

pub fn dns_scope_packet_lost(s: &DnsScope, usec: Usec) {
    if s.resend_timeout.get() <= usec {
        s.resend_timeout
            .set((s.resend_timeout.get() * 2).min(MULTICAST_RESEND_TIMEOUT_MAX_USEC));
    }
}

/// The link of a multicast scope, which always has one.
fn multicast_ifindex(s: &DnsScope) -> Result<i32> {
    s.link.as_ref().map(|l| l.ifindex).ok_or(Errno::EINVAL)
}

fn dns_scope_emit_one(
    m: &mut Manager,
    s: &DnsScope,
    fd: Option<BorrowedFd<'_>>,
    family: i32,
    p: &DnsPacket,
) -> Result {
    let family = if family == AF_UNSPEC {
        s.family
    } else {
        family
    };
    if family == AF_UNSPEC {
        return Err(Errno::EAFNOSUPPORT);
    }

    match s.protocol {
        DnsProtocol::Dns => {
            let fd = fd.ok_or(Errno::EBADF)?;

            // Classic DNS only allows one question per packet
            if p.qdcount() > 1 {
                return Err(Errno::EOPNOTSUPP);
            }

            if p.size() > DNS_PACKET_UNICAST_SIZE_MAX {
                return Err(Errno::EMSGSIZE);
            }

            // Determine the local most accurate MTU
            let mut mtu = match &s.link {
                Some(l) => l.mtu.get(),
                None => manager_find_mtu(m),
            } as usize;

            // Acquire the socket's PMDU MTU. ENOTCONN is for one that has no information yet.
            let socket_mtu = match socket_get_mtu(fd, family) {
                Ok(mtu) => mtu,
                Err(r) if errno_is_disconnect(r) => 0,
                Err(r) => return Err(log_debug_errno!(r, "Failed to read socket MTU")),
            };

            // Determine the appropriate UDP header size
            let udp_size = udp_header_size(family)?;
            let min_mtu = udp_size + DNS_PACKET_HEADER_SIZE;

            log_debug!(
                "Emitting UDP, link MTU is {mtu}, socket MTU is {socket_mtu}, minimal MTU is {min_mtu}"
            );

            // Clamp by the kernel's idea of the (path) MTU
            if socket_mtu != 0 {
                mtu = mtu.min(socket_mtu);
            }

            // Put a lower limit, in case all MTU data we acquired was rubbish
            mtu = mtu.max(min_mtu);

            // The caller tries TCP instead then.
            if udp_size + p.size() > mtu {
                return Err(Errno::EMSGSIZE);
            }

            manager_write(m, fd, p)
        }

        DnsProtocol::Llmnr => {
            if p.qdcount() > 1 {
                return Err(Errno::EOPNOTSUPP);
            }

            if !s.ratelimit.borrow_mut().below() {
                return Err(Errno::EBUSY);
            }

            let (addr, fd) = match family {
                AF_INET => (
                    LLMNR_MULTICAST_IPV4_ADDRESS.into(),
                    manager_llmnr_ipv4_udp_fd(m)?,
                ),
                AF_INET6 => (
                    LLMNR_MULTICAST_IPV6_ADDRESS.into(),
                    manager_llmnr_ipv6_udp_fd(m)?,
                ),
                _ => return Err(Errno::EAFNOSUPPORT),
            };

            let ifindex = multicast_ifindex(s)?;
            manager_send(m, fd.as_fd(), ifindex, addr, LLMNR_PORT, None, p)
        }

        DnsProtocol::Mdns => {
            if !s.ratelimit.borrow_mut().below() {
                return Err(Errno::EBUSY);
            }

            let (multicast, fd) = match family {
                AF_INET => (MDNS_MULTICAST_IPV4_ADDRESS.into(), manager_mdns_ipv4_fd(m)?),
                AF_INET6 => (MDNS_MULTICAST_IPV6_ADDRESS.into(), manager_mdns_ipv6_fd(m)?),
                _ => return Err(Errno::EAFNOSUPPORT),
            };
            let addr = p
                .destination
                .filter(|a| !in_addr_is_null(*a))
                .unwrap_or(multicast);
            let port = match p.destination_port {
                0 => MDNS_PORT,
                port => port,
            };

            let ifindex = multicast_ifindex(s)?;
            manager_send(m, fd.as_fd(), ifindex, addr, port, None, p)
        }
    }
}

/// `fd` is for classic DNS only, the other protocols have sockets of their own. `af` can be `AF_UNSPEC`. The packet is shared,
/// hence it is up to who links several with `set_more()` to set the TC bit in all but the last one.
///
/// # Panics
/// If the packet is one of another protocol, or if there is a socket for one of the others, or none for classic DNS.
#[expect(
    clippy::panic_in_result_fn,
    reason = "C asserts these as well, and they are about packets that we made"
)]
pub fn dns_scope_emit_udp(
    m: &mut Manager,
    s: &Rc<DnsScope>,
    fd: Option<BorrowedFd<'_>>,
    af: i32,
    p: &DnsPacket,
) -> Result {
    assert_eq!(p.protocol, s.protocol, "the packet is not for this scope");
    assert_eq!(
        s.protocol == DnsProtocol::Dns,
        fd.is_some(),
        "only classic DNS has a socket of its own"
    );

    dns_scope_emit_one(m, s, fd, af, p)?;

    let mut more = p.more();
    debug_assert!(
        more.is_none() || p.protocol == DnsProtocol::Mdns && p.tc(),
        "a packet that others follow has to be of mDNS, with the TC bit"
    );
    while let Some(p) = more {
        dns_scope_emit_one(m, s, fd, af, &p)?;
        more = p.more();
    }

    Ok(())
}

fn dns_scope_socket(
    m: &Manager,
    s: &DnsScope,
    type_: i32,
    address: Option<IpAddr>,
    server: Option<&Rc<DnsServer>>,
    port: u16,
    ret_socket_address: Option<&mut Option<Sockaddr>>,
) -> Result<OwnedFd> {
    let (address, ifindex) = match (address, server) {
        (None, Some(server)) => (server.address, dns_server_ifindex(server)),
        (Some(address), None) => (address, dns_scope_ifindex(s)),
        _ => return Err(Errno::EINVAL),
    };
    let family = in_addr_family(address);
    let mut sa = Sockaddr::from_in_addr(address, port);
    if let Sockaddr::Inet6(sa) = &mut sa {
        sa.set_scope_id(ifindex as u32);
    }

    let owned = socket(family, type_ | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0)?;
    let fd = owned.as_fd();

    if type_ == libc::SOCK_STREAM {
        setsockopt_int(fd, libc::IPPROTO_TCP, libc::TCP_NODELAY, 1)?;
    }

    if let Some(d) = &s.delegate
        && d.fwmark.get() > 0
    {
        setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_MARK, d.fwmark.get() as i32)
            .map_err(|r| log_debug_errno!(r, "Failed to set firewall mark on DNS socket"))?;
    }

    let addr_is_nonlocal = s.link.is_some()
        && manager_find_link_address(m, address).is_none()
        && !in_addr_is_localhost(address);

    if addr_is_nonlocal && ifindex != 0 {
        // Linux delivers packets for addresses of the local host directly, and refuses with EHOSTUNREACH to send them out of
        // an interface, hence this is not for them.
        socket_set_unicast_if(fd, family, ifindex)?;
    }

    if s.protocol == DnsProtocol::Llmnr {
        // RFC 4795, section 2.5 requires the TTL to be set to 1
        socket_set_ttl(fd, family, 1)?;
    }

    if type_ == libc::SOCK_DGRAM {
        // For feedback by ICMP errors, see the discussion in #10345.
        socket_set_recverr(fd, family, true)?;

        socket_set_recvpktinfo(fd, family, true)?;

        // Turn off path MTU discovery for security reasons
        if let Err(r) = socket_disable_pmtud(fd, family) {
            log_debug_errno!(r, "Failed to disable UDP PMTUD, ignoring");
        }

        // Learn about fragmentation taking place
        if let Err(r) = socket_set_recvfragsize(fd, family, true) {
            log_debug_errno!(r, "Failed to enable fragment size reception, ignoring");
        }
    }

    if let Some(ret) = ret_socket_address {
        *ret = Some(sa);
    } else {
        // Older kernels look at the interface that a socket is bound to when they choose the route in connect(), and not at
        // IP_UNICAST_IF. We do not want anything else that binding means, hence it is undone right after that.
        if addr_is_nonlocal {
            socket_bind_to_ifindex(fd, ifindex)?;
        }

        match connect(fd, &sa) {
            Err(r) if r != Errno::EINPROGRESS => return Err(r),
            _ => (),
        }

        if addr_is_nonlocal {
            socket_bind_to_ifindex(fd, 0)?;
        }
    }

    Ok(owned)
}

pub fn dns_scope_socket_udp(
    m: &mut Manager,
    s: &Rc<DnsScope>,
    server: &Rc<DnsServer>,
) -> Result<OwnedFd> {
    dns_scope_socket(
        m,
        s,
        libc::SOCK_DGRAM,
        None,
        Some(server),
        dns_server_port(server),
        None,
    )
}

/// Either `address` or `server`. The socket is connected already unless there is a `ret_socket_address` to be filled in. TCP Fast
/// Open needs that, to send the first data with the first packet.
pub fn dns_scope_socket_tcp(
    m: &mut Manager,
    s: &Rc<DnsScope>,
    address: Option<IpAddr>,
    server: Option<&Rc<DnsServer>>,
    port: u16,
    ret_socket_address: Option<&mut Option<Sockaddr>>,
) -> Result<OwnedFd> {
    dns_scope_socket(
        m,
        s,
        libc::SOCK_STREAM,
        address,
        server,
        port,
        ret_socket_address,
    )
}

/// `dns_name_endswith()` of a name that may be invalid, in which case it does not.
fn endswith(domain: &str, suffix: &str) -> bool {
    dns_name_endswith(domain, suffix) == Ok(true)
}

fn match_link_local_reverse_lookups(domain: &str) -> Option<DnsScopeMatch> {
    if endswith(domain, "254.169.in-addr.arpa") {
        return Some(DnsScopeMatch::Yes(4));
    }

    [
        "8.e.f.ip6.arpa",
        "9.e.f.ip6.arpa",
        "a.e.f.ip6.arpa",
        "b.e.f.ip6.arpa",
    ]
    .into_iter()
    .any(|suffix| endswith(domain, suffix))
    .then_some(DnsScopeMatch::Yes(5))
}

/// The scope is relevant for the reverse domain of an address in a subnet of its link. With `exclude_own` it is not for our own
/// addresses, which are not to be looked up by LLMNR or mDNS, but synthesized.
fn match_subnet_reverse_lookups(
    s: &DnsScope,
    domain: &str,
    exclude_own: bool,
) -> Option<DnsScopeMatch> {
    let link = s.link.as_ref()?;

    let ia = dns_name_address(domain)
        .inspect_err(|r| {
            log_debug_errno!(
                *r,
                "Failed to determine whether '{domain}' is an address domain"
            );
        })
        .ok()??;

    // Don't look for IPv4 addresses on LLMNR/mDNS over IPv6 and vice versa
    if s.family != AF_UNSPEC && in_addr_family(ia) != s.family {
        return None;
    }

    if in_addr_is_null(ia) {
        return Some(DnsScopeMatch::No);
    }

    for a in link.addresses.to_vec() {
        if in_addr_family(a.in_addr) != in_addr_family(ia) {
            continue;
        }

        // Equals our own address? nah, let's not use this scope. The local synthesizer will pick it up for us.
        if exclude_own && a.in_addr == ia {
            return Some(DnsScopeMatch::No);
        }

        // The prefix length is not known.
        if a.prefixlen.get() == u8::MAX {
            continue;
        }

        // Don't send mDNS queries for the IPv4 broadcast address
        if ia.is_ipv4() && a.in_addr_broadcast.get() == Some(ia) {
            return Some(DnsScopeMatch::No);
        }

        // No label matches, so that this has the same priority as a DNS scope with "." as routing domain.
        if in_addr_prefix_covers(a.in_addr, a.prefixlen.get(), ia) {
            return Some(DnsScopeMatch::Yes(0));
        }
    }

    None
}

// https://www.iana.org/assignments/special-use-domain-names/special-use-domain-names.xhtml
// https://www.iana.org/assignments/locally-served-dns-zones/locally-served-dns-zones.xhtml
/// RFC 9462, section 6.4: `_dns.resolver.arpa` has only SVCB records, and all others below `resolver.arpa` none at all.
fn dns_refuse_special_use_domain(domain: &str, question: &DnsQuestion) -> bool {
    if dns_name_equal(domain, "_dns.resolver.arpa") == Ok(true) {
        return !question.keys().any(|t| t.type_ == DNS_TYPE_SVCB);
    }

    endswith(domain, "resolver.arpa")
}

/// Whether this is a scope to look up the domain in, which may be a name without any search domain after it. The caller only
/// uses the scopes with the largest number in `Yes`, or if there are none those with `Maybe`, and then those with `LastResort`.
pub fn dns_scope_good_domain(
    m: &mut Manager,
    s: &Rc<DnsScope>,
    q: &Rc<DnsQuery>,
    query_flags: u64,
) -> DnsScopeMatch {
    let question = dns_query_question_for_protocol(q, s.protocol);
    let Some(domain) = dns_question_first_name(&question) else {
        return DnsScopeMatch::No;
    };

    if q.ifindex != 0 && dns_scope_ifindex(s) != q.ifindex {
        return DnsScopeMatch::No;
    }

    if sd_resolved_flags_make(Some(s.protocol), s.family, false, false) & q.flags.get() == 0 {
        return DnsScopeMatch::No;
    }

    // Never resolve any loopback hostname or IP address via DNS, LLMNR or mDNS. Instead, always rely on synthesized RRs for
    // these.
    if is_localhost(domain)
        || endswith(domain, "127.in-addr.arpa")
        || dns_name_equal(
            domain,
            "1.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.ip6.arpa",
        ) == Ok(true)
    {
        return DnsScopeMatch::No;
    }

    // Never respond to some of the domains listed in RFC6303 + RFC6761
    if dns_name_dont_resolve(domain) {
        return DnsScopeMatch::No;
    }

    // Avoid asking invalid questions of some special use domains
    if dns_refuse_special_use_domain(domain, &question) {
        return DnsScopeMatch::No;
    }

    // Never go to network for the _gateway, _outbound, _localdnsstub, _localdnsproxy domain: they're something special,
    // synthesized locally.
    if is_gateway_hostname(domain)
        || is_outbound_hostname(domain)
        || is_dns_stub_hostname(domain)
        || is_dns_proxy_stub_hostname(domain)
    {
        return DnsScopeMatch::No;
    }

    // Don't look up the local host name via the network, unless user turned off local synthesis of it
    if manager_is_own_hostname(m, domain) != Ok(false) && shall_synthesize_own_hostname_rrs() {
        return DnsScopeMatch::No;
    }

    // Never send SOA or NS or DNSSEC request to LLMNR, where they make little sense.
    if !dns_question_types_suitable_for_protocol(&question, s.protocol) {
        return DnsScopeMatch::No;
    }

    if s.protocol == DnsProtocol::Dns {
        return good_domain_dns(m, s, &question, domain, query_flags);
    }

    if let Some(r) = match_link_local_reverse_lookups(domain)
        .or_else(|| match_subnet_reverse_lookups(s, domain, true))
    {
        return r;
    }

    if s.family == AF_INET && endswith(domain, "in-addr.arpa")
        || s.family == AF_INET6 && endswith(domain, "ip6.arpa")
    {
        return DnsScopeMatch::LastResort;
    }

    // mDNS resolves names ending in .local only, and LLMNR single label names only. "local" itself is for neither: it is the
    // top-level domain of mDNS after all. We are authoritative for one label in both cases, so that a "." route on some other
    // scope does not pull all traffic away from us. If people want that they should turn off LLMNR on the link.
    let ours = if s.protocol == DnsProtocol::Mdns {
        endswith(domain, "local")
    } else {
        dns_name_is_single_label(domain)
    };
    if ours
        && dns_name_equal(domain, "local") == Ok(false)
        // Never resolve the local hostname.
        && manager_is_own_hostname(m, domain) != Ok(true)
    {
        return DnsScopeMatch::Yes(1);
    }

    DnsScopeMatch::No
}

fn good_domain_dns(
    m: &mut Manager,
    s: &Rc<DnsScope>,
    question: &DnsQuestion,
    domain: &str,
    query_flags: u64,
) -> DnsScopeMatch {
    // Refuse root name if only A and/or AAAA records are requested.
    if dns_name_is_root(domain)
        && question
            .keys()
            .all(|t| matches!(t.type_, DNS_TYPE_A | DNS_TYPE_AAAA))
    {
        return DnsScopeMatch::No;
    }

    // Never route things to scopes that lack DNS servers
    if dns_scope_get_dns_server(m, s).is_none() {
        return DnsScopeMatch::No;
    }

    // Always honour search domains for routing queries, except if this scope lacks DNS servers. Note that we return `Yes`
    // here, rather than just `Maybe`, which means other wildcard scopes won't be considered anymore.
    let mut has_search_domains = false;
    let mut n_best = None;
    for d in dns_scope_get_search_domains(m, s) {
        if !d.route_only.get() && !dns_name_is_root(&d.name) {
            has_search_domains = true;
        }

        if endswith(domain, &d.name)
            && let Ok(c) = dns_name_count_labels(&d.name)
        {
            n_best = n_best.max(Some(c as u32));
        }
    }

    // If there's a true search domain defined for this scope, and the query is single-label, then let's resolve things here,
    // preferably. Note that LLMNR considers itself authoritative for single-label names too, at the same preference.
    if has_search_domains && dns_name_is_single_label(domain) {
        return DnsScopeMatch::Yes(1);
    }

    // If ResolveUnicastSingleLabel=yes and the query is single-label, then bump match result to prevent LLMNR monopoly among
    // candidates.
    if (m.resolve_unicast_single_label || query_flags & SD_RESOLVED_RELAX_SINGLE_LABEL != 0)
        && dns_name_is_single_label(domain)
    {
        return DnsScopeMatch::Yes(1);
    }

    if let Some(n) = n_best {
        return DnsScopeMatch::Yes(n);
    }

    // Exclude link-local IP ranges. If networks use .local in their private setups, they are supposed to also add .local to
    // their search domains, which we already checked above. Otherwise, we consider .local specific to mDNS and won't send such
    // queries ordinary DNS servers.
    if match_link_local_reverse_lookups(domain).is_some() || endswith(domain, "local") {
        return DnsScopeMatch::No;
    }

    // If the IP address to look up matches the local subnet, then preferably resolve it via the DNS server belonging to this
    // interface.
    if let Some(r) = match_subnet_reverse_lookups(s, domain, false) {
        return r;
    }

    // If there was no match at all, then see if this scope is suitable as default route.
    if !dns_scope_is_default_route(s) {
        return DnsScopeMatch::No;
    }

    // Prefer suitable per-link scopes where possible
    if dns_server_is_fallback(dns_scope_get_dns_server(m, s).as_ref()) {
        return DnsScopeMatch::LastResort;
    }

    DnsScopeMatch::Maybe
}

/// Whether it makes sense to resolve the key in this scope. Its name has to be complete, with the search domain after it.
pub fn dns_scope_good_key(m: &Manager, s: &DnsScope, key: &DnsResourceKey) -> bool {
    if !matches!(key.class, DNS_CLASS_IN | DNS_CLASS_ANY) {
        return false;
    }

    if s.protocol == DnsProtocol::Dns {
        // On classic DNS, looking up non-address RRs is always fine. (Specifically, we want to permit looking up DNSKEY and DS
        // records on the root and top-level domains.)
        if !dns_resource_key_is_address(key) {
            return true;
        }

        // Unless explicitly overridden, we refuse to look up A and AAAA RRs on the root and single-label domains, under the
        // assumption that those should be resolved via LLMNR or search path only, and should not be leaked onto the internet.
        let name = key.name();
        if !m.resolve_unicast_single_label && dns_name_is_single_label(name) {
            return false;
        }

        return !dns_name_is_root(name);
    }

    // Never route DNSSEC RR queries to LLMNR/mDNS scopes
    if dns_type_is_dnssec(key.type_) {
        return false;
    }

    // On mDNS and LLMNR, send A and AAAA queries only on the respective scopes
    dns_type_to_af(key.type_).map_or(true, |family| family == s.family)
}

fn setsockopt_struct<T>(fd: BorrowedFd<'_>, level: i32, option: i32, value: &T) -> Result {
    // SAFETY: the pointer goes with its size.
    Errno::result(unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            level,
            option,
            (&raw const *value).cast(),
            size_of::<T>() as libc::socklen_t,
        )
    })
    .map(drop)
}

fn dns_scope_multicast_membership(
    m: &mut Manager,
    s: &DnsScope,
    b: bool,
    in4: Ipv4Addr,
    in6: Ipv6Addr,
) -> Result {
    let ifindex = multicast_ifindex(s)?;

    // The membership is always dropped before it is added. This is necessary on some devices, such as veth.
    match s.family {
        AF_INET => {
            let fd = if s.protocol == DnsProtocol::Llmnr {
                manager_llmnr_ipv4_udp_fd(m)?
            } else {
                manager_mdns_ipv4_fd(m)?
            };
            let mreqn = libc::ip_mreqn {
                imr_multiaddr: libc::in_addr {
                    s_addr: u32::from(in4).to_be(),
                },
                imr_address: libc::in_addr { s_addr: 0 },
                imr_ifindex: ifindex,
            };
            let set = |option| setsockopt_struct(fd.as_fd(), libc::IPPROTO_IP, option, &mreqn);

            if !b {
                return set(libc::IP_DROP_MEMBERSHIP);
            }
            let _ = set(libc::IP_DROP_MEMBERSHIP);
            set(libc::IP_ADD_MEMBERSHIP)
        }
        AF_INET6 => {
            let fd = if s.protocol == DnsProtocol::Llmnr {
                manager_llmnr_ipv6_udp_fd(m)?
            } else {
                manager_mdns_ipv6_fd(m)?
            };
            let mreq = libc::ipv6_mreq {
                ipv6mr_multiaddr: libc::in6_addr {
                    s6_addr: in6.octets(),
                },
                ipv6mr_interface: ifindex as u32,
            };
            let set = |option| setsockopt_struct(fd.as_fd(), libc::IPPROTO_IPV6, option, &mreq);

            if !b {
                return set(libc::IPV6_DROP_MEMBERSHIP);
            }
            let _ = set(libc::IPV6_DROP_MEMBERSHIP);
            set(libc::IPV6_ADD_MEMBERSHIP)
        }
        _ => Err(Errno::EAFNOSUPPORT),
    }
}

pub fn dns_scope_llmnr_membership(m: &mut Manager, s: &Rc<DnsScope>, b: bool) -> Result {
    if s.protocol != DnsProtocol::Llmnr {
        return Ok(());
    }

    dns_scope_multicast_membership(
        m,
        s,
        b,
        LLMNR_MULTICAST_IPV4_ADDRESS,
        LLMNR_MULTICAST_IPV6_ADDRESS,
    )
}

pub fn dns_scope_mdns_membership(m: &mut Manager, s: &Rc<DnsScope>, b: bool) -> Result {
    if s.protocol != DnsProtocol::Mdns {
        return Ok(());
    }

    dns_scope_multicast_membership(
        m,
        s,
        b,
        MDNS_MULTICAST_IPV4_ADDRESS,
        MDNS_MULTICAST_IPV6_ADDRESS,
    )
}

pub fn dns_scope_make_reply_packet(
    s: &DnsScope,
    id: u16,
    rcode: i32,
    q: &DnsQuestion,
    answer: &DnsAnswer,
    soa: &DnsAnswer,
    tentative: bool,
) -> Result<DnsPacket> {
    if q.is_empty() && answer.is_empty() && soa.is_empty() {
        return Err(Errno::EINVAL);
    }

    let mut p = dns_packet_new(s.protocol, 0, DNS_PACKET_SIZE_MAX)?;

    // mDNS answers must have the Authoritative Answer bit set, see RFC 6762, section 18.4. In LLMNR it means a conflict.
    let c_or_aa = s.protocol == DnsProtocol::Mdns;

    p.set_id(id);
    p.set_flags(dns_packet_make_flags(
        true, 0, c_or_aa, false, tentative, false, false, false, rcode,
    ));

    dns_packet_append_question(&mut p, q)?;
    p.set_qdcount(q.len() as u16);

    let mut n_answer = 0;
    dns_packet_append_answer(&mut p, answer, &mut n_answer)?;
    p.set_ancount(n_answer as u16);

    let mut n_soa = 0;
    dns_packet_append_answer(&mut p, soa, &mut n_soa)?;
    p.set_arcount(n_soa as u16);

    Ok(p)
}

fn dns_scope_verify_conflicts(m: &mut Manager, s: &DnsScope, p: &DnsPacket) {
    for key in p.question().keys() {
        let _ = dns_zone_verify_conflicts(m, &s.zone, key);
    }

    for item in &p.answer() {
        let _ = dns_zone_verify_conflicts(m, &s.zone, &item.rr.key);
    }
}

/// Without a stream the query came by UDP.
pub fn dns_scope_process_query(
    m: &mut Manager,
    s: &Rc<DnsScope>,
    stream: Option<&Rc<DnsStream>>,
    p: &Rc<DnsPacket>,
) {
    if p.protocol != DnsProtocol::Llmnr {
        return;
    }

    if p.ipproto == libc::IPPROTO_UDP {
        // Don't accept UDP queries directed to anything but the LLMNR multicast addresses. See RFC 4795, section 2.5.
        let multicast = match p.family {
            AF_INET => Some(LLMNR_MULTICAST_IPV4_ADDRESS.into()),
            AF_INET6 => Some(LLMNR_MULTICAST_IPV6_ADDRESS.into()),
            _ => p.destination,
        };
        if p.destination != multicast {
            return;
        }
    }

    if let Err(r) = dns_packet_extract(p) {
        log_debug_errno!(r, "Failed to extract resource records from incoming packet");
        return;
    }

    if p.llmnr_c() {
        // Somebody notified us about a possible conflict
        dns_scope_verify_conflicts(m, s, p);
        return;
    }

    let question = p.question();
    if question.len() != 1 {
        log_debug!("Received LLMNR query without question or multiple questions, ignoring.");
        return;
    }
    let Some(key) = dns_question_first_key(&question) else {
        return;
    };

    let mut found = match dns_zone_lookup(&s.zone, key, 0) {
        Ok(Some(found)) => found,
        Ok(None) => return,
        Err(r) => {
            log_debug_errno!(r, "Failed to look up key");
            return;
        }
    };

    dns_answer_order_by_scope(
        &mut found.answer,
        p.sender.is_some_and(in_addr_is_link_local),
    );

    let reply = match dns_scope_make_reply_packet(
        s,
        p.id(),
        DNS_RCODE_SUCCESS,
        &question,
        &found.answer,
        &found.soa,
        found.tentative,
    ) {
        Ok(reply) => reply,
        Err(r) => {
            log_debug_errno!(r, "Failed to build reply packet");
            return;
        }
    };

    if let Some(stream) = stream {
        if let Err(r) = dns_stream_write_packet(m, stream, &Rc::new(reply)) {
            log_debug_errno!(r, "Failed to enqueue reply packet");
            return;
        }

        // An additional reference keeps the stream until it is disconnected. Its default completion handler gives it back.
        if dns_stream_queued(stream) {
            dns_stream_ref(stream);
        }
    } else {
        if !s.ratelimit.borrow_mut().below() {
            return;
        }

        let fd = match p.family {
            AF_INET => manager_llmnr_ipv4_udp_fd(m),
            AF_INET6 => manager_llmnr_ipv6_udp_fd(m),
            _ => {
                log_debug!("Unknown protocol");
                return;
            }
        };
        let fd = match fd {
            Ok(fd) => fd,
            Err(r) => {
                log_debug_errno!(r, "Failed to get reply socket");
                return;
            }
        };
        let Some(sender) = p.sender else { return };

        // Note that we always immediately reply to all LLMNR requests, and do not wait any time, since we verified uniqueness
        // for all records. Also see RFC 4795, Section 2.7
        if let Err(r) = manager_send(
            m,
            fd.as_fd(),
            p.ifindex,
            sender,
            p.sender_port,
            None,
            &reply,
        ) {
            log_debug_errno!(r, "Failed to send reply packet");
        }
    }
}

pub fn dns_scope_find_transaction(
    scope: &DnsScope,
    key: &DnsResourceKey,
    query_flags: u64,
) -> Option<Rc<DnsTransaction>> {
    // These four flags must match exactly: we cannot use a validated response for a non-validating client, and we cannot use a
    // non-validated response for a validating client. Similar, if the sources don't match things aren't usable either.
    const SAME: u64 = SD_RESOLVED_NO_VALIDATE
        | SD_RESOLVED_NO_ZONE
        | SD_RESOLVED_NO_TRUST_ANCHOR
        | SD_RESOLVED_NO_NETWORK;
    // Of these a transaction must have at least the ones that are asked for: it may be a primary query without need, but must
    // not have used the cache or have left the TTLs as they are against our will.
    const AT_LEAST: u64 =
        SD_RESOLVED_REQUIRE_PRIMARY | SD_RESOLVED_NO_CACHE | SD_RESOLVED_CLAMP_TTL;

    scope
        .transactions_by_key
        .borrow()
        .get(key)?
        .iter()
        .find(|t| {
            (query_flags ^ t.query_flags) & SAME == 0
                && query_flags & !t.query_flags & AT_LEAST == 0
        })
        .cloned()
}

fn dns_scope_make_conflict_packet(s: &DnsScope, rr: &DnsResourceRecord) -> Result<DnsPacket> {
    let mut p = dns_packet_new(s.protocol, 0, DNS_PACKET_SIZE_MAX)?;

    p.set_flags(dns_packet_make_flags(
        false, 0, true, false, false, false, false, false, 0,
    ));

    // For mDNS, the transaction ID should always be 0
    if s.protocol != DnsProtocol::Mdns {
        p.set_id(random_u64() as u16);
    }

    p.set_qdcount(1);
    p.set_arcount(1);

    dns_packet_append_key(&mut p, &rr.key, DnsAnswerFlags::empty())?;
    dns_packet_append_rr(&mut p, rr, DnsAnswerFlags::empty())?;

    Ok(p)
}

fn on_conflict_dispatch(m: &mut Manager, scope: &Rc<DnsScope>) -> Result {
    event_source_disable_unref(m.event_loop(), &scope.conflict_event_source);

    loop {
        let first = scope.conflict_queue.borrow_mut().shift_remove_index(0);
        let Some((_, rr)) = first else { break };

        let p = match dns_scope_make_conflict_packet(scope, &rr) {
            Ok(p) => p,
            Err(r) => {
                log_error_errno!(r, "Failed to make conflict packet");
                return Ok(());
            }
        };

        if let Err(r) = dns_scope_emit_udp(m, scope, None, AF_UNSPEC, &p) {
            log_debug_errno!(r, "Failed to send conflict packet");
        }
    }

    Ok(())
}

/// The queries are not sent immediately but queued, and sent after some jitter delay. There is only one record per key in them,
/// which is enough to indicate where there might be a conflict.
///
/// # Panics
/// If the scope is not one of LLMNR.
#[expect(
    clippy::panic_in_result_fn,
    reason = "C asserts this as well, and the only caller has checked it"
)]
pub fn dns_scope_notify_conflict(
    m: &mut Manager,
    scope: &Rc<DnsScope>,
    rr: &Rc<DnsResourceRecord>,
) -> Result {
    assert_eq!(
        scope.protocol,
        DnsProtocol::Llmnr,
        "only LLMNR notifies others of conflicts"
    );

    if scope.conflict_queue.borrow().contains_key(&rr.key) {
        return Ok(());
    }
    scope
        .conflict_queue
        .borrow_mut()
        .insert(rr.key.clone(), rr.clone());

    if scope.conflict_event_source.get().is_some() {
        return Ok(());
    }

    let s = scope.clone();
    let source = m
        .event_loop()
        .add_time_relative(
            CLOCK_BOOTTIME,
            random_u64_range(LLMNR_JITTER_INTERVAL_USEC),
            0,
            Rc::new(move |m, _, _| on_conflict_dispatch(m, &s)),
        )
        .map_err(|r| log_debug_errno!(r, "Failed to add conflict dispatch event"))?;
    m.event_loop().set_description(source, "scope-conflict");
    scope.conflict_event_source.set(Some(source));

    Ok(())
}

pub fn dns_scope_check_conflicts(m: &mut Manager, scope: &Rc<DnsScope>, p: &Rc<DnsPacket>) {
    if !matches!(p.protocol, DnsProtocol::Llmnr | DnsProtocol::Mdns) {
        return;
    }

    if p.rrcount() == 0 {
        return;
    }

    if p.protocol == DnsProtocol::Llmnr && (p.llmnr_c() || p.llmnr_t()) {
        return;
    }

    if manager_packet_from_local_address(m, p) {
        return;
    }

    if let Err(r) = dns_packet_extract(p) {
        log_debug_errno!(r, "Failed to extract packet");
        return;
    }

    log_debug!("Checking for conflicts...");

    for item in &p.answer() {
        let rr = &item.rr;

        // No conflict if it is DNS-SD RR used for service enumeration.
        if dns_resource_key_is_dnssd_ptr(&rr.key) {
            continue;
        }

        // Check for conflicts against the local zone. If we found one, we won't check any further
        if dns_zone_check_conflicts(m, &scope.zone, rr) != Ok(false) {
            continue;
        }

        // Advisory conflict queries only exist in LLMNR (RFC 4795, section 4.2). In mDNS several responders may answer for a
        // name (e.g. the SRP advertising proxies of Thread border routers), and only conflicts with our own records matter
        // (RFC 6762, section 9). They would all answer the advisory again, which we'd take as yet another conflict.
        if scope.protocol != DnsProtocol::Llmnr {
            continue;
        }

        // Check for conflicts against the local cache. If so, send out an advisory query, to inform everybody
        if dns_cache_check_conflicts(&mut scope.cache.borrow_mut(), rr, p.sender) != Ok(true) {
            continue;
        }

        let _ = dns_scope_notify_conflict(m, scope, rr);
    }
}

pub fn dns_scope_dump(s: &DnsScope, f: &mut dyn Write) {
    let _ = dump(s, f);
}

fn dump(s: &DnsScope, f: &mut dyn Write) -> std::io::Result<()> {
    write!(f, "[Scope protocol={}", s.protocol)?;

    if let Some(l) = &s.link {
        write!(f, " interface={}", l.ifname())?;
    }

    if s.family != AF_UNSPEC {
        write!(f, " family={}", af_to_name(s.family).unwrap_or_default())?;
    }

    write!(f, " origin={}", s.origin)?;

    if let Some(d) = &s.delegate {
        write!(f, " id={}", d.id)?;
    }

    if s.protocol == DnsProtocol::Dns {
        write!(
            f,
            " DNSSEC={} DNSOverTLS={}",
            s.dnssec_mode.get(),
            s.dns_over_tls_mode.get()
        )?;
    }

    writeln!(f, "]")?;

    if !dns_zone_is_empty(&s.zone) {
        writeln!(f, "ZONE:")?;
        dns_zone_dump(&s.zone, f);
    }

    if !dns_cache_is_empty(&s.cache.borrow()) {
        writeln!(f, "CACHE:")?;
        dns_cache_dump(&s.cache.borrow(), f);
    }

    Ok(())
}

/// All of the list, C returns the first one.
pub fn dns_scope_get_search_domains(m: &Manager, s: &DnsScope) -> Vec<Rc<DnsSearchDomain>> {
    if s.protocol != DnsProtocol::Dns {
        return Vec::new();
    }

    if let Some(l) = &s.link {
        l.search_domains.to_vec()
    } else if let Some(d) = &s.delegate {
        d.search_domains.to_vec()
    } else {
        m.search_domains.to_vec()
    }
}

pub fn dns_scope_name_wants_search_domain(m: &Manager, s: &DnsScope, name: &str) -> bool {
    if s.protocol != DnsProtocol::Dns {
        return false;
    }

    if !dns_name_is_single_label(name) {
        return false;
    }

    // If we allow single-label domain lookups on unicast DNS, and this scope has a search domain that matches _exactly_ this
    // name, then do not use search domains.
    !(m.resolve_unicast_single_label
        && dns_scope_get_search_domains(m, s)
            .iter()
            .any(|d| dns_name_equal(name, &d.name) == Ok(true)))
}

/// Whether the network is in a good state for lookups in this scope. Scopes of links do not even exist otherwise. For the global
/// one there has to be any link that is up and has an address, of whatever family: even systems that superficially have no
/// IPv4 address might be able to route IPv4, and similar for IPv6.
pub fn dns_scope_network_good(m: &Manager, s: &DnsScope) -> bool {
    s.link.is_some() || manager_routable(m)
}

pub fn dns_scope_ifindex(s: &DnsScope) -> i32 {
    s.link.as_ref().map_or(0, |l| l.ifindex)
}

pub fn dns_scope_ifname(s: &DnsScope) -> Option<Rc<str>> {
    s.link.as_ref().map(|l| l.ifname())
}

/// `sd_event_get_state(m->event) == SD_EVENT_FINISHED`: nothing is to be announced while the manager and its links are freed.
fn event_loop_finished(m: &Manager) -> bool {
    m.daemon.exit_code().is_some()
}

fn on_announcement_timeout(m: &mut Manager, scope: &Rc<DnsScope>) -> Result {
    event_source_disable_unref(m.event_loop(), &scope.announce_event_source);

    let _ = dns_scope_announce(m, Some(scope), false);
    Ok(())
}

/// Sends a response that nobody asked for, to withdraw the records in `answer`, which have the goodbye flag. The rest of the
/// zone is not touched.
pub fn dns_scope_send_goodbye(m: &mut Manager, scope: &Rc<DnsScope>, answer: &DnsAnswer) -> Result {
    if scope.protocol != DnsProtocol::Mdns {
        return Ok(());
    }

    if event_loop_finished(m) {
        return Ok(());
    }

    if answer.is_empty() {
        return Ok(());
    }

    send_unsolicited(m, scope, answer)
}

fn send_unsolicited(m: &mut Manager, scope: &Rc<DnsScope>, answer: &DnsAnswer) -> Result {
    let p = dns_scope_make_reply_packet(
        scope,
        0,
        DNS_RCODE_SUCCESS,
        &DnsQuestion::default(),
        answer,
        &DnsAnswer::default(),
        false,
    )
    .map_err(|r| log_debug_errno!(r, "Failed to build reply packet"))?;

    dns_scope_emit_udp(m, scope, None, AF_UNSPEC, &p)
        .map_err(|r| log_debug_errno!(r, "Failed to send reply packet"))
}

pub fn dns_scope_announce(m: &mut Manager, scope: Option<&Rc<DnsScope>>, goodbye: bool) -> Result {
    let Some(scope) = scope else { return Ok(()) };

    if scope.protocol != DnsProtocol::Mdns {
        return Ok(());
    }

    if event_loop_finished(m) {
        return Ok(());
    }

    // Check if we're done with probing.
    if scope
        .transactions
        .to_vec()
        .iter()
        .any(|t| t.probing.get() && t.state.get().is_live())
    {
        return Ok(());
    }

    // Check if there're services pending conflict resolution. We reach this point only if changing hostname didn't help.
    if manager_next_dnssd_names(m) {
        return Ok(());
    }

    let mut types = IndexSet::<DnsName>::new();
    for z in scope.zone.items().iter().filter_map(|items| items.first()) {
        if z.state.get() != DnsZoneItemState::Established {
            continue;
        }

        if z.rr.key.type_ == DNS_TYPE_PTR
            && !dns_zone_contains_name(&scope.zone, z.rr.ptr().unwrap_or_default())
        {
            log_debug!(
                "Skip PTR RR <{}> since its counterparts seem to be withdrawn",
                z.rr.key
            );
            z.state.set(DnsZoneItemState::Withdrawn);
            continue;
        }

        // Collect service types for _services._dns-sd._udp.local RRs in a set. Only two-label names (not selective names) are
        // considered according to RFC6763 § 9.
        if !scope.announced.get() && dns_resource_key_is_dnssd_two_label_ptr(&z.rr.key) {
            types.insert(z.rr.key.name().into());
        }
    }

    let mut answer = dns_answer_new(types.len());

    for i in scope.zone.items().into_iter().flatten() {
        if i.state.get() != DnsZoneItemState::Established {
            continue;
        }

        let mut flags = DnsAnswerFlags::empty();
        flags.set(DnsAnswerFlags::GOODBYE, goodbye);
        flags.set(
            DnsAnswerFlags::CACHE_FLUSH,
            !dns_resource_key_is_dnssd_ptr(&i.rr.key),
        );

        dns_answer_add(&mut answer, &i.rr, 0, flags, None)
            .map_err(|r| log_debug_errno!(r, "Failed to add RR to announce"))?;
    }

    // Since all the active services are in the zone make them discoverable now.
    for service_type in &types {
        let rr = dns_resource_record_new_full(
            DNS_CLASS_IN,
            DNS_TYPE_PTR,
            "_services._dns-sd._udp.local",
            DnsRData::Ptr(service_type.to_string()),
        );
        rr.ttl.set(MDNS_DEFAULT_TTL);

        if let Err(r) = dns_zone_put(m, &scope.zone, scope, &rr, false) {
            log_warning_errno!(r, "Failed to add DNS-SD PTR record to MDNS zone, ignoring");
        }

        dns_answer_add(&mut answer, &rr, 0, DnsAnswerFlags::empty(), None)
            .map_err(|r| log_debug_errno!(r, "Failed to add RR to announce"))?;
    }

    if answer.is_empty() {
        return Ok(());
    }

    send_unsolicited(m, scope, &answer)?;

    // In section 8.3 of RFC6762: "The Multicast DNS responder MUST send at least two unsolicited responses, one second apart."
    if !scope.announced.replace(true) {
        event_source_disable_unref(m.event_loop(), &scope.announce_event_source);

        let s = scope.clone();
        let source = m
            .event_loop()
            .add_time_relative(
                CLOCK_BOOTTIME,
                MDNS_ANNOUNCE_DELAY,
                0,
                Rc::new(move |m, _, _| on_announcement_timeout(m, &s)),
            )
            .map_err(|r| log_debug_errno!(r, "Failed to schedule second announcement"))?;
        m.event_loop().set_description(source, "mdns-announce");
        scope.announce_event_source.set(Some(source));
    }

    Ok(())
}

pub fn dns_scope_add_dnssd_registered_services(m: &mut Manager, scope: &Rc<DnsScope>) -> Result {
    if m.dnssd_registered_services.is_empty() {
        return Ok(());
    }

    scope.announced.set(false);

    let services: Vec<_> = m.dnssd_registered_services.values().cloned().collect();
    for service in services {
        service.withdrawn.set(false);

        let txt = service.txt_data_items.iter().map(|t| (&t.rr, true, "TXT"));
        let records = [
            (&service.ptr_rr, false, "PTR"),
            (&service.sub_ptr_rr, false, "selective PTR"),
            (&service.srv_rr, true, "SRV"),
        ];
        for (rr, probe, what) in records.into_iter().chain(txt) {
            // Of these only the selective PTR record is optional, but all are missing after the name could not be rendered.
            let Some(rr) = rr.get() else { continue };
            if let Err(r) = dns_zone_put(m, &scope.zone, scope, &rr, probe) {
                log_warning_errno!(r, "Failed to add {what} record to MDNS zone");
            }
        }
    }

    Ok(())
}

pub fn dns_scope_remove_dnssd_registered_services(m: &mut Manager, scope: &Rc<DnsScope>) -> Result {
    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_PTR, "_services._dns-sd._udp.local");
    dns_zone_remove_rrs_by_key(m, &scope.zone, &key)?;

    let services: Vec<_> = m.dnssd_registered_services.values().cloned().collect();
    for service in services {
        for rr in service.records() {
            dns_zone_remove_rr(m, &scope.zone, Some(&rr));
        }
    }

    Ok(())
}

/// Whether the scope is meant for queries to specific domains only: any route-only domain is a sign of a VPN-style link.
fn dns_scope_has_route_only_domains(domains: &List<DnsSearchDomain>) -> bool {
    let domains = domains.to_vec();

    // "." means "any domain", which clearly indicates that this interface shall receive all traffic it can get, whatever else
    // there is.
    !domains.iter().any(|d| dns_name_is_root(&d.name)) && domains.iter().any(|d| d.route_only.get())
}

pub fn dns_scope_is_default_route(scope: &DnsScope) -> bool {
    // Only use DNS scopes as default routes
    if scope.protocol != DnsProtocol::Dns {
        return false;
    }

    if let Some(l) = &scope.link {
        // Honour whatever is explicitly configured. This is really the best approach, and trumps any automatic logic.
        // Otherwise check if we have any route-only domains, as a sensible heuristic: if so, let's not volunteer as default
        // route.
        l.default_route
            .get()
            .unwrap_or_else(|| !dns_scope_has_route_only_domains(&l.search_domains))
    } else if let Some(d) = &scope.delegate {
        // Delegates are by default not used as default route
        d.default_route.get().unwrap_or(false)
    } else {
        // The global DNS scope is always suitable as default route
        true
    }
}

pub fn dns_scope_to_json(scope: &DnsScope, with_cache: bool) -> Result<Value> {
    let cache = if with_cache {
        dns_cache_dump_to_json(&scope.cache.borrow())?
    } else {
        Value::NULL
    };

    let dns = scope.protocol == DnsProtocol::Dns;
    let link = scope.link.is_some();
    Ok(Builder::new()
        .enumeration("protocol", scope.protocol.as_str())
        .pair_condition(scope.family != AF_UNSPEC, "family", scope.family)
        .pair_condition(link, "ifindex", dns_scope_ifindex(scope))
        .pair_condition(
            link,
            "ifname",
            &*dns_scope_ifname(scope).unwrap_or_else(|| "".into()),
        )
        .pair_condition(with_cache, "cache", cache)
        .pair_condition(dns, "dnssec", scope.dnssec_mode.get().as_str())
        .pair_condition(dns, "dnsOverTLS", scope.dns_over_tls_mode.get().as_str())
        .build())
}

/// Whether it makes sense to route queries for the type to the protocol. For classic DNS pretty much all are suitable, but for
/// LLMNR and mDNS only a few make sense. With this we return errors more quickly for queries that will almost certainly fail or
/// time out otherwise. For example, SOA, NS, or DS/DNSKEY queries are never routed there.
pub fn dns_type_suitable_for_protocol(type_: u16, protocol: DnsProtocol) -> bool {
    if dns_type_is_obsolete(type_) {
        return false;
    }

    if !dns_type_is_valid_query(type_) {
        return false;
    }

    match protocol {
        DnsProtocol::Dns => true,

        DnsProtocol::Llmnr => matches!(
            type_,
            DNS_TYPE_ANY
                | DNS_TYPE_A
                | DNS_TYPE_AAAA
                | DNS_TYPE_CNAME
                | DNS_TYPE_PTR
                | DNS_TYPE_TXT
        ),

        DnsProtocol::Mdns => matches!(
            type_,
            DNS_TYPE_ANY
                | DNS_TYPE_A
                | DNS_TYPE_AAAA
                | DNS_TYPE_CNAME
                | DNS_TYPE_PTR
                | DNS_TYPE_TXT
                | DNS_TYPE_SRV
                | DNS_TYPE_NSEC
                | DNS_TYPE_HINFO
        ),
    }
}

/// Whether any of the types in the question is suitable.
pub fn dns_question_types_suitable_for_protocol(q: &DnsQuestion, protocol: DnsProtocol) -> bool {
    q.keys()
        .any(|key| dns_type_suitable_for_protocol(key.type_, protocol))
}

#[cfg(test)]
#[path = "tests/dns_scope.rs"]
pub(crate) mod tests;
