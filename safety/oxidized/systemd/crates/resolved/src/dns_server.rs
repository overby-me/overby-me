//! The DNS servers that we ask, and what was learnt about their abilities.

use std::hash::{Hash, Hasher};

use libc::{IPPROTO_TCP, IPPROTO_UDP};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::in_addr_util::{
    in_addr_family, in_addr_ifindex_to_string, in_addr_is_link_local, in_addr_is_localhost,
    in_addr_port_ifindex_name_to_string,
};
use sd_basic::sd_messages::SD_MESSAGE_DNSSEC_DOWNGRADE;
use sd_basic::socket_address::{Sockaddr, connect};
use sd_basic::socket_netlink::in_addr_port_ifindex_name_from_string_auto;
use sd_basic::socket_util::{socket, socket_bind_to_ifindex};
use sd_basic::string_util::strna;
use sd_basic::time::{USEC_PER_HOUR, USEC_PER_MINUTE};
use sd_basic::{log_struct, string_table};
use sd_dns::dns_domain::dns_name_is_root;
use sd_dns::dns_packet::{
    DNS_PACKET_SIZE_MAX, DNS_PACKET_UNICAST_SIZE_MAX, dns_packet_append_opt,
    dns_packet_truncate_opt, udp_header_size,
};
use sd_dns::resolve_util::dns_server_address_valid;
use sd_varlink::json::{Builder, Value};

use crate::bus::manager_send_changed;
use crate::conf::ResolveConfigSource;
use crate::dns_cache::dns_cache_flush;
use crate::dns_delegate::{DELEGATE_DNS_SERVERS_MAX, dns_delegate_set_dns_server};
use crate::dns_scope::{DnsScopeOrigin, dns_scope_get_n_dns_servers, dns_scope_is_default_route};
use crate::dns_search_domain::{
    DnsSearchDomainType, dns_search_domain_find, dns_search_domain_move_back_and_unmark,
    dns_search_domain_new,
};
use crate::dns_stream::dns_stream_unref;
use crate::dnstls::{DnsTlsServerData, dnstls_server_free};
use crate::link::{
    LINK_DNS_SERVERS_MAX, link_get_dns_over_tls_mode, link_get_dnssec_mode, link_set_dns_server,
};
use crate::manager::{
    LOOPBACK_IFINDEX, MANAGER_DNS_SERVERS_MAX, manager_find_mtu, manager_get_dns_over_tls_mode,
    manager_get_dnssec_mode, manager_send_dns_configuration_changed, manager_server_is_stub,
};
use crate::prelude::*;
use crate::resolv_conf::manager_read_resolv_conf;

string_table! {
    pub enum DnsServerType {
        System = "system",
        Fallback = "fallback",
        Link = "link",
        /// C has no name for it and prints this.
        Delegate = "n/a",
    }
}

string_table! {
    /// From the worst to the best.
    pub enum DnsServerFeatureLevel {
        Tcp = "TCP",
        Udp = "UDP",
        Edns0 = "UDP+EDNS0",
        TlsPlain = "TLS+EDNS0",
        Do = "UDP+EDNS0+DO",
        TlsDo = "TLS+EDNS0+DO",
    }
}

impl DnsServerFeatureLevel {
    pub const WORST: Self = Self::Tcp;
    pub const BEST: Self = Self::TlsDo;

    pub fn is_edns0(self) -> bool {
        self >= Self::Edns0
    }

    pub fn is_tls(self) -> bool {
        matches!(self, Self::TlsPlain | Self::TlsDo)
    }

    pub fn is_dnssec(self) -> bool {
        self >= Self::Do
    }

    pub fn is_udp(self) -> bool {
        matches!(self, Self::Udp | Self::Edns0 | Self::Do)
    }

    /// The next worse one, the worst has none.
    pub fn lower(self) -> Self {
        Self::ALL[(self as usize).saturating_sub(1)]
    }
}

/// How often a feature set is tried before it is given up.
pub const DNS_SERVER_FEATURE_RETRY_ATTEMPTS: u32 = 3;

pub struct DnsServer {
    /// Whoever keeps a server calls [`dns_server_ref`] and [`dns_server_unref`], as in C. Other clones of the `Rc` do not count.
    pub n_ref: Cell<u32>,

    pub type_: DnsServerType,
    pub link: Option<Rc<Link>>,
    pub delegate: Option<Rc<DnsDelegate>>,

    pub address: IpAddr,
    /// For link-local addresses.
    pub ifindex: i32,
    /// 0 stands for the default, which depends on the feature level.
    pub port: u16,
    pub server_name: Option<String>,

    pub server_string: RefCell<Option<Rc<str>>>,
    pub server_string_full: RefCell<Option<Rc<str>>>,

    /// The long-lived stream to this server.
    pub stream: Ptr<DnsStream>,

    pub dnstls_data: DnsTlsServerData,

    pub verified_feature_level: Cell<Option<DnsServerFeatureLevel>>,
    pub possible_feature_level: Cell<DnsServerFeatureLevel>,

    /// The largest packet or fragment so far, without the headers of IP and UDP.
    pub received_udp_fragment_max: Cell<usize>,

    pub n_failed_udp: Cell<u32>,
    pub n_failed_tcp: Cell<u32>,
    pub n_failed_tls: Cell<u32>,

    /// The TC bit was set in a reply.
    pub packet_truncated: Cell<bool>,
    /// OPT was missing or bad in a reply.
    pub packet_bad_opt: Cell<bool>,
    pub packet_rrsig_missing: Cell<bool>,
    /// A reply could not be parsed.
    pub packet_invalid: Cell<bool>,
    /// The server did not copy the DO flag from the request to the reply.
    pub packet_do_off: Cell<bool>,
    pub packet_fragmented: Cell<bool>,

