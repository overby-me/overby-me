//! The sockets for Multicast DNS, RFC 6762.

use std::cmp::Ordering;

use sd_basic::in_addr_util::{in_addr_family, in_addr_prefix_covers};
use sd_basic::log_debug_errno_field;
use sd_basic::socket_address::socket_ipv6_is_enabled;
use sd_dns::dns_answer::{DnsAnswerFlags, dns_answer_add, dns_answer_match_key};
use sd_dns::dns_domain::dns_name_endswith;
use sd_dns::dns_packet::{
    DNS_RCODE_SUCCESS, MDNS_MULTICAST_IPV4_ADDRESS, MDNS_MULTICAST_IPV6_ADDRESS,
    dns_packet_extract, dns_packet_rcode, dns_packet_validate_query, dns_packet_validate_reply,
};
use sd_dns::dns_question::DnsQuestionFlags;
use sd_dns::dns_rr::{
    MDNS_RR_CACHE_FLUSH_OR_QU, dns_resource_key_match_rr, dns_resource_record_to_wire_format,
};

use crate::dns_browse_services::{
    mdns_notify_browsers_goodbye, mdns_notify_browsers_unsolicited_updates,
};
use crate::dns_cache::{dns_cache_expiry_in_one_second, dns_cache_prune, dns_cache_put};
use crate::dns_scope::{
    dns_scope_check_conflicts, dns_scope_emit_udp, dns_scope_make_reply_packet,
};
use crate::dns_transaction::{dns_transaction_key, dns_transaction_process_reply};
use crate::dns_zone::{dns_zone_get, dns_zone_item_conflict, dns_zone_lookup};
use crate::link::link_get_mdns_support;
use crate::llmnr::ResponderSocket;
use crate::manager::{manager_find_scope, manager_packet_from_local_address, manager_recv};
use crate::prelude::*;

pub const MDNS_PORT: u16 = 5353;
pub const MDNS_ANNOUNCE_DELAY: Usec = USEC_PER_SEC;

pub fn manager_mdns_stop(m: &mut Manager) {
    let event = &mut m.daemon.event;

    event.drop_source(&mut m.mdns_ipv4_event_source);
    m.mdns_ipv4_fd = None;

    event.drop_source(&mut m.mdns_ipv6_event_source);
    m.mdns_ipv6_fd = None;
}

/// Stops mDNS only when no interface enables it.
pub fn manager_mdns_maybe_stop(m: &mut Manager) {
    if m.links()
        .iter()
        .any(|l| link_get_mdns_support(m, l) != ResolveSupport::No)
    {
        return;
    }

    manager_mdns_stop(m);
}

pub fn manager_mdns_start(m: &mut Manager) -> Result {
    if m.mdns_support == ResolveSupport::No {
        return Ok(());
    }

    match open_sockets(m) {
        Err(Errno::EADDRINUSE) => {
            log_warning!(
                "Another mDNS responder prohibits binding the socket to the same port. Turning off mDNS support."
            );
            m.mdns_support = ResolveSupport::No;
            manager_mdns_stop(m);

            Ok(())
        }
        r => r,
    }
}

fn open_sockets(m: &mut Manager) -> Result {
    manager_mdns_ipv4_fd(m)?;

    if socket_ipv6_is_enabled() {
        manager_mdns_ipv6_fd(m)?;
    }

    Ok(())
}

/// What records are sorted by for a tiebreak: class, type, and the data as bytes.
type TiebreakKey = (u16, u16, Vec<u8>);

/// `mdns_rr_compare()` compares these. Data that has no wire format is as if there was none.
fn tiebreak_key(rr: &DnsResourceRecord) -> TiebreakKey {
    let rdata = match dns_resource_record_to_wire_format(rr, false) {
        Ok(wire_format) => wire_format.rdata().to_vec(),
        Err(r) => {
            log_warning_errno!(r, "Can't wire-format RR");
            Vec::new()
        }
    };
    (
        rr.key.class & !MDNS_RR_CACHE_FLUSH_OR_QU,
        rr.key.type_,
        rdata,
    )
}

fn sorted_tiebreak_keys<'a>(
    rrs: impl Iterator<Item = &'a Rc<DnsResourceRecord>>,
) -> Vec<TiebreakKey> {
    let mut keys: Vec<_> = rrs.map(|rr| tiebreak_key(rr)).collect();
    keys.sort();
    keys
}

/// Those that the sender proposes, which are in the authority section.
fn mdns_packet_extract_matching_rrs(
    p: &DnsPacket,
    key: &DnsResourceKey,
) -> Result<Vec<Rc<DnsResourceRecord>>> {
    if p.nscount() == 0 {
        return Err(Errno::EINVAL);
    }

    let mut list = Vec::new();
    for item in p
        .answer()
        .iter()
        .skip(p.ancount().into())
        .take(p.nscount().into())
    {
        if dns_resource_key_match_rr(key, &item.rr, None)? {
            list.push(item.rr.clone());
        }
    }
    Ok(list)
}

