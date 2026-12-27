//! The DNS server for local clients on 127.0.0.53 and 127.0.0.54, and on the addresses of `DNSStubListenerExtra=`.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::os::fd::FromRawFd;
use std::sync::OnceLock;

use nix::sys::socket::{SockFlag, accept4};
use sd_basic::capability_util::have_effective_cap;
use sd_basic::errno::errno_is_accept_again;
use sd_basic::id128::{Id128, sd_id128_get_machine_app_specific};
use sd_basic::in_addr_util::{in_addr_family, in_addr_is_localhost, in_addr_port_to_string};
use sd_basic::socket_address::{Sockaddr, bind, setsockopt_int};
use sd_basic::socket_util::{
    SOMAXCONN_DELUXE, socket, socket_bind_to_ifindex, socket_set_freebind, socket_set_recvfragsize,
    socket_set_recvpktinfo, socket_set_recvttl, socket_set_ttl,
};
use sd_basic::string_table;
use sd_basic::time::timestamp_is_set;
use sd_dns::dns_answer::*;
use sd_dns::dns_packet::*;
use sd_dns::dns_question::*;
use sd_dns::dns_type::{dns_type_is_dnssec, dns_type_is_obsolete, dns_type_is_zone_transfer};
use sd_dns::resolve_util::{INADDR_DNS_PROXY_STUB, INADDR_DNS_STUB};
use sd_dns::resolved_def::*;

use crate::dns_query::*;
use crate::dns_stream::*;
use crate::manager::{
    LOOPBACK_IFINDEX, manager_packet_from_our_transaction, manager_recv, manager_send,
    socket_disable_pmtud,
};
use crate::prelude::*;

/// The MTU of the loopback device is 64K on Linux, advertise that as maximum datagram size, but subtract the Ethernet, IP and
/// UDP header sizes.
const ADVERTISE_DATAGRAM_SIZE_MAX: u16 = (65536 - 14 - 20 - 8) as u16;

/// On the extra stubs, use a more conservative choice.
const ADVERTISE_EXTRA_DATAGRAM_SIZE_MAX: u16 = DNS_PACKET_UNICAST_SIZE_LARGE_MAX as u16;

string_table! {
    pub enum DnsStubListenerMode { No = "no", Udp = "udp", Tcp = "tcp", Yes = "yes" }
}

impl DnsStubListenerMode {
    pub fn udp(self) -> bool {
        matches!(self, Self::Udp | Self::Yes)
    }

    pub fn tcp(self) -> bool {
        matches!(self, Self::Tcp | Self::Yes)
    }
}

/// `stub_packet_hash_ops`: the same client asked the same, as far as the header tells.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StubPacket {
    protocol: DnsProtocol,
    family: i32,
    sender: Option<IpAddr>,
    ipproto: i32,
    sender_port: u16,
    header: Vec<u8>,
}

impl StubPacket {
    pub fn new(p: &DnsPacket) -> Self {
        Self {
            protocol: p.protocol,
            family: p.family,
            sender: p.sender,
            ipproto: p.ipproto,
            sender_port: p.sender_port,
            header: p.data()[..DNS_PACKET_HEADER_SIZE].to_vec(),
        }
    }
}

pub struct DnsStubListenerExtra {
    pub mode: DnsStubListenerMode,

    pub address: IpAddr,
    /// 0 stands for the default.
    pub port: u16,

    pub udp_event_source: Cell<Option<SourceId>>,
    pub tcp_event_source: Cell<Option<SourceId>>,

    pub queries_by_packet: RefCell<HashMap<StubPacket, Rc<DnsQuery>>>,
}

/// `dns_stub_listener_extra_hash_ops`
impl PartialEq for DnsStubListenerExtra {
    fn eq(&self, other: &Self) -> bool {
        (self.mode, self.address, self.port) == (other.mode, other.address, other.port)
    }
}

impl Eq for DnsStubListenerExtra {}

impl Hash for DnsStubListenerExtra {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (self.mode, self.address, self.port).hash(state);
    }
}

pub fn dns_stub_listener_extra_new(
    mode: DnsStubListenerMode,
    address: IpAddr,
    port: u16,
) -> Rc<DnsStubListenerExtra> {
    Rc::new(DnsStubListenerExtra {
        mode,
        address,
        port,
        udp_event_source: Cell::new(None),
        tcp_event_source: Cell::new(None),
        queries_by_packet: RefCell::default(),
    })
}

pub fn dns_stub_listener_extra_port(p: &DnsStubListenerExtra) -> u16 {
    if p.port > 0 { p.port } else { 53 }
}

pub fn dns_stub_listener_extra_free(m: &mut Manager, p: &Rc<DnsStubListenerExtra>) {
    event_source_disable_unref(m.event_loop(), &p.udp_event_source);
    event_source_disable_unref(m.event_loop(), &p.tcp_event_source);

    for s in m.dns_streams.to_vec() {
        if s.stub_listener_extra.is(p) {
            s.stub_listener_extra.take();
        }
    }

    for q in m.dns_queries.to_vec() {
        if q.stub_listener_extra.is(p) {
            q.stub_listener_extra.take();
        }
    }

    let queries = p.queries_by_packet.take();
    drop(queries);
}

/// The type of a listening socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StubType {
    Udp,
    Tcp,
}

impl StubType {
    fn socket_type(self) -> i32 {
        match self {
            Self::Udp => libc::SOCK_DGRAM,
            Self::Tcp => libc::SOCK_STREAM,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Udp => "UDP",
            Self::Tcp => "TCP",
        }
    }
}