    pub verified_usec: Cell<Usec>,
    pub features_grace_period_usec: Cell<Usec>,

    /// We warned already that DNSSEC is turned off for it.
    pub warned_downgrade: Cell<bool>,

    /// For finding out which servers are gone after the configuration was read again.
    pub marked: Cell<bool>,

    /// It is in one of the lists.
    pub linked: Cell<bool>,

    pub config_source: ResolveConfigSource,

    /// `None` while it is unknown.
    pub accessible: Cell<Option<bool>>,
}

/// `dns_server_hash_ops`
impl PartialEq for DnsServer {
    fn eq(&self, other: &Self) -> bool {
        (self.address, self.port, self.ifindex, &self.server_name)
            == (other.address, other.port, other.ifindex, &other.server_name)
    }
}

impl Eq for DnsServer {}

impl Hash for DnsServer {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (self.address, self.port, self.ifindex, &self.server_name).hash(state);
    }
}

/// How long to wait before the full feature set is tried again.
const DNS_SERVER_FEATURE_GRACE_PERIOD_MAX_USEC: Usec = 6 * USEC_PER_HOUR;
const DNS_SERVER_FEATURE_GRACE_PERIOD_MIN_USEC: Usec = 5 * USEC_PER_MINUTE;

/// The list of its owner.
fn siblings<'a>(m: &'a Manager, s: &'a DnsServer) -> &'a List<DnsServer> {
    match (s.type_, &s.link, &s.delegate) {
        (DnsServerType::Link, Some(l), _) => &l.dns_servers,
        (DnsServerType::Delegate, _, Some(d)) => &d.dns_servers,
        (DnsServerType::Fallback, ..) => &m.fallback_dns_servers,
        _ => &m.dns_servers,
    }
}

/// The server is in the list of its owner, which has the only reference: call [`dns_server_ref`] to keep it.
#[allow(clippy::too_many_arguments)]
pub fn dns_server_new(
    m: &mut Manager,
    type_: DnsServerType,
    link: Option<&Rc<Link>>,
    delegate: Option<&Rc<DnsDelegate>>,
    in_addr: IpAddr,
    port: u16,
    ifindex: i32,
    server_name: Option<&str>,
    config_source: ResolveConfigSource,
) -> Result<Rc<DnsServer>> {
    debug_assert_eq!(
        type_ == DnsServerType::Link,
        link.is_some(),
        "only a server of a link has one"
    );
    debug_assert_eq!(
        type_ == DnsServerType::Delegate,
        delegate.is_some(),
        "only a server of a delegate has one"
    );

    let full = match (link, delegate) {
        (Some(l), _) => l.dns_servers.len() >= LINK_DNS_SERVERS_MAX,
        (_, Some(d)) => d.dns_servers.len() >= DELEGATE_DNS_SERVERS_MAX,
        _ => m.n_dns_servers() >= MANAGER_DNS_SERVERS_MAX,
    };
    if full {
        return Err(Errno::E2BIG);
    }

    let s = Rc::new(DnsServer {
        n_ref: Cell::new(1),
        type_,
        link: link.cloned(),
        delegate: delegate.cloned(),
        address: in_addr,
        ifindex,
        port,
        server_name: server_name.filter(|n| !n.is_empty()).map(str::to_owned),
        server_string: RefCell::new(None),
        server_string_full: RefCell::new(None),
        stream: Ptr::default(),
        dnstls_data: DnsTlsServerData::default(),
        verified_feature_level: Cell::new(None),
        possible_feature_level: Cell::new(DnsServerFeatureLevel::BEST),
        received_udp_fragment_max: Cell::new(0),
        n_failed_udp: Cell::new(0),
        n_failed_tcp: Cell::new(0),
        n_failed_tls: Cell::new(0),
        packet_truncated: Cell::new(false),
        packet_bad_opt: Cell::new(false),
        packet_rrsig_missing: Cell::new(false),
        packet_invalid: Cell::new(false),
        packet_do_off: Cell::new(false),
        packet_fragmented: Cell::new(false),
        verified_usec: Cell::new(0),
        features_grace_period_usec: Cell::new(0),
        warned_downgrade: Cell::new(false),
        marked: Cell::new(false),
        linked: Cell::new(false),
        config_source,
        accessible: Cell::new(None),
    });
    dns_server_reset_features(m, &s);

    siblings(m, &s).append(&s);
    s.linked.set(true);

    // The one we used so far was a fallback one? Then let's try to pick the new one.
    if type_ == DnsServerType::System && dns_server_is_fallback(m.current_dns_server.as_ref()) {
        manager_set_dns_server(m, None);
    }
    Ok(s)
}

pub fn dns_server_ref(s: &Rc<DnsServer>) -> Rc<DnsServer> {
    s.n_ref.set(s.n_ref.get() + 1);
    s.clone()
}

/// The last reference closes the stream and forgets the session of TLS.
#[expect(
    clippy::needless_pass_by_value,
    reason = "the caller gives its reference back and must not go on with it"
)]
pub fn dns_server_unref(m: &mut Manager, s: Rc<DnsServer>) {
    let n = s.n_ref.get();
    debug_assert!(n > 0, "the server has no reference left");
    s.n_ref.set(n.saturating_sub(1));
    if n > 1 {
        return;
    }
    dns_server_unref_stream(m, &s);
    dnstls_server_free(&s);
}