/// Whether the sender of the packet won.
fn mdns_do_tiebreak(key: &DnsResourceKey, answer: &DnsAnswer, p: &DnsPacket) -> Result<bool> {
    let our = sorted_tiebreak_keys(answer.iter().map(|i| &i.rr));
    let remote = sorted_tiebreak_keys(mdns_packet_extract_matching_rrs(p, key)?.iter());

    // The first difference counts, and if there is none the number of records.
    Ok(remote.cmp(&our) == Ordering::Greater)
}

fn mdns_should_reply_using_unicast(p: &DnsPacket) -> bool {
    // The query was a legacy "one-shot mDNS query", RFC 6762, sections 5.1 and 6.7
    if p.sender_port != MDNS_PORT {
        return true;
    }

    // The query was a "direct unicast query", RFC 6762, section 5.5
    let multicast = match p.family {
        AF_INET => Some(MDNS_MULTICAST_IPV4_ADDRESS.into()),
        AF_INET6 => Some(MDNS_MULTICAST_IPV6_ADDRESS.into()),
        _ => p.destination,
    };
    if p.destination != multicast {
        return true;
    }

    // All the questions in the query had a QU bit set, RFC 6762, section 5.4
    p.question()
        .iter()
        .all(|item| item.flags.contains(DnsQuestionFlags::WANTS_UNICAST_REPLY))
}

fn sender_on_local_subnet(s: &DnsScope, p: &DnsPacket) -> bool {
    let (Some(link), Some(sender)) = (&s.link, p.sender) else {
        return false;
    };

    link.addresses
        .find(|a| {
            in_addr_family(a.in_addr) == in_addr_family(sender)
                // The prefix length is not known.
                && a.prefixlen.get() != u8::MAX
                && in_addr_prefix_covers(a.in_addr, a.prefixlen.get(), sender)
        })
        .is_some()
}

fn mdns_scope_process_query(m: &mut Manager, s: &Rc<DnsScope>, p: &Rc<DnsPacket>) -> Result {
    let legacy_query = p.sender_port != MDNS_PORT;

    dns_packet_extract(p).map_err(|r| {
        log_debug_errno!(r, "Failed to extract resource records from incoming packet")
    })?;

    // TODO: Support Known-Answers only packets gracefully.
    let question = p.question();
    if question.is_empty() {
        return Ok(());
    }

    let unicast_reply = mdns_should_reply_using_unicast(p);
    if unicast_reply && !sender_on_local_subnet(s, p) {
        // RFC 6762, section 5.5 recommends silently ignoring unicast queries from senders outside the local network, so that
        // we don't reveal our internal network structure to outsiders.
        log_debug!("Sender wants a unicast reply, but is not on a local subnet. Ignoring.");
        return Ok(());
    }

    let mut full_answer = DnsAnswer::default();
    for key in question.keys() {
        let Some(found) = dns_zone_lookup(&s.zone, key, 0)
            .map_err(|r| log_debug_errno!(r, "Failed to look up key"))?
        else {
            continue;
        };
        let answer = found.answer;

        // The packet is a probe of somebody who wants the name at the same time. RFC 6762, section 8.2 says who gets it. If
        // that is not us, we don't reply to the question and withdraw our conflicting records.
        if found.tentative
            && p.nscount() > 0
            && mdns_do_tiebreak(key, &answer, p).inspect_err(|e| {
                log_debug_errno_field!(e, "Failed to do tiebreaking");
            })?
        {
            for item in &answer {
                if let Some(i) = dns_zone_get(&s.zone, &item.rr) {
                    dns_zone_item_conflict(m, &i);
                }
            }

            continue;
        }

        for item in &answer {
            let mut flags = item.flags | DnsAnswerFlags::REFUSE_TTL_NO_MATCH;
            // The cache-flush bit must not be set in legacy unicast responses. See section 6.7 of RFC 6762.
            if legacy_query {
                flags -= DnsAnswerFlags::CACHE_FLUSH;
            }
            dns_answer_add(
                &mut full_answer,
                &item.rr,
                item.ifindex,
                flags,
                item.rrsig.as_ref(),
            )
            .map_err(|r| log_debug_errno!(r, "Failed to extend answer"))?;
        }
    }

    if full_answer.is_empty() {
        return Ok(());
    }

    let reply_question = if legacy_query {
        question
    } else {
        DnsQuestion::default()
    };
    let mut reply = dns_scope_make_reply_packet(
        s,
        p.id(),
        DNS_RCODE_SUCCESS,
        &reply_question,
        &full_answer,
        &DnsAnswer::default(),
        false,
    )
    .map_err(|r| log_debug_errno!(r, "Failed to build reply packet"))?;

    if !s.ratelimit.borrow_mut().below() {
        return Ok(());
    }

    if unicast_reply {
        reply.destination = p.sender;
        reply.destination_port = p.sender_port;
    }
    dns_scope_emit_udp(m, s, None, AF_UNSPEC, &reply)
        .map_err(|r| log_debug_errno!(r, "Failed to send reply packet"))
}