fn reply_add_with_rrsig(reply: &mut DnsAnswer, item: &DnsAnswerItem, with_rrsig: bool) -> Result {
    dns_answer_add(
        reply,
        &item.rr,
        item.ifindex,
        item.flags,
        item.rrsig.as_ref(),
    )?;

    if with_rrsig && let Some(rrsig) = &item.rrsig {
        dns_answer_add(reply, rrsig, item.ifindex, item.flags, None)?;
    }

    Ok(())
}

/// Copies all records of the answer that match the question, and those that say where to go on.
fn dns_stub_collect_answer_by_question(
    reply: &mut DnsAnswer,
    answer: &DnsAnswer,
    question: &DnsQuestion,
    with_rrsig: bool,
) -> Result {
    for item in answer {
        if !dns_question_matches_rr(question, &item.rr, None)?
            && !dns_question_matches_cname_or_dname(question, &item.rr, None)?
        {
            continue;
        }

        // Without a section the record will be put in the answer section.
        let item = DnsAnswerItem {
            flags: item.flags - DnsAnswerFlags::MASK_SECTIONS,
            ..item.clone()
        };
        reply_add_with_rrsig(reply, &item, with_rrsig)?;
    }

    Ok(())
}

/// Copies all records from this section, or from none if `section` is empty, that are not excluded.
fn dns_stub_collect_answer_by_section(
    reply: &mut DnsAnswer,
    answer: &DnsAnswer,
    section: DnsAnswerFlags,
    exclude: [&DnsAnswer; 2],
    with_dnssec: bool,
) -> Result {
    for item in answer {
        if exclude.iter().any(|a| dns_answer_contains(a, &item.rr))
            || (!with_dnssec && dns_type_is_dnssec(item.rr.key.type_))
            || item.flags & DnsAnswerFlags::MASK_SECTIONS != section
        {
            continue;
        }

        reply_add_with_rrsig(reply, item, with_dnssec)?;
    }

    Ok(())
}

/// Divides the records we have among the sections of the reply, much like the DNS server did that sent them to us. Not all come
/// from one, and thus have a section. So whatever answers the question is in the answer section, no matter what the record says,
/// the rest of the authority section stays there, and all others are additional.
fn dns_stub_assign_sections(q: &DnsQuery, question: &DnsQuestion, edns0_do: bool) -> Result {
    let answer = q.answer.borrow().clone();

    let mut reply_answer = q.reply_answer.borrow_mut();
    dns_stub_collect_answer_by_question(&mut reply_answer, &answer, question, edns0_do)?;

    let mut reply_authoritative = q.reply_authoritative.borrow_mut();
    dns_stub_collect_answer_by_section(
        &mut reply_authoritative,
        &answer,
        DnsAnswerFlags::SECTION_AUTHORITY,
        [&reply_answer, &DnsAnswer::default()],
        edns0_do,
    )?;

    let mut reply_additional = q.reply_additional.borrow_mut();
    for section in [
        DnsAnswerFlags::SECTION_ANSWER,
        DnsAnswerFlags::SECTION_ADDITIONAL,
        DnsAnswerFlags::empty(),
    ] {
        dns_stub_collect_answer_by_section(
            &mut reply_additional,
            &answer,
            section,
            [&reply_answer, &reply_authoritative],
            edns0_do,
        )?;
    }

    Ok(())
}

/// Returns whether it is truncated, too.
fn dns_stub_make_reply_packet(max_size: usize, q: &DnsQuestion) -> Result<(DnsPacket, bool)> {
    let mut p = dns_packet_new(DnsProtocol::Dns, 0, max_size)?;

    let tc = match dns_packet_append_question(&mut p, q) {
        Err(Errno::EMSGSIZE) => true,
        r => r.map(|()| false)?,
    };

    p.set_qdcount(dns_question_size(q) as u16);

    Ok((p, tc))
}

/// Returns whether anything of importance is missing for want of space: a record that answers the question, or with DNSSEC one
/// from the authority section.
fn dns_stub_add_reply_packet_body(
    p: &mut DnsPacket,
    answer: &DnsAnswer,
    authoritative: &DnsAnswer,
    additional: &DnsAnswer,
    edns0_do: bool,
) -> Result<bool> {
    let (mut n_answer, mut n_authoritative, mut n_additional) = (0, 0, 0);

    let mut fits = |a, n| match dns_packet_append_answer(p, a, n) {
        Err(Errno::EMSGSIZE) => Ok(false),
        r => r.map(|()| true),
    };
    let tc = if !fits(answer, &mut n_answer)? {
        true
    } else if !fits(authoritative, &mut n_authoritative)? {
        edns0_do
    } else {
        fits(additional, &mut n_additional)?;
        false
    };

    p.set_ancount(n_answer as u16);
    p.set_nscount(n_authoritative as u16);
    p.set_arcount(n_additional as u16);
    Ok(tc)
}

/// Our identifier for RFC 5001, by which clients can tell whether an answer is from us or from a server behind us. It is a different
/// one on each host, but does not tell which host it is.
fn nsid_string() -> Option<&'static str> {
    static BUFFER: OnceLock<String> = OnceLock::new();

    if let Some(s) = BUFFER.get() {
        return Some(s);
    }

    match sd_id128_get_machine_app_specific(Id128::make("edd3125d16b941f9a1495fab1562ab27")) {
        Ok(id) => Some(BUFFER.get_or_init(|| format!("{id}.resolved.systemd.io"))),
        Err(r) => {
            log_debug_errno!(r, "Failed to determine machine ID, ignoring");
            None
        }
    }
}