/// The server stays around if somebody else has a reference, for example an ongoing transaction.
pub fn dns_server_unlink(m: &mut Manager, s: &Rc<DnsServer>) {
    if !s.linked.get() {
        return;
    }
    siblings(m, s).remove(s);
    s.linked.set(false);

    if let Some(l) = &s.link
        && l.current_dns_server.is(s)
    {
        link_set_dns_server(m, l, None);
    }
    if same(m.current_dns_server.as_ref(), Some(s)) {
        manager_set_dns_server(m, None);
    }
    if let Some(d) = &s.delegate
        && d.current_dns_server.is(s)
    {
        dns_delegate_set_dns_server(m, d, None);
    }

    // The default stream is not needed any more.
    dns_server_unref_stream(m, s);
    dns_server_unref(m, s.clone());
}

/// The last ones that were seen are at the end, in the order in which they were seen.
pub fn dns_server_move_back_and_unmark(m: &mut Manager, s: &Rc<DnsServer>) {
    if !s.marked.replace(false) || !s.linked.get() {
        return;
    }
    let list = siblings(m, s);
    list.remove(s);
    list.append(s);
}

fn dns_server_verified(m: &Manager, s: &DnsServer, level: DnsServerFeatureLevel) {
    if s.verified_feature_level.get() >= Some(level) {
        return;
    }
    log_debug!(
        "Verified we get a response at feature level {level} from DNS server {}.",
        dns_server_string_full(s)
    );
    s.verified_feature_level.set(Some(level));

    // Restart the grace period, but only when a new level was verified: with every reply it would never elapse on a server in
    // continuous use. See also dns_server_reset_counters().
    s.verified_usec.set(m.now(CLOCK_BOOTTIME));
}

fn dns_server_reset_counters(m: &Manager, s: &DnsServer) {
    s.n_failed_udp.set(0);
    s.n_failed_tcp.set(0);
    s.n_failed_tls.set(0);
    s.packet_truncated.set(false);
    s.packet_invalid.set(false);
    s.verified_usec.set(m.now(CLOCK_BOOTTIME));

    // packet_bad_opt and packet_rrsig_missing stay until the grace period ends: a lower level should not make OPT or RRSIG
    // appear. If they do, the implementation is broken in another way that we do not want to support. Some routers break OPT for
    // A lookups but pass it through for AAAA, where validation could not work with what is missing anyway.
}

/// `protocol` is `IPPROTO_UDP` or `IPPROTO_TCP`.
pub fn dns_server_packet_received(
    m: &mut Manager,
    s: &Rc<DnsServer>,
    protocol: i32,
    level: DnsServerFeatureLevel,
    fragsize: usize,
) {
    let mut level = level;
    let is_possible = s.possible_feature_level.get() == level;
    match protocol {
        IPPROTO_UDP if is_possible => s.n_failed_udp.set(0),
        IPPROTO_TCP if level.is_tls() => {
            if is_possible {
                s.n_failed_tls.set(0);
            }
        }
        IPPROTO_TCP => {
            if is_possible {
                s.n_failed_tcp.set(0);
            }
            // Successful TCP connections are only useful to verify the TCP feature level.
            level = DnsServerFeatureLevel::Tcp;
        }
        _ => {}
    }

    // Without RRSIG we can only validate EDNS0 at max.
    if s.packet_rrsig_missing.get() && level >= DnsServerFeatureLevel::Do {
        level = without_dnssec(level);
    }
    // Without OPT we can only validate UDP at max.
    if s.packet_bad_opt.get() && level >= DnsServerFeatureLevel::Edns0 {
        level = DnsServerFeatureLevel::Edns0.lower();
    }

    dns_server_verified(m, s, level);

    // The largest datagram or fragment that arrived is a size we can always announce to support.
    if protocol == IPPROTO_UDP && s.received_udp_fragment_max.get() < fragsize {
        s.received_udp_fragment_max.set(fragsize);
    }
}

fn without_dnssec(level: DnsServerFeatureLevel) -> DnsServerFeatureLevel {
    if level.is_tls() {
        DnsServerFeatureLevel::TlsPlain
    } else {
        DnsServerFeatureLevel::Edns0
    }
}

pub fn dns_server_packet_lost(
    _m: &mut Manager,
    s: &Rc<DnsServer>,
    protocol: i32,
    level: DnsServerFeatureLevel,
) {
    if s.possible_feature_level.get() != level {
        return;
    }
    let counter = match protocol {
        IPPROTO_UDP => &s.n_failed_udp,
        IPPROTO_TCP if level.is_tls() => &s.n_failed_tls,
        IPPROTO_TCP => &s.n_failed_tcp,
        _ => return,
    };
    counter.set(counter.get() + 1);
}

/// For a packet with the TC bit.
pub fn dns_server_packet_truncated(
    _m: &mut Manager,
    s: &Rc<DnsServer>,
    level: DnsServerFeatureLevel,
) {
    if s.possible_feature_level.get() == level {
        s.packet_truncated.set(true);
    }
}

pub fn dns_server_packet_rrsig_missing(
    _m: &mut Manager,
    s: &Rc<DnsServer>,
    level: DnsServerFeatureLevel,
) {
    if level < DnsServerFeatureLevel::Do {
        return;
    }
    // We have to downgrade what we verified before.
    if s.verified_feature_level.get() >= Some(DnsServerFeatureLevel::Do) {
        s.verified_feature_level.set(Some(without_dnssec(level)));
    }
    s.packet_rrsig_missing.set(true);
}

pub fn dns_server_packet_bad_opt(
    _m: &mut Manager,
    s: &Rc<DnsServer>,
    level: DnsServerFeatureLevel,
) {
    if level < DnsServerFeatureLevel::Edns0 {
        return;
    }
    // We have to downgrade what we verified before.
    if s.verified_feature_level.get() >= Some(DnsServerFeatureLevel::Edns0) {
        s.verified_feature_level
            .set(Some(DnsServerFeatureLevel::Edns0.lower()));
    }
    s.packet_bad_opt.set(true);
}