/// Looks at the cache in a second.
fn schedule_goodbye(m: &mut Manager, scope: &Rc<DnsScope>) -> Result {
    let s = scope.clone();
    let source = m.event_loop().add_time_relative(
        CLOCK_BOOTTIME,
        USEC_PER_SEC,
        0,
        Rc::new(move |m, _, fired| match fired {
            Fired::Time(usec) => mdns_goodbye_callback(m, usec, &s),
            _ => Ok(()),
        }),
    )?;
    scope.mdns_goodbye_event_source.set(Some(source));
    Ok(())
}

fn mdns_goodbye_callback(m: &mut Manager, usec: Usec, scope: &Rc<DnsScope>) -> Result {
    event_source_disable_unref(m.event_loop(), &scope.mdns_goodbye_event_source);

    dns_cache_prune(&mut scope.cache.borrow_mut());

    if let Err(r) = mdns_notify_browsers_goodbye(m, scope) {
        log_warning_errno!(
            r,
            "mDNS: Failed to notify service subscribers of goodbyes, ignoring"
        );
    }

    if dns_cache_expiry_in_one_second(&scope.cache.borrow(), usec) {
        schedule_goodbye(m, scope).map_err(|r| {
            log_warning_errno!(r, "mDNS: Failed to re-schedule goodbye callback, ignoring")
        })?;
    }

    Ok(())
}

fn on_mdns_packet(m: &mut Manager, fd: BorrowedFd<'_>) -> Result {
    let Some(p) = manager_recv(m, fd, DnsProtocol::Mdns)? else {
        return Ok(());
    };

    // Refuse traffic from the local host, to avoid query loops. However, allow legacy mDNS unicast queries through anyway (we
    // never send those ourselves, hence no risk), i.e. check for the source port nr.
    if p.sender_port == MDNS_PORT && manager_packet_from_local_address(m, &p) {
        log_debug!("Got mDNS UDP packet from local host, ignoring.");
        return Ok(());
    }

    let Some(scope) = manager_find_scope(m, &p) else {
        log_debug!("Got mDNS UDP packet on unknown scope. Ignoring.");
        return Ok(());
    };

    if dns_packet_validate_reply(&p) == Ok(true) {
        mdns_scope_process_reply(m, &scope, &p)
    } else {
        if dns_packet_validate_query(&p) == Ok(true) {
            log_debug!("Got mDNS query packet for id {}", p.id());

            if let Err(r) = mdns_scope_process_query(m, &scope, &p) {
                log_debug_errno!(r, "mDNS query processing failed");
            }
        } else {
            log_debug!("Invalid mDNS UDP packet.");
        }
        Ok(())
    }
}