/// The header and OPT record of a reply.
struct ReplyEnd {
    id: u16,
    rcode: i32,
    /// The bits of the header.
    tc: bool,
    aa: bool,
    rd: bool,
    ad: bool,
    cd: bool,
    /// Whether there is an OPT record, and what is in it.
    add_opt: bool,
    edns0_do: bool,
    max_udp_size: u16,
    nsid: bool,
}

fn dns_stub_finish_reply_packet(p: &mut DnsPacket, mut end: ReplyEnd) -> Result {
    if end.add_opt {
        let nsid = if end.nsid { nsid_string() } else { None };
        match dns_packet_append_opt(p, end.max_udp_size, end.edns0_do, false, nsid, end.rcode) {
            // Hit the size limit? then indicate truncation
            Err(Errno::EMSGSIZE) => end.tc = true,
            Err(r) => return Err(r),
            Ok(_) => (),
        }
    } else if end.rcode > 0xF {
        // Without EDNS it has 4 bits.
        end.rcode = DNS_RCODE_SERVFAIL;
    }

    p.set_id(end.id);

    // The AD bit may be set even if the client did not set DO, see RFC 6840, section 5.7.
    p.set_flags(dns_packet_make_flags(
        true, 0, end.aa, end.tc, end.rd, true, end.ad, end.cd, end.rcode,
    ));

    Ok(())
}

/// Whether it is the DNS "proxy" stub, i.e. where we unconditionally enable bypass mode.
fn address_is_proxy(a: Option<IpAddr>) -> bool {
    a.is_some_and(|a| a == INADDR_DNS_PROXY_STUB)
}

/// What to send with. If we know the extra listener it is his, otherwise go via the address to send from.
fn find_socket(
    m: &mut Manager,
    l: Option<&Rc<DnsStubListenerExtra>>,
    listen_address: Option<IpAddr>,
) -> Result<SourceId> {
    match l {
        Some(l) => manager_dns_stub_fd_extra(m, l, StubType::Udp)?.ok_or(Errno::EPERM),
        None => {
            let address = listen_address.ok_or(Errno::EAFNOSUPPORT)?;
            manager_dns_stub_fd(m, address, StubType::Udp)
        }
    }
}

fn dns_stub_send(
    m: &mut Manager,
    l: Option<&Rc<DnsStubListenerExtra>>,
    s: Option<&Rc<DnsStream>>,
    p: &DnsPacket,
    reply: DnsPacket,
) -> Result {
    let r = if let Some(s) = s {
        dns_stream_write_packet(m, s, &Rc::new(reply))
    } else {
        let source = find_socket(m, l, p.destination)?;

        let ifindex = if address_is_proxy(p.destination) && p.ifindex == 0 {
            LOOPBACK_IFINDEX // manager_recv() made it 0
        } else if address_is_proxy(p.destination) || l.is_some() {
            p.ifindex
        } else {
            LOOPBACK_IFINDEX
        };

        let fd = m.daemon.event.io_fd(source).ok_or(Errno::EBADF)?;
        // SAFETY: it belongs to the event source, which nobody can remove while the manager is borrowed.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) };
        let sender = p.sender.ok_or(Errno::EAFNOSUPPORT)?;

        // Without a source address the kernel would choose 127.0.0.1 from the routing table, rather than 127.0.0.53.
        manager_send(m, fd, ifindex, sender, p.sender_port, p.destination, &reply)
    };
    r.map_err(|r| log_debug_errno!(r, "Failed to send reply packet"))
}

/// What the client sent. All queries of the stub have this until they are freed.
#[expect(
    clippy::expect_used,
    reason = "C asserts this as well: dns_stub_process_query() sets it before the query starts"
)]
fn request_packet(q: &DnsQuery) -> Rc<DnsPacket> {
    q.request_packet
        .get()
        .expect("the query is not one of the stub")
}

/// Whether to set DO in the reply: only if the client did, and we did DNSSEC validation, or the data is authentic for another
/// reason, or the client wants no validation.
fn dns_stub_reply_with_edns0_do(q: &DnsQuery) -> bool {
    let request = request_packet(q);
    dns_packet_do(&request)
        && (q.answer_dnssec_result.get().is_some()
            || dns_query_fully_authenticated(q)
            || request.cd())
}

/// With a chain of CNAMEs the sections come from several packets, so that a record may be additional in one of them and the answer
/// in the next. Such ones are removed from the lower section, all with the same key together, since a set of records must not be
/// divided among sections.
fn dns_stub_suppress_duplicate_section_rrs(q: &DnsQuery) {
    let answer = q.reply_answer.borrow();
    let mut authoritative = q.reply_authoritative.borrow_mut();
    let mut additional = q.reply_additional.borrow_mut();

    let _ = dns_answer_remove_by_answer_keys(&mut authoritative, &answer);
    let _ = dns_answer_remove_by_answer_keys(&mut additional, &answer);
    let _ = dns_answer_remove_by_answer_keys(&mut additional, &authoritative);
}

fn advertised_size(l: Option<&Rc<DnsStubListenerExtra>>) -> u16 {
    match l {
        Some(_) => ADVERTISE_EXTRA_DATAGRAM_SIZE_MAX,
        None => ADVERTISE_DATAGRAM_SIZE_MAX,
    }
}