/// FORMERR, SERVFAIL or NOTIMP went away with a lower feature level for the transaction: from now on this is the level of the
/// server, too.
pub fn dns_server_packet_rcode_downgrade(
    m: &mut Manager,
    s: &Rc<DnsServer>,
    level: DnsServerFeatureLevel,
) {
    if s.verified_feature_level.get() > Some(level) {
        s.verified_feature_level.set(Some(level));
    }
    if s.possible_feature_level.get() > level {
        s.possible_feature_level.set(level);
        dns_server_reset_counters(m, s);
        log_debug!(
            "Downgrading transaction feature level fixed an RCODE error, downgrading server {} too.",
            dns_server_string_full(s)
        );
    }
}

/// For a packet that we could not parse at all.
pub fn dns_server_packet_invalid(
    _m: &mut Manager,
    s: &Rc<DnsServer>,
    level: DnsServerFeatureLevel,
) {
    if s.possible_feature_level.get() == level {
        s.packet_invalid.set(true);
    }
}

/// The DO flag was not copied from our request to the response.
pub fn dns_server_packet_do_off(_m: &mut Manager, s: &Rc<DnsServer>, level: DnsServerFeatureLevel) {
    if s.possible_feature_level.get() == level {
        s.packet_do_off.set(true);
    }
}

/// The largest fragment lowers the size that we announce in EDNS0.
pub fn dns_server_packet_udp_fragmented(_m: &mut Manager, s: &Rc<DnsServer>, fragsize: usize) {
    if s.received_udp_fragment_max.get() < fragsize {
        s.received_udp_fragment_max.set(fragsize);
    }
    s.packet_fragmented.set(true);
}

fn dns_server_grace_period_expired(m: &Manager, s: &DnsServer) -> bool {
    let period = s.features_grace_period_usec.get();
    if s.verified_usec.get() + period > m.now(CLOCK_BOOTTIME) {
        return false;
    }
    s.features_grace_period_usec
        .set((period * 2).min(DNS_SERVER_FEATURE_GRACE_PERIOD_MAX_USEC));
    true
}

pub fn dns_server_possible_feature_level(
    m: &mut Manager,
    s: &Rc<DnsServer>,
) -> DnsServerFeatureLevel {
    let dnssec_mode = dns_server_get_dnssec_mode(m, s);
    let dot_mode = dns_server_get_dns_over_tls_mode(m, s);

    // If DNSSEC is off there's no point in using anything better than EDNS0, hence don't even try.
    let best = match (
        dnssec_mode != DnssecMode::No,
        dot_mode == DnsOverTlsMode::No,
    ) {
        (true, true) => DnsServerFeatureLevel::Do,
        (true, false) => DnsServerFeatureLevel::TlsDo,
        (false, true) => DnsServerFeatureLevel::Edns0,
        (false, false) => DnsServerFeatureLevel::TlsPlain,
    };

    // The DNSSEC mode might have changed since the last time.
    if s.possible_feature_level.get() > best {
        s.possible_feature_level.set(best);
    }
    let possible = s.possible_feature_level.get();

    if possible < best && dns_server_grace_period_expired(m, s) {
        s.possible_feature_level.set(best);
        dns_server_reset_counters(m, s);
        s.packet_bad_opt.set(false);
        s.packet_rrsig_missing.set(false);

        log_info!(
            "Grace period over, resuming full feature set ({best}) for DNS server {}.",
            dns_server_string_full(s)
        );
        dns_server_flush_cache(m, s);
    } else if let Some(verified) = s.verified_feature_level.get()
        && possible <= verified
    {
        s.possible_feature_level.set(verified);
    } else if let Some((level, log_level)) = degraded_level(s, possible, dnssec_mode, dot_mode)
        && level != possible
    {
        s.possible_feature_level.set(level);
        dns_server_reset_counters(m, s);
        sd_basic::log_full!(
            log_level,
            "Using degraded feature set {level} instead of {possible} for DNS server {}.",
            dns_server_string_full(s)
        );
    }
    s.possible_feature_level.get()
}