/// The part of C's `on_mdns_packet()` for replies.
pub(crate) fn mdns_scope_process_reply(
    m: &mut Manager,
    scope: &Rc<DnsScope>,
    p: &Rc<DnsPacket>,
) -> Result {
    // RFC 6762 section 6: the source UDP port in all Multicast DNS responses MUST be 5353 (the well-known port assigned to
    // mDNS). Multicast DNS implementations MUST silently ignore any Multicast DNS responses they receive where the source UDP
    // port is not 5353.
    if p.sender_port != MDNS_PORT {
        log_debug!(
            "Got mDNS reply from non-mDNS port {} (not {MDNS_PORT}), ignoring.",
            p.sender_port
        );
        return Ok(());
    }

    log_debug!("Got mDNS reply packet");

    // While we ignore answers to questions that we did not ask in regular DNS and LLMNR, RFC6762, section 18.1 recommends looking
    // at and caching all incoming information, regardless of the DNS packet ID.
    if dns_packet_extract(p).is_err() {
        log_debug!("mDNS packet extraction failed.");
        return Ok(());
    }

    dns_scope_check_conflicts(m, scope, p);

    let answer = p.answer();
    for item in &answer {
        let rr = &item.rr;

        // If the received reply packet contains ANY record that is not .local or .in-addr.arpa or .ip6.arpa, we assume
        // someone's playing tricks on us and discard the packet completely.
        if !["in-addr.arpa", "ip6.arpa", "local"]
            .iter()
            .any(|suffix| dns_name_endswith(rr.key.name(), suffix) == Ok(true))
        {
            return Ok(());
        }

        if rr.ttl.get() == 0 {
            log_debug!("Got a goodbye packet");
            // See the section 10.1 of RFC6762
            rr.ttl.set(1);

            // Look at the cache 1 second later and remove stale entries. This is particularly useful to keep service browsers
            // updated on service removal, as there are no other reliable triggers to propagate that info.
            if scope.mdns_goodbye_event_source.get().is_none() {
                schedule_goodbye(m, scope)?;
            }
        }
    }

    let _ = dns_cache_put(
        &mut scope.cache.borrow_mut(),
        m.enable_cache,
        DnsProtocol::Mdns,
        None,
        dns_packet_rcode(p),
        &answer,
        None,
        0,
        None,
        u32::MAX,
        p.sender,
        m.stale_retention_usec,
    );

    let mut unsolicited_packet = true;
    // Processing a reply can free several transactions, so that the search starts again after each.
    while let Some(t) = scope.transactions.find(|t| {
        t.state.get() == DnsTransactionState::Pending
            && dns_answer_match_key(&answer, &dns_transaction_key(t))
                .inspect_err(|r| {
                    log_debug_errno!(*r, "Failed to match resource key, ignoring");
                })
                .is_ok_and(|flags| flags.is_some())
    }) {
        unsolicited_packet = false;
        // This packet matches the transaction, let's pass it on as reply
        dns_transaction_process_reply(m, &t, p, false);
    }

    // Check if incoming packet key matches with active browse clients. If yes, update the same
    if unsolicited_packet {
        let _ = mdns_notify_browsers_unsolicited_updates(m, &answer, p.family);
    }

    Ok(())
}

/// These two open the socket when it is needed for the first time, and return the descriptor, which the manager keeps as well.
pub fn manager_mdns_ipv4_fd(m: &mut Manager) -> Result<Rc<OwnedFd>> {
    if let Some(fd) = &m.mdns_ipv4_fd {
        return Ok(fd.clone());
    }

    let s = ResponderSocket::new("mDNS-IPv4", "mDNS", AF_INET, libc::SOCK_DGRAM)?;
    s.set(&[
        (libc::IP_TTL, 255, "IP_TTL"),
        (libc::IP_MULTICAST_TTL, 255, "IP_MULTICAST_TTL"),
        (libc::IP_MULTICAST_LOOP, 1, "IP_MULTICAST_LOOP"),
        (libc::IP_PKTINFO, 1, "IP_PKTINFO"),
        (libc::IP_RECVTTL, 1, "IP_RECVTTL"),
        // Without the Don't-Fragment bit in the IP header
        (
            libc::IP_MTU_DISCOVER,
            libc::IP_PMTUDISC_DONT,
            "IP_MTU_DISCOVER",
        ),
    ])?;
    // See the section 15.1 of RFC6762
    s.bind(MDNS_PORT)?;

    let (fd, source) = s.watch(m, on_mdns_packet, "mdns-ipv4")?;
    m.mdns_ipv4_event_source = Some(source);
    m.mdns_ipv4_fd = Some(fd.clone());
    Ok(fd)
}

pub fn manager_mdns_ipv6_fd(m: &mut Manager) -> Result<Rc<OwnedFd>> {
    if let Some(fd) = &m.mdns_ipv6_fd {
        return Ok(fd.clone());
    }

    let s = ResponderSocket::new("mDNS-IPv6", "mDNS", AF_INET6, libc::SOCK_DGRAM)?;
    s.set(&[
        (libc::IPV6_UNICAST_HOPS, 255, "IPV6_UNICAST_HOPS"),
        // RFC 6762, section 11 recommends setting the TTL of UDP packets to 255.
        (libc::IPV6_MULTICAST_HOPS, 255, "IPV6_MULTICAST_HOPS"),
        (libc::IPV6_MULTICAST_LOOP, 1, "IPV6_MULTICAST_LOOP"),
        (libc::IPV6_V6ONLY, 1, "IPV6_V6ONLY"),
        (libc::IPV6_RECVPKTINFO, 1, "IPV6_RECVPKTINFO"),
        (libc::IPV6_RECVHOPLIMIT, 1, "IPV6_RECVHOPLIMIT"),
    ])?;
    // See the section 15.1 of RFC6762
    s.bind(MDNS_PORT)?;

    let (fd, source) = s.watch(m, on_mdns_packet, "mdns-ipv6")?;
    m.mdns_ipv6_event_source = Some(source);
    m.mdns_ipv6_fd = Some(fd.clone());
    Ok(fd)
}

#[cfg(test)]
#[path = "tests/mdns.rs"]
pub(crate) mod tests;