fn dns_stub_send_reply(m: &mut Manager, q: &DnsQuery, rcode: i32) -> Result {
    let request = request_packet(q);
    let l = q.stub_listener_extra.get();
    let edns0_do = dns_stub_reply_with_edns0_do(q);

    let (mut reply, mut truncated) =
        dns_stub_make_reply_packet(dns_packet_payload_size_max(&request), &request.question())
            .map_err(|r| log_debug_errno!(r, "Failed to build reply packet"))?;

    dns_stub_suppress_duplicate_section_rrs(q);

    truncated |= dns_stub_add_reply_packet_body(
        &mut reply,
        &q.reply_answer.borrow(),
        &q.reply_authoritative.borrow(),
        &q.reply_additional.borrow(),
        edns0_do,
    )
    .map_err(|r| log_debug_errno!(r, "Failed to append reply packet body"))?;

    dns_stub_finish_reply_packet(
        &mut reply,
        ReplyEnd {
            id: request.id(),
            rcode,
            tc: truncated,
            aa: dns_query_fully_authoritative(q),
            rd: request.rd(),
            ad: (request.ad() || dns_packet_do(&request)) && dns_query_fully_authenticated(q),
            cd: q.flags.get() & SD_RESOLVED_NO_VALIDATE != 0,
            add_opt: request.opt().is_some(),
            edns0_do,
            max_udp_size: advertised_size(l.as_ref()),
            nsid: dns_packet_has_nsid_request(&request) == Ok(true) && l.is_none(),
        },
    )
    .map_err(|r| log_debug_errno!(r, "Failed to build failure packet"))?;

    dns_stub_send(
        m,
        l.as_ref(),
        q.request_stream.get().as_ref(),
        &request,
        reply,
    )
}

fn dns_stub_send_failure(
    m: &mut Manager,
    l: Option<&Rc<DnsStubListenerExtra>>,
    s: Option<&Rc<DnsStream>>,
    p: &DnsPacket,
    rcode: i32,
) -> Result {
    let (mut reply, truncated) =
        dns_stub_make_reply_packet(dns_packet_payload_size_max(p), &p.question())
            .map_err(|r| log_debug_errno!(r, "Failed to make failure packet"))?;

    dns_stub_finish_reply_packet(
        &mut reply,
        ReplyEnd {
            id: p.id(),
            rcode,
            tc: truncated,
            aa: false,
            rd: p.rd(),
            ad: false,
            cd: p.cd(),
            add_opt: p.opt().is_some(),
            edns0_do: dns_packet_do(p),
            max_udp_size: advertised_size(l),
            nsid: dns_packet_has_nsid_request(p) == Ok(true) && l.is_none(),
        },
    )
    .map_err(|r| log_debug_errno!(r, "Failed to build failure packet"))?;

    dns_stub_send(m, l, s, p, reply)
}

fn update_flag(p: &mut DnsPacket, flag: u16, b: bool) {
    p.set_flags(if b {
        p.flags() | flag
    } else {
        p.flags() & !flag
    });
}

/// Makes a reply to `request` from the packet of a DNS server. Public only for its test.
pub fn dns_stub_patch_bypass_reply_packet(
    original: &DnsPacket,
    request: &DnsPacket,
    validated: bool,
    authenticated: bool,
) -> Result<DnsPacket> {
    let mut c = dns_packet_dup(original)?;

    // Extract the packet, so that we know where the OPT field is.
    dns_packet_extract(&c)?;

    c.set_id(request.id());

    // Patch in our own maximum datagram size, if EDNS0 was on.
    dns_packet_patch_max_udp_size(&mut c, ADVERTISE_DATAGRAM_SIZE_MAX)?;

    // Lower all TTLs by the time passed since we received the datagram.
    if timestamp_is_set(original.timestamp) {
        dns_packet_patch_ttls(&mut c, original.timestamp)?;
    }

    // Our connection to the server may have allowed for larger packets than the client does.
    let max_size = dns_packet_payload_size_max(request);
    if c.size() > max_size {
        log_debug!(
            "Artificially truncating stub response, as advertised size of client is smaller than upstream one."
        );
        dns_packet_truncate_rrs(&mut c, max_size, request.opt().is_some())?;
        update_flag(&mut c, DNS_PACKET_FLAG_TC, true);
    }

    // The CD bit stays if neither we nor the server checked anything.
    update_flag(&mut c, DNS_PACKET_FLAG_CD, original.cd() && !validated);

    // Ensure we don't pass along an untrusted ad flag for bypass packets.
    update_flag(&mut c, DNS_PACKET_FLAG_AD, authenticated);

    Ok(c)
}

fn dns_stub_query_complete(m: &mut Manager, q: &Rc<DnsQuery>) {
    if !dns_stub_query_reply(m, q) {
        dns_query_free(m, q);
    }
}