/// The level to go on with after what happened at this one, and how loudly to say so. `None` if nothing speaks against it.
fn degraded_level(
    s: &DnsServer,
    p: DnsServerFeatureLevel,
    dnssec_mode: DnssecMode,
    dot_mode: DnsOverTlsMode,
) -> Option<(DnsServerFeatureLevel, i32)> {
    use DnsServerFeatureLevel::{Do, Edns0, Tcp, TlsDo, TlsPlain, Udp};

    let level = if s.n_failed_tcp.get() >= DNS_SERVER_FEATURE_RETRY_ATTEMPTS && p == Tcp {
        // We are at the lowest level, and a couple of connections did not work.
        log_debug!("Reached maximum number of failed TCP connection attempts, trying UDP again...");
        Udp
    } else if s.n_failed_tls.get() > 0 && p.is_tls() && dot_mode != DnsOverTlsMode::Yes {
        log_debug!("Server doesn't support DNS-over-TLS, downgrading protocol...");
        p.lower()
    } else if s.packet_invalid.get() && p > Udp && p != TlsPlain {
        // To the next lower level that has an influence on the layout of packets, not only on the transport.
        log_debug!("Got invalid packet from server, downgrading protocol...");
        match p {
            TlsDo => TlsPlain,
            Do => Edns0,
            _ => Udp,
        }
    } else if s.packet_bad_opt.get()
        && p.is_edns0()
        && dnssec_mode != DnssecMode::Yes
        && dot_mode != DnsOverTlsMode::Yes
    {
        // Some servers generate different responses with and without OPT in the request, for example
        // the one on the mailing list dnssec-trigger in November 2014.
        // Strict DNSSEC requires EDNS0, and so does our implementation of DNS-over-TLS.
        log_debug!("Server doesn't support EDNS(0) properly, downgrading feature level...");
        // Users often don't control the DNS server they use.
        return Some((Udp, LOG_NOTICE));
    } else if s.packet_do_off.get() && p.is_dnssec() && dnssec_mode != DnssecMode::Yes {
        log_debug!(
            "Detected server didn't copy DO flag from request to response, downgrading feature level..."
        );
        without_dnssec(p)
    } else if s.packet_rrsig_missing.get() && p.is_dnssec() && dnssec_mode != DnssecMode::Yes {
        // Better not ask for them any more: some servers generate different replies if there is an OPT in the query.
        log_debug!("Detected server responses lack RRSIG records, downgrading feature level...");
        without_dnssec(p)
    } else if s.n_failed_udp.get() >= DNS_SERVER_FEATURE_RETRY_ATTEMPTS
        && p.is_udp()
        && (p != Do || dnssec_mode != DnssecMode::Yes)
    {
        // Maybe the server cannot parse our packets. This can lead all the way down to TCP. With strict DNSSEC we assume that it
        // is not DNSSEC which is at fault.
        log_debug!("Lost too many UDP packets, downgrading feature level...");
        if p == Do { Edns0 } else { p.lower() }
    } else if s.n_failed_tcp.get() >= DNS_SERVER_FEATURE_RETRY_ATTEMPTS
        && s.packet_truncated.get()
        && p > Udp
        && p.is_udp()
        && (!p.is_dnssec() || dnssec_mode != DnssecMode::Yes)
    {
        // Without DNSSEC or EDNS0 the packets are smaller and may work by UDP, given that TCP is no fallback. At the lowest
        // level with UDP we do not go further down, since that is TCP.
        log_debug!(
            "Got too many failed TCP connection failures and truncated UDP packets, downgrading feature level..."
        );
        if p.is_dnssec() { Edns0 } else { Udp }
    } else {
        return None;
    };
    Some((level, LOG_WARNING))
}

/// Makes the OPT record match the feature level.
pub fn dns_server_adjust_opt(
    m: &Manager,
    server: &DnsServer,
    packet: &mut DnsPacket,
    level: DnsServerFeatureLevel,
) -> Result {
    debug_assert_eq!(
        packet.protocol,
        DnsProtocol::Dns,
        "servers are for classic DNS only"
    );

    dns_packet_truncate_opt(packet)?;
    if level < DnsServerFeatureLevel::Edns0 {
        return Ok(());
    }
    let edns_do = level >= DnsServerFeatureLevel::Do;
    let udp_size = udp_header_size(in_addr_family(server.address))?;

    let packet_size = if in_addr_is_localhost(server.address) {
        // The MTU of the loopback interface.
        65536 - udp_size
    } else {
        let mut size = dns_server_get_mtu(m, server).saturating_sub(udp_size);
        // On the Internet we want to avoid fragmentation for security reasons, see socket_disable_pmtud().
        if server.packet_fragmented.get() {
            size = size.min(server.received_udp_fragment_max.get());
        }
        // Nobody uses larger ones there.
        size.min(4096)
    };
    // The MTU is for what we send, not for what we receive, but more often than not it is the same.
    let packet_size = packet_size.clamp(DNS_PACKET_UNICAST_SIZE_MAX, DNS_PACKET_SIZE_MAX);
    log_debug!("Announcing packet size {packet_size} in egress EDNS(0) packet.");

    dns_packet_append_opt(packet, packet_size as u16, edns_do, true, None, 0).map(drop)
}

pub fn dns_server_string(server: &DnsServer) -> Rc<str> {
    server
        .server_string
        .borrow_mut()
        .get_or_insert_with(|| {
            in_addr_ifindex_to_string(server.address, dns_server_ifindex(server)).into()
        })
        .clone()
}

pub fn dns_server_string_full(server: &DnsServer) -> Rc<str> {
    server
        .server_string_full
        .borrow_mut()
        .get_or_insert_with(|| {
            in_addr_port_ifindex_name_to_string(
                server.address,
                server.port,
                dns_server_ifindex(server),
                server.server_name.as_deref(),
            )
            .into()
        })
        .clone()
}

pub fn dns_server_ifindex(s: &DnsServer) -> i32 {
    // Loopback addresses are reached by the loopback interface, whichever link the server belongs to.
    if in_addr_is_localhost(s.address) {
        return LOOPBACK_IFINDEX;
    }
    s.link.as_ref().map_or(s.ifindex.max(0), |l| l.ifindex)
}

pub fn dns_server_port(s: &DnsServer) -> u16 {
    if s.port > 0 { s.port } else { 53 }
}

/// As far as we know.
pub fn dns_server_dnssec_supported(m: &Manager, server: &DnsServer) -> bool {
    // DNSSEC needs TCP to work, see RFC 5966.
    dns_server_get_dnssec_mode(m, server) == DnssecMode::Yes
        || !(server.packet_bad_opt.get()
            || server.packet_rrsig_missing.get()
            || server.packet_do_off.get()
            || server.n_failed_tcp.get() >= DNS_SERVER_FEATURE_RETRY_ATTEMPTS)
}

pub fn dns_server_warn_downgrade(server: &DnsServer) {
    if server.warned_downgrade.replace(true) {
        return;
    }
    let name = dns_server_string_full(server);
    log_struct!(
        LOG_NOTICE,
        [
            "MESSAGE_ID" => SD_MESSAGE_DNSSEC_DOWNGRADE,
            "DNS_SERVER" => name,
            "DNS_SERVER_FEATURE_LEVEL" => server.possible_feature_level.get(),
        ],
        "Server {name} does not support DNSSEC, downgrading to non-DNSSEC mode."
    );
}