/// True if the query was started again, because of a CNAME.
fn dns_stub_query_reply(m: &mut Manager, q: &Rc<DnsQuery>) -> bool {
    let request = request_packet(q);

    // Propagate the packet of the server for a bypass query, if it is regular DNS. Those of LLMNR and mDNS are not fully compatible.
    if q.question_bypass.is_some()
        && let Some(answer) = q.answer_full_packet.get()
        && answer.protocol == DnsProtocol::Dns
    {
        match dns_stub_patch_bypass_reply_packet(
            &answer,
            &request,
            q.flags.get() & SD_RESOLVED_NO_VALIDATE == 0,
            q.answer_query_flags.get() & SD_RESOLVED_AUTHENTICATED != 0,
        ) {
            Err(r) => {
                log_debug_errno!(r, "Failed to patch bypass reply packet");
            }
            Ok(reply) => {
                let (l, s) = (q.stub_listener_extra.get(), q.request_stream.get());
                let _ = dns_stub_send(m, l.as_ref(), s.as_ref(), &request, reply);
            }
        }
        return false;
    }

    // Done before following CNAMEs, so that the sections get all records of the chain bit by bit.
    let assign_sections = || {
        dns_stub_assign_sections(
            q,
            &dns_query_question_for_protocol(q, DnsProtocol::Dns),
            dns_stub_reply_with_edns0_do(q),
        )
        .map_err(|r| log_debug_errno!(r, "Failed to assign sections"))
    };
    if assign_sections().is_err() {
        return false;
    }

    let rcode = match q.state.get() {
        DnsTransactionState::Success => {
            let mut first = true;
            loop {
                match dns_query_process_cname_one(m, q) {
                    Err(Errno::ELOOP) => {
                        log_debug!("Detected CNAME loop, returning what we already have.");
                        // As in C, which sends another one below.
                        let _ = dns_stub_send_reply(m, q, q.answer_rcode.get());
                        break;
                    }
                    Err(r) => {
                        log_debug_errno!(r, "Failed to process CNAME");
                        break;
                    }
                    // There is nothing for this question, and there never was a CNAME. So the empty answer is the answer.
                    Ok(DnsQueryCname::NoMatch) if first => break,
                    Ok(DnsQueryCname::NoMatch) => {
                        // The packet has nothing about the target of the CNAME, which we have to ask for then.
                        return dns_query_go(m, q)
                            .map_err(|r| log_debug_errno!(r, "Failed to restart query"))
                            .is_ok();
                    }
                    Ok(result) => {
                        if assign_sections().is_err() {
                            return false;
                        }
                        if result == DnsQueryCname::Match {
                            break;
                        }
                        first = false;
                    }
                }
            }
            q.answer_rcode.get()
        }

        DnsTransactionState::RcodeFailure => q.answer_rcode.get(),

        DnsTransactionState::NotFound => DNS_RCODE_NXDOMAIN,

        // Send nothing, so that the client gets a timeout as well.
        DnsTransactionState::Timeout | DnsTransactionState::AttemptsMaxReached => return false,

        // We're not configured to give answers for this question.
        DnsTransactionState::NoServers => DNS_RCODE_REFUSED,

        DnsTransactionState::RrTypeUnsupported => DNS_RCODE_NOTIMP,

        DnsTransactionState::InvalidReply
        | DnsTransactionState::Errno
        | DnsTransactionState::Aborted
        | DnsTransactionState::DnssecFailed
        | DnsTransactionState::NoTrustAnchor
        | DnsTransactionState::NetworkDown
        | DnsTransactionState::NoSource
        | DnsTransactionState::StubLoop => DNS_RCODE_SERVFAIL,

        #[expect(
            clippy::unreachable,
            reason = "C has assert_not_reached() here: this is called when the query is complete"
        )]
        DnsTransactionState::Null
        | DnsTransactionState::Pending
        | DnsTransactionState::Validating => unreachable!("the query is not complete"),
    };

    let _ = dns_stub_send_reply(m, q, rcode);
    false
}

fn dns_stub_stream_complete(m: &mut Manager, s: &Rc<DnsStream>, error: Option<Errno>) -> Result {
    match error {
        Some(error) => {
            log_debug_errno!(error, "DNS TCP connection terminated, destroying queries");
        }
        None => log_debug!("DNS TCP connection terminated, destroying queries: Success"),
    }

    while let Some(q) = s.queries.first() {
        dns_query_free(m, &q);
    }

    // This is the reference of dns_stream_new(): a connection stays for as long as the client wants.
    dns_stream_unref(m, s.clone());
    Ok(())
}

fn dns_stub_process_query(
    m: &mut Manager,
    l: Option<&Rc<DnsStubListenerExtra>>,
    s: Option<&Rc<DnsStream>>,
    p: &Rc<DnsPacket>,
) {
    assert_eq!(
        p.protocol,
        DnsProtocol::Dns,
        "the packet is not for the stub"
    );

    let is_localhost = |a: Option<IpAddr>| a.is_some_and(in_addr_is_localhost);
    let is_proxy = address_is_proxy(p.destination);

    // 127.0.0.54 is not restricted, since others may redirect to it what comes from outside.
    if l.is_none() && !is_proxy && !(is_localhost(p.sender) && is_localhost(p.destination)) {
        log_warning!("Got packet on unexpected (i.e. non-localhost) IP range, ignoring.");
        return;
    }

    if manager_packet_from_our_transaction(m, p) {
        log_debug!("Got our own packet looped back, ignoring.");
        return;
    }

    let key = StubPacket::new(p);
    let existing = match l {
        Some(l) => l.queries_by_packet.borrow().get(&key).cloned(),
        None => m.stub_queries_by_packet.get(&key).cloned(),
    };
    if existing.is_some_and(|q| q.request_packet.get().as_ref() == Some(p)) {
        log_debug!("Got repeat packet from client, ignoring.");
        return;
    }

    if let Err(r) = dns_packet_extract(p) {
        log_debug_errno!(
            r,
            "Failed to extract resources from incoming packet, ignoring packet"
        );
        let _ = dns_stub_send_failure(m, l, s, p, DNS_RCODE_FORMERR);
        return;
    }

    if !dns_packet_version_supported(p) {
        log_debug!("Got EDNS OPT field with unsupported version number.");
        let _ = dns_stub_send_failure(m, l, s, p, DNS_RCODE_BADVERS);
        return;
    }

    let question = p.question();
    let type_ = dns_question_first_key(&question).map_or(0, |key| key.type_);

    if dns_type_is_obsolete(type_) {
        log_debug!("Got message with obsolete key type, refusing.");
        let _ = dns_stub_send_failure(m, l, s, p, DNS_RCODE_REFUSED);
        return;
    }

    if dns_type_is_zone_transfer(type_) {
        log_debug!("Got request for zone transfer, refusing.");
        let _ = dns_stub_send_failure(m, l, s, p, DNS_RCODE_REFUSED);
        return;
    }

    if !p.rd() {
        // If the "rd" bit is off (i.e. recursion was not requested), then refuse operation.
        log_debug!("Got request with recursion disabled, refusing.");
        let _ = dns_stub_send_failure(m, l, s, p, DNS_RCODE_REFUSED);
        return;
    }

    let mut flags = SD_RESOLVED_PROTOCOLS_ALL;
    let mut bypass = false;
    if is_proxy {
        log_debug!("Got request to DNS proxy address 127.0.0.54, enabling bypass logic.");
        bypass = true;
        flags = SD_RESOLVED_DNS | SD_RESOLVED_NO_ZONE; // Turn off mDNS/LLMNR for proxy stub.
    } else if dns_packet_do(p) {
        log_debug!("Got request with DNSSEC enabled, enabling bypass logic.");
        bypass = true;
    }

    flags |= SD_RESOLVED_NO_SEARCH | SD_RESOLVED_CLAMP_TTL;
    if p.cd() {
        flags |= SD_RESOLVED_NO_VALIDATE | SD_RESOLVED_NO_CACHE;
    }

    let q = if bypass {
        flags |=
            SD_RESOLVED_NO_CNAME | SD_RESOLVED_REQUIRE_PRIMARY | SD_RESOLVED_RELAX_SINGLE_LABEL;
        let none = DnsQuestion::default();
        dns_query_new(m, &none, &none, Some(p), 0, flags)
    } else {
        dns_query_new(m, &question, &question, None, 0, flags)
    };
    let q = match q {
        Ok(q) => q,
        Err(Errno::ENOANO) => {
            let _ = dns_stub_send_failure(m, l, s, p, DNS_RCODE_REFUSED);
            return;
        }
        Err(r) => {
            log_error_errno!(r, "Failed to generate query object");
            let _ = dns_stub_send_failure(m, l, s, p, DNS_RCODE_SERVFAIL);
            return;
        }
    };

    q.request_packet.set(Some(p.clone()));
    // Make sure the stream stays around until we can send a reply through it.
    q.request_stream.set(s.map(dns_stream_ref));
    q.stub_listener_extra.set(l.cloned());
    q.complete.set(Some(dns_stub_query_complete));

    if let Some(s) = s {
        // Remember which queries belong to this stream, so that we can cancel them when the stream is disconnected early.
        s.queries.insert(&q);
    }

    // This is to find repeated packets. Of two with the same header only the first is recognized, which is not that bad.
    match l {
        Some(l) => {
            let mut queries = l.queries_by_packet.borrow_mut();
            queries.entry(key).or_insert_with(|| q.clone());
        }
        None => {
            let queries = &mut m.stub_queries_by_packet;
            queries.entry(key).or_insert_with(|| q.clone());
        }
    }

    if let Err(r) = dns_query_go(m, &q) {
        log_error_errno!(r, "Failed to start query");
        let _ = dns_stub_send_failure(m, l, s, p, DNS_RCODE_SERVFAIL);
        dns_query_free(m, &q);
        return;
    }

    log_debug!("Processing query...");
}

fn on_dns_stub_packet(
    m: &mut Manager,
    fd: BorrowedFd<'_>,
    l: Option<&Rc<DnsStubListenerExtra>>,
) -> Result {
    let Some(p) = manager_recv(m, fd, DnsProtocol::Dns)? else {
        return Ok(());
    };

    if dns_packet_validate_query(&p) == Ok(true) {
        log_debug!("Got DNS stub UDP query packet for id {}", p.id());

        dns_stub_process_query(m, l, None, &p);
    } else {
        log_debug!("Invalid DNS stub UDP packet, ignoring.");
    }

    Ok(())
}

fn on_dns_stub_stream_packet(m: &mut Manager, s: &Rc<DnsStream>, p: &Rc<DnsPacket>) -> Result {
    if dns_packet_validate_query(p) == Ok(true) {
        log_debug!("Got DNS stub TCP query packet for id {}", p.id());

        dns_stub_process_query(m, s.stub_listener_extra.get().as_ref(), Some(s), p);
    } else {
        log_debug!("Invalid DNS stub TCP packet, ignoring.");
    }

    Ok(())
}