pub fn dns_server_find(
    servers: &List<DnsServer>,
    in_addr: IpAddr,
    port: u16,
    ifindex: i32,
    name: Option<&str>,
) -> Option<Rc<DnsServer>> {
    servers.find(|s| {
        s.address == in_addr
            && s.port == port
            && s.ifindex == ifindex
            && s.server_name.as_deref() == name
    })
}

/// The functions that go through a list of servers take [`List::to_vec`] of it.
pub fn dns_server_unlink_all(m: &mut Manager, servers: Vec<Rc<DnsServer>>) {
    for s in servers {
        dns_server_unlink(m, &s);
    }
}

pub fn dns_server_unlink_on_reload(m: &mut Manager, servers: Vec<Rc<DnsServer>>) {
    for s in servers {
        if s.config_source == ResolveConfigSource::File {
            dns_server_unlink(m, &s);
        }
    }
}

pub fn dns_server_unlink_marked(m: &mut Manager, servers: Vec<Rc<DnsServer>>) -> bool {
    let mut changed = false;
    for s in servers {
        if s.marked.get() {
            dns_server_unlink(m, &s);
            changed = true;
        }
    }
    changed
}

pub fn dns_server_mark_all(servers: &List<DnsServer>) {
    for s in servers.to_vec() {
        s.marked.set(true);
    }
}

fn manager_add_dns_server_by_string(m: &mut Manager, type_: DnsServerType, word: &str) -> Result {
    let a = in_addr_port_ifindex_name_from_string_auto(word)?;

    // Silently filter out 0.0.0.0, 127.0.0.53, 127.0.0.54 (our own stub DNS listener).
    if !dns_server_address_valid(a.address) {
        return Ok(());
    }
    // By default, the port number is determined with the feature level. See dns_transaction_port() and dns_server_port().
    let port = if matches!(a.port, 53 | 853) {
        0
    } else {
        a.port
    };

    let name = a.server_name.as_deref();
    let list = match type_ {
        DnsServerType::Fallback => &m.fallback_dns_servers,
        _ => &m.dns_servers,
    };
    if let Some(s) = dns_server_find(list, a.address, port, a.ifindex, name) {
        // Without the mark it is not one that ceased to exist.
        dns_server_move_back_and_unmark(m, &s);
        return Ok(());
    }
    let source = ResolveConfigSource::File;
    dns_server_new(
        m, type_, None, None, a.address, port, a.ifindex, name, source,
    )
    .map(drop)
}

pub fn manager_parse_dns_server_string_and_warn(
    m: &mut Manager,
    type_: DnsServerType,
    string: &str,
) -> Result {
    let mut p = Some(string);
    while let Some(word) = extract_first_word(&mut p, None, ExtractFlags::empty())? {
        if let Err(e) = manager_add_dns_server_by_string(m, type_, &word) {
            log_warning_errno!(e, "Failed to add DNS server address '{word}', ignoring");
        }
    }
    Ok(())
}

/// Of a setting: the domain itself, and whether it is for routing only.
pub fn parse_search_domain(domain: &str) -> (&str, bool) {
    let (name, route_only) = match domain.strip_prefix('~') {
        Some(name) => (name, true),
        None => (domain, false),
    };
    if dns_name_is_root(name) || name == "*" {
        (".", true)
    } else {
        (name, route_only)
    }
}

fn manager_add_search_domain_by_string(m: &mut Manager, domain: &str) -> Result {
    let (domain, route_only) = parse_search_domain(domain);
    let d = match dns_search_domain_find(&m.search_domains, domain)? {
        Some(d) => {
            dns_search_domain_move_back_and_unmark(m, &d);
            d
        }
        None => dns_search_domain_new(m, DnsSearchDomainType::System, None, None, domain)?,
    };
    d.route_only.set(route_only);
    Ok(())
}

/// The error is about the syntax of the string. What is wrong with a single domain is only logged.
pub fn manager_parse_search_domains_and_warn(m: &mut Manager, string: &str) -> Result {
    let mut p = Some(string);
    while let Some(word) = extract_first_word(&mut p, None, ExtractFlags::UNQUOTE)? {
        if let Err(e) = manager_add_search_domain_by_string(m, &word) {
            log_warning_errno!(e, "Failed to add search domain '{word}', ignoring");
        }
    }
    Ok(())
}

pub fn manager_get_first_dns_server(m: &Manager, t: DnsServerType) -> Option<Rc<DnsServer>> {
    match t {
        DnsServerType::System => m.dns_servers.first(),
        DnsServerType::Fallback => m.fallback_dns_servers.first(),
        DnsServerType::Link | DnsServerType::Delegate => None,
    }
}

pub fn manager_set_dns_server(m: &mut Manager, s: Option<&Rc<DnsServer>>) {
    if same(m.current_dns_server.as_ref(), s) {
        return;
    }

    if let Some(s) = s {
        // To switch from the configured servers to the fallback ones or back is noteworthy, and possibly a configuration issue.
        let level = if dns_server_is_fallback(Some(s))
            != dns_server_is_fallback(m.current_dns_server.as_ref())
        {
            LOG_NOTICE
        } else {
            LOG_DEBUG
        };
        sd_basic::log_full!(
            level,
            "Switching to {} DNS server {}.",
            s.type_,
            dns_server_string_full(s)
        );
    }

    if let Some(old) = std::mem::replace(&mut m.current_dns_server, s.map(dns_server_ref)) {
        dns_server_unref(m, old);
    }

    // What is in the cache stays useful if stale records may be served.
    if let Some(scope) = &m.unicast_scope
        && m.stale_retention_usec == 0
    {
        dns_cache_flush(&mut scope.cache.borrow_mut());
    }
    let _ = manager_send_changed(m, &["CurrentDNSServer"]);
    let _ = manager_send_dns_configuration_changed(m, None, false);
}