fn on_dns_stub_stream(
    m: &mut Manager,
    fd: BorrowedFd<'_>,
    l: Option<&Rc<DnsStubListenerExtra>>,
) -> Result {
    let cfd = match accept4(
        fd.as_raw_fd(),
        SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
    ) {
        // SAFETY: it is a new one, which nobody else has.
        Ok(fd) => unsafe { OwnedFd::from_raw_fd(fd) },
        Err(r) if errno_is_accept_again(r) => return Ok(()),
        Err(r) => return Err(r),
    };

    // The reference to the stream is given back by dns_stub_stream_complete().
    let stream = dns_stream_new(
        m,
        DnsStreamType::Stub,
        DnsProtocol::Dns,
        cfd,
        None,
        on_dns_stub_stream_packet,
        Some(dns_stub_stream_complete),
        DNS_STREAM_STUB_TIMEOUT_USEC,
    )?;

    stream.stub_listener_extra.set(l.cloned());

    Ok(())
}

fn set_dns_stub_common_socket_options(fd: BorrowedFd<'_>, family: i32) -> Result {
    setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, 1)?;
    socket_set_recvpktinfo(fd, family, true)?;
    socket_set_recvttl(fd, family, true)
}

fn set_dns_stub_common_tcp_socket_options(fd: BorrowedFd<'_>) {
    // Everybody appears to pick qlen=5, let's do the same here.
    if let Err(r) = setsockopt_int(fd, libc::IPPROTO_TCP, libc::TCP_FASTOPEN, 5) {
        log_debug_errno!(
            r,
            "Failed to enable TCP_FASTOPEN on TCP listening socket, ignoring"
        );
    }

    if let Err(r) = setsockopt_int(fd, libc::IPPROTO_TCP, libc::TCP_NODELAY, 1) {
        log_debug_errno!(r, "Failed to enable TCP_NODELAY mode, ignoring");
    }
}

/// For sockets that may be reached from outside.
fn set_dns_stub_exposed_udp_socket_options(fd: BorrowedFd<'_>, family: i32) {
    if let Err(r) = socket_disable_pmtud(fd, family) {
        log_debug_errno!(r, "Failed to disable UDP PMTUD, ignoring");
    }

    if let Err(r) = socket_set_recvfragsize(fd, family, true) {
        log_debug_errno!(r, "Failed to enable fragment size reception, ignoring");
    }
}

/// Binds the socket and watches it.
fn dns_stub_listen(
    m: &mut Manager,
    fd: OwnedFd,
    address: IpAddr,
    port: u16,
    type_: StubType,
    l: Option<&Rc<DnsStubListenerExtra>>,
) -> Result<SourceId> {
    bind(fd.as_fd(), &Sockaddr::from_in_addr(address, port))?;

    if type_ == StubType::Tcp {
        // SAFETY: this has no memory to go wrong with.
        Errno::result(unsafe { libc::listen(fd.as_raw_fd(), SOMAXCONN_DELUXE) })?;
    }

    dns_stub_watch(m, fd, type_, l)
}

fn dns_stub_watch(
    m: &mut Manager,
    fd: OwnedFd,
    type_: StubType,
    l: Option<&Rc<DnsStubListenerExtra>>,
) -> Result<SourceId> {
    let extra = l.cloned();
    let source = m.event_loop().add_io_owned(
        fd,
        libc::EPOLLIN as u32,
        Rc::new(move |m, _, fired| {
            let Fired::Io { fd, .. } = fired else {
                return Ok(());
            };
            // SAFETY: it belongs to this event source, and is closed after this handler at the earliest.
            let fd = unsafe { BorrowedFd::borrow_raw(fd) };
            match type_ {
                StubType::Udp => on_dns_stub_packet(m, fd, extra.as_ref()),
                StubType::Tcp => on_dns_stub_stream(m, fd, extra.as_ref()),
            }
        }),
    )?;

    let description = match (type_, l) {
        (StubType::Udp, None) => "dns-stub-udp",
        (StubType::Tcp, None) => "dns-stub-tcp",
        (StubType::Udp, Some(_)) => "dns-stub-udp-extra",
        (StubType::Tcp, Some(_)) => "dns-stub-tcp-extra",
    };
    m.event_loop().set_description(source, description);

    Ok(source)
}

fn dns_stub_event_source(
    m: &mut Manager,
    listen_addr: IpAddr,
    type_: StubType,
) -> &mut Option<SourceId> {
    match (address_is_proxy(Some(listen_addr)), type_) {
        (false, StubType::Udp) => &mut m.dns_stub_udp_event_source,
        (false, StubType::Tcp) => &mut m.dns_stub_tcp_event_source,
        (true, StubType::Udp) => &mut m.dns_proxy_stub_udp_event_source,
        (true, StubType::Tcp) => &mut m.dns_proxy_stub_tcp_event_source,
    }
}

/// The source that has the socket, which is made if there is none.
fn manager_dns_stub_fd(m: &mut Manager, listen_addr: IpAddr, type_: StubType) -> Result<SourceId> {
    if let Some(source) = *dns_stub_event_source(m, listen_addr, type_) {
        return Ok(source);
    }

    let family = in_addr_family(listen_addr);
    let owned = socket(
        family,
        type_.socket_type() | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        0,
    )?;
    let fd = owned.as_fd();

    set_dns_stub_common_socket_options(fd, family)?;

    if type_ == StubType::Tcp {
        set_dns_stub_common_tcp_socket_options(fd);
    }

    // Traffic from outside may be redirected to the proxy, e.g. by NAT, but not to the other one.
    if !address_is_proxy(Some(listen_addr)) {
        socket_bind_to_ifindex(fd, LOOPBACK_IFINDEX)?;
        socket_set_ttl(fd, family, 1)?;
    } else if type_ == StubType::Udp {
        set_dns_stub_exposed_udp_socket_options(fd, family);
    }

    let source = dns_stub_listen(m, owned, listen_addr, 53, type_, None)?;
    *dns_stub_event_source(m, listen_addr, type_) = Some(source);
    Ok(source)
}