/// Apart from the global scope, which is handled separately.
fn manager_search_default_route_dns_server(m: &Manager) -> bool {
    m.dns_scopes.to_vec().iter().any(|scope| {
        scope.origin != DnsScopeOrigin::Global
            && dns_scope_get_n_dns_servers(m, scope) != 0
            && dns_scope_is_default_route(scope)
    })
}

pub fn manager_get_dns_server(m: &mut Manager) -> Option<Rc<DnsServer>> {
    let is_stub = |m: &Manager| {
        m.current_dns_server
            .as_ref()
            .is_some_and(|s| manager_server_is_stub(m, s))
    };

    let _ = manager_read_resolv_conf(m);

    if m.current_dns_server.is_none() || is_stub(m) {
        let first = m.dns_servers.first();
        manager_set_dns_server(m, first.as_ref());
    }
    while is_stub(m) {
        manager_next_dns_server(m, None);
        let first = m.dns_servers.first();
        if same(m.current_dns_server.as_ref(), first.as_ref()) {
            manager_set_dns_server(m, None);
        }
    }

    // If there are none on any links or delegates either, use the fallback servers.
    if m.current_dns_server.is_none() && !manager_search_default_route_dns_server(m) {
        let first = m.fallback_dns_servers.first();
        manager_set_dns_server(m, first.as_ref());
    }
    m.current_dns_server.clone()
}

/// If there is an `if_current`, the server is changed only if it is the one in use.
pub fn manager_next_dns_server(m: &mut Manager, if_current: Option<&Rc<DnsServer>>) {
    if if_current.is_some() && !same(m.current_dns_server.as_ref(), if_current) {
        return;
    }
    // If there is none, then the next manager_get_dns_server() will find one.
    let Some(current) = m.current_dns_server.clone() else {
        return;
    };
    // One that was unlinked has no next one, start from the beginning of the list then.
    let list = siblings(m, &current);
    let next = list.next(&current).or_else(|| list.first());
    manager_set_dns_server(m, next.as_ref());
}

pub fn dns_server_get_dnssec_mode(m: &Manager, s: &DnsServer) -> DnssecMode {
    match &s.link {
        Some(l) => link_get_dnssec_mode(m, l),
        None => manager_get_dnssec_mode(m),
    }
}

pub fn dns_server_get_dns_over_tls_mode(m: &Manager, s: &DnsServer) -> DnsOverTlsMode {
    match &s.link {
        Some(l) => link_get_dns_over_tls_mode(m, l),
        None => manager_get_dns_over_tls_mode(m),
    }
}

pub fn dns_server_get_mtu(m: &Manager, s: &DnsServer) -> usize {
    let mtu = s.link.as_ref().map_or(0, |l| l.mtu.get());
    if mtu != 0 {
        mtu as usize
    } else {
        manager_find_mtu(m) as usize
    }
}

/// Of the scope this server belongs to, if it is the current one there.
pub fn dns_server_flush_cache(m: &mut Manager, s: &Rc<DnsServer>) {
    let current = match (&s.link, &s.delegate) {
        (Some(l), _) => l.current_dns_server.get(),
        (_, Some(d)) => d.current_dns_server.get(),
        _ => m.current_dns_server.clone(),
    };
    if !same(current.as_ref(), Some(s)) {
        return;
    }
    // What is in the cache stays useful if stale records may be served.
    if let Some(scope) = scope_of(m, s)
        && m.stale_retention_usec == 0
    {
        dns_cache_flush(&mut scope.cache.borrow_mut());
    }
}

pub fn dns_server_reset_features(m: &mut Manager, s: &Rc<DnsServer>) {
    s.verified_feature_level.set(None);
    s.possible_feature_level.set(DnsServerFeatureLevel::BEST);
    s.received_udp_fragment_max.set(DNS_PACKET_UNICAST_SIZE_MAX);
    s.packet_bad_opt.set(false);
    s.packet_rrsig_missing.set(false);
    s.packet_do_off.set(false);
    s.features_grace_period_usec
        .set(DNS_SERVER_FEATURE_GRACE_PERIOD_MIN_USEC);
    s.warned_downgrade.set(false);
    dns_server_reset_counters(m, s);

    // Let's close the default stream, so that we reprobe with the new features.
    dns_server_unref_stream(m, s);
}

pub fn dns_server_reset_features_all(m: &mut Manager, servers: Vec<Rc<DnsServer>>) {
    for s in servers {
        dns_server_reset_features(m, &s);
    }
}

fn yes_no(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

pub fn dns_server_dump(m: &Manager, s: &DnsServer, f: &mut dyn std::io::Write) {
    let interface = match &s.link {
        Some(l) if s.type_ == DnsServerType::Link => format!(" interface={}", l.ifname()),
        _ => String::new(),
    };
    let verified = s.verified_feature_level.get();
    // This goes to memory.
    let _ = write!(
        f,
        "[Server {} type={}{interface}]\n\
         \tVerified feature level: {}\n\
         \tPossible feature level: {}\n\
         \tDNSSEC Mode: {}\n\
         \tCan do DNSSEC: {}\n\
         \tMaximum UDP fragment size received: {}\n\
         \tFailed UDP attempts: {}\n\
         \tFailed TCP attempts: {}\n\
         \tSeen truncated packet: {}\n\
         \tSeen OPT RR getting lost: {}\n\
         \tSeen RRSIG RR missing: {}\n\
         \tSeen invalid packet: {}\n\
         \tServer dropped DO flag: {}\n",
        dns_server_string_full(s),
        s.type_,
        strna(verified.map(DnsServerFeatureLevel::as_str)),
        s.possible_feature_level.get(),
        dns_server_get_dnssec_mode(m, s),
        yes_no(dns_server_dnssec_supported(m, s)),
        s.received_udp_fragment_max.get(),
        s.n_failed_udp.get(),
        s.n_failed_tcp.get(),
        yes_no(s.packet_truncated.get()),
        yes_no(s.packet_bad_opt.get()),
        yes_no(s.packet_rrsig_missing.get()),
        yes_no(s.packet_invalid.get()),
        yes_no(s.packet_do_off.get()),
    );
}

/// The stream and the server refer to each other. The destructor of the stream looks whether it is still registered with the server,
/// hence it is taken out of there first.
pub fn dns_server_unref_stream(m: &mut Manager, s: &Rc<DnsServer>) {
    if let Some(stream) = s.stream.take() {
        dns_stream_unref(m, stream);
    }
}

fn scope_of(m: &Manager, s: &DnsServer) -> Option<Rc<DnsScope>> {
    match (&s.link, &s.delegate) {
        (Some(l), _) => l.unicast_scope.get(),
        (_, Some(d)) => d.scope.get(),
        _ => m.unicast_scope.clone(),
    }
}

pub fn dns_server_scope(m: &Manager, s: &DnsServer) -> Option<Rc<DnsScope>> {
    debug_assert!(s.linked.get(), "the server was removed");
    scope_of(m, s)
}

pub fn dns_server_is_fallback(s: Option<&Rc<DnsServer>>) -> bool {
    s.is_some_and(|s| s.type_ == DnsServerType::Fallback)
}

pub fn dns_server_dump_state_to_json(m: &Manager, server: &DnsServer) -> Result<Value> {
    let full = dns_server_string_full(server);
    let verified = server.verified_feature_level.get();
    let mut b = Builder::new()
        .string("Server", &*full)
        .string("Type", server.type_.as_str());
    if let Some(l) = &server.link {
        b = b
            .string("Interface", l.ifname.borrow().as_deref())
            .integer("InterfaceIndex", l.ifindex);
    }
    Ok(b.string(
        "VerifiedFeatureLevel",
        strna(verified.map(DnsServerFeatureLevel::as_str)),
    )
    .string(
        "PossibleFeatureLevel",
        server.possible_feature_level.get().as_str(),
    )
    .string("DNSSECMode", dns_server_get_dnssec_mode(m, server).as_str())
    .boolean("DNSSECSupported", dns_server_dnssec_supported(m, server))
    .unsigned(
        "ReceivedUDPFragmentMax",
        server.received_udp_fragment_max.get() as u64,
    )
    .unsigned("FailedUDPAttempts", server.n_failed_udp.get())
    .unsigned("FailedTCPAttempts", server.n_failed_tcp.get())
    .boolean("PacketTruncated", server.packet_truncated.get())
    .boolean("PacketBadOpt", server.packet_bad_opt.get())
    .boolean("PacketRRSIGMissing", server.packet_rrsig_missing.get())
    .boolean("PacketInvalid", server.packet_invalid.get())
    .boolean("PacketDoOff", server.packet_do_off.get())
    .build())
}

pub fn dns_server_dump_configuration_to_json(server: &DnsServer) -> Result<Value> {
    let ifindex = dns_server_ifindex(server);
    let accessible = dns_server_is_accessible(server).unwrap_or_else(|e| {
        log_debug_errno!(
            e,
            "Failed to check if {} is accessible, assume not",
            dns_server_string_full(server)
        );
        false
    });
    let address = match server.address {
        IpAddr::V4(a) => a.octets().to_vec(),
        IpAddr::V6(a) => a.octets().to_vec(),
    };
    Ok(Builder::new()
        .string_non_empty("addressString", &*dns_server_string(server))
        .byte_array("address", &address)
        .integer("family", in_addr_family(server.address))
        .unsigned("port", dns_server_port(server))
        .pair_condition(ifindex > 0, "ifindex", ifindex)
        .string_non_empty("name", server.server_name.as_deref())
        .boolean("accessible", accessible)
        .build())
}

/// Whether there is a route. Nothing is sent. An unexpected error says nothing about that, hence it is not remembered.
pub fn dns_server_is_accessible(s: &DnsServer) -> Result<bool> {
    if let Some(accessible) = s.accessible.get() {
        return Ok(accessible);
    }

    let sa = Sockaddr::from_in_addr(s.address, dns_server_port(s));
    let fd = socket(sa.family(), libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0)?;
    if s.address.is_ipv6() && in_addr_is_link_local(s.address) {
        // Connecting to a link-local address requires binding to an interface.
        socket_bind_to_ifindex(fd.as_fd(), dns_server_ifindex(s))?;
    }
    let accessible = match connect(fd.as_fd(), &sa) {
        Ok(()) => true,
        Err(
            Errno::ENETUNREACH
            | Errno::EHOSTDOWN
            | Errno::EHOSTUNREACH
            | Errno::ENETDOWN
            | Errno::ENETRESET
            | Errno::ENONET,
        ) => false,
        Err(e) => return Err(e),
    };
    s.accessible.set(Some(accessible));
    Ok(accessible)
}

pub fn dns_server_reset_accessible(s: &DnsServer) {
    s.accessible.set(None);
}

pub fn dns_server_reset_accessible_all(servers: &List<DnsServer>) {
    for s in servers.to_vec() {
        dns_server_reset_accessible(&s);
    }
}

#[cfg(test)]
#[path = "tests/dns_server.rs"]
mod tests;