/// `None` if we are not allowed to use the port.
fn manager_dns_stub_fd_extra(
    m: &mut Manager,
    l: &Rc<DnsStubListenerExtra>,
    type_: StubType,
) -> Result<Option<SourceId>> {
    let event_source = match type_ {
        StubType::Udp => &l.udp_event_source,
        StubType::Tcp => &l.tcp_event_source,
    };
    if let Some(source) = event_source.get() {
        return Ok(Some(source));
    }

    let port = dns_stub_listener_extra_port(l);
    if port < 1024 && !may_bind_to_low_ports() {
        log_warning!(
            "Missing CAP_NET_BIND_SERVICE capability, not creating extra stub listener on port {port}."
        );
        return Ok(None);
    }

    let pretty = in_addr_port_to_string(l.address, l.port);
    let source = dns_stub_listen_extra(m, l, port, type_).map_err(|r| {
        if r == Errno::EADDRINUSE {
            log_warning_errno!(
                r,
                "Another process is already listening on {} socket {pretty}",
                type_.name()
            )
        } else {
            log_warning_errno!(r, "Failed to listen on {} socket {pretty}", type_.name())
        }
    })?;
    event_source.set(Some(source));

    log_debug!("Listening on {} socket {pretty}.", type_.name());

    Ok(Some(source))
}

fn dns_stub_listen_extra(
    m: &mut Manager,
    l: &Rc<DnsStubListenerExtra>,
    port: u16,
    type_: StubType,
) -> Result<SourceId> {
    let family = in_addr_family(l.address);
    let owned = socket(
        family,
        type_.socket_type() | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        0,
    )?;
    let fd = owned.as_fd();

    set_dns_stub_common_socket_options(fd, family)?;

    if type_ == StubType::Tcp {
        set_dns_stub_common_tcp_socket_options(fd);
    }

    // The address may not be a local one, hence no IP_TTL here: people may want ttl > 1.
    socket_set_freebind(fd, family, true)?;

    if type_ == StubType::Udp {
        set_dns_stub_exposed_udp_socket_options(fd, family);
    }

    dns_stub_listen(m, owned, l.address, port, type_, Some(l))
}

/// If that cannot be found out, trying will tell.
fn may_bind_to_low_ports() -> bool {
    const CAP_NET_BIND_SERVICE: u32 = 10;
    have_effective_cap(CAP_NET_BIND_SERVICE) != Ok(false)
}

pub fn manager_dns_stub_start(m: &mut Manager) -> Result {
    let mode = m.dns_stub_listener_mode;

    if mode == DnsStubListenerMode::No {
        log_debug!("Not creating stub listener.");
    } else if !may_bind_to_low_ports() {
        log_warning!(
            "Missing CAP_NET_BIND_SERVICE capability, not creating stub listener on port 53."
        );
    } else {
        manager_dns_stub_start_main(m, mode)?;
    }

    if !m.dns_extra_stub_listeners.is_empty() {
        log_debug!("Creating extra stub listeners.");

        for l in m
            .dns_extra_stub_listeners
            .iter()
            .cloned()
            .collect::<Vec<_>>()
        {
            if l.mode.udp() {
                let _ = manager_dns_stub_fd_extra(m, &l, StubType::Udp);
            }
            if l.mode.tcp() {
                let _ = manager_dns_stub_fd_extra(m, &l, StubType::Tcp);
            }
        }
    }

    Ok(())
}

fn manager_dns_stub_start_main(m: &mut Manager, mode: DnsStubListenerMode) -> Result {
    log_debug!(
        "Creating stub listener using {}.",
        match mode {
            DnsStubListenerMode::Udp => "UDP",
            DnsStubListenerMode::Tcp => "TCP",
            _ => "UDP/TCP",
        }
    );

    for address in [INADDR_DNS_STUB, INADDR_DNS_PROXY_STUB] {
        for type_ in [StubType::Udp, StubType::Tcp] {
            if match type_ {
                StubType::Udp => !mode.udp(),
                StubType::Tcp => !mode.tcp(),
            } {
                continue;
            }

            let Err(r) = manager_dns_stub_fd(m, address.into(), type_) else {
                continue;
            };
            let busy_socket = format!("{} socket {address}:53", type_.name());
            match r {
                Errno::EADDRINUSE => log_warning!(
                    "Another process is already listening on {busy_socket}.\nTurning off local DNS stub support."
                ),
                Errno::EPERM => log_warning!(
                    "Failed to listen on {busy_socket}: {}.\nTurning off local DNS stub support.",
                    r.desc()
                ),
                _ => return Err(log_error_errno!(r, "Failed to listen on {busy_socket}")),
            }
            manager_dns_stub_stop(m);
            return Ok(());
        }
    }

    Ok(())
}

pub fn manager_dns_stub_stop(m: &mut Manager) {
    for source in [
        m.dns_stub_udp_event_source.take(),
        m.dns_stub_tcp_event_source.take(),
        m.dns_proxy_stub_udp_event_source.take(),
        m.dns_proxy_stub_tcp_event_source.take(),
    ]
    .into_iter()
    .flatten()
    {
        m.event_loop().remove(source);
    }
}

#[cfg(test)]
#[path = "tests/dns_stub.rs"]
mod tests;
