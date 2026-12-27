//! A transaction asks one scope for one key, with as many packets to as many servers as that takes, and validates the answer.

use std::sync::atomic::{AtomicBool, Ordering};

use sd_basic::af_list::af_to_name_short;
use sd_basic::errno::{errno_is_disconnect, errno_to_name};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::in_addr_util::{in_addr_family, in_addr_is_localhost};
use sd_basic::random_util::{random_bytes, random_u64_range};
use sd_basic::sd_messages::{SD_MESSAGE_DNSSEC_FAILURE, SD_MESSAGE_MISSING_DEPENDENCY};
use sd_basic::socket_address::Sockaddr;
use sd_basic::time::usec_add;
use sd_basic::{log_struct, string_table};
use sd_dns::dns_answer::{
    DnsAnswerFlags, dns_answer_add, dns_answer_contains_nsec_or_nsec3, dns_answer_copy_by_key,
    dns_answer_extend, dns_answer_find_cname_or_dname, dns_answer_has_dname_for_cname,
    dns_answer_match_key, dns_answer_move_by_key, dns_answer_randomize, dns_answer_remove_by_key,
    dns_answer_remove_by_rr,
};
use sd_dns::dns_domain::{
    dns_name_address, dns_name_endswith, dns_name_equal, dns_name_is_root,
    dns_name_is_single_label, dns_name_parent,
};
use sd_dns::dns_packet::{
    DNS_EDE_RCODE_INVALID, DNS_EDE_RCODE_NOT_READY, DNS_RCODE_FORMERR, DNS_RCODE_NOTIMP,
    DNS_RCODE_NXDOMAIN, DNS_RCODE_REFUSED, DNS_RCODE_SERVFAIL, DNS_RCODE_SUCCESS,
    dns_ede_rcode_is_dnssec, dns_packet_append_answer, dns_packet_append_key, dns_packet_do,
    dns_packet_dup, dns_packet_ede_rcode, dns_packet_extract, dns_packet_is_reply_for,
    dns_packet_new_query, dns_packet_rcode, dns_packet_set_flags, dns_packet_size_unfragmented,
    dns_packet_truncate, dns_packet_validate_query, dns_packet_validate_reply,
    format_dns_ede_rcode, format_dns_rcode,
};
use sd_dns::dns_question::dns_question_first_key;
use sd_dns::dns_rr::{
    dns_resource_key_match_cname_or_dname, dns_resource_key_match_rr, dns_resource_key_new,
    dns_resource_key_to_string, dns_resource_record_source, dns_resource_record_to_string,
    dnssec_keytag,
};
use sd_dns::dns_type::*;
use sd_dns::resolved_def::{
    SD_RESOLVED_AUTHENTICATED, SD_RESOLVED_CONFIDENTIAL, SD_RESOLVED_FROM_CACHE,
    SD_RESOLVED_FROM_NETWORK, SD_RESOLVED_FROM_TRUST_ANCHOR, SD_RESOLVED_FROM_ZONE,
    SD_RESOLVED_NO_CACHE, SD_RESOLVED_NO_NETWORK, SD_RESOLVED_NO_STALE,
    SD_RESOLVED_NO_TRUST_ANCHOR, SD_RESOLVED_NO_VALIDATE, SD_RESOLVED_NO_ZONE,
};

use crate::dns_cache::{
    dns_cache_export_shared_to_packet, dns_cache_lookup, dns_cache_prune, dns_cache_put,
};
use crate::dns_dnssec::{
    DNSSEC_VALIDATION_MAX, DnssecNsecResult, dnssec_has_rrsig, dnssec_key_match_rrsig,
    dnssec_nsec_test, dnssec_test_positive_wildcard, dnssec_verify_dnskey_by_ds_search,
    dnssec_verify_rrset_search,
};
use crate::dns_query::{DnsQueryCandidate, dns_query_candidate_notify};
use crate::dns_scope::{
    dns_scope_announce, dns_scope_check_conflicts, dns_scope_emit_udp, dns_scope_find_transaction,
    dns_scope_get_dns_server, dns_scope_get_n_dns_servers, dns_scope_ifindex,
    dns_scope_network_good, dns_scope_next_dns_server, dns_scope_packet_lost,
    dns_scope_packet_received, dns_scope_socket_tcp, dns_scope_socket_udp,
};
use crate::dns_server::{
    DnsServerFeatureLevel, dns_server_adjust_opt, dns_server_dnssec_supported,
    dns_server_get_dns_over_tls_mode, dns_server_packet_bad_opt, dns_server_packet_do_off,
    dns_server_packet_invalid, dns_server_packet_lost, dns_server_packet_rcode_downgrade,
    dns_server_packet_received, dns_server_packet_rrsig_missing, dns_server_packet_truncated,
    dns_server_packet_udp_fragmented, dns_server_possible_feature_level, dns_server_ref,
    dns_server_string_full, dns_server_unref, dns_server_unref_stream, dns_server_warn_downgrade,
};
use crate::dns_stream::{
    DNS_STREAM_DEFAULT_TIMEOUT_USEC, DNS_STREAM_OPPORTUNISTIC_TLS_TIMEOUT_USEC, DnsStreamType,
    dns_stream_detach, dns_stream_new, dns_stream_ref, dns_stream_unqueue_packet, dns_stream_unref,
    dns_stream_write_packet,
};
use crate::dns_trust_anchor::{
    dns_trust_anchor_check_revoked, dns_trust_anchor_is_revoked, dns_trust_anchor_lookup_negative,
    dns_trust_anchor_lookup_positive,
};
use crate::dns_zone::{
    DnsZoneItem, dns_zone_item_conflict, dns_zone_item_notify, dns_zone_item_probe_stop,
    dns_zone_lookup,
};
use crate::dnstls::dnstls_stream_connect_tls;
use crate::link::link_negative_trust_anchor_lookup;
use crate::llmnr::LLMNR_PORT;
use crate::manager::{
    manager_dnssec_verdict, manager_packet_from_local_address, manager_recv, manager_server_is_stub,
};
use crate::prelude::*;
use crate::socket_graveyard::{manager_add_socket_to_graveyard, manager_socket_graveyard_process};
use crate::timeouts::*;

const TRANSACTIONS_MAX: usize = 4096;

/// How `dns_transaction_validate_dnssec()` goes over the records of an answer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// First only DNSKEY,
    Dnskey,
    /// then only NSEC and NSEC3,
    Nsec,
    /// then everything else.
    All,
}

/// What `dnssec_validate_records()` did.
enum Validation {
    Failed,
    /// It took something out of the answer, and has to go over the rest again.
    Restart,
    Done,
}

string_table! {
    pub enum DnsTransactionState {
        Null = "null",
        Pending = "pending",
        Validating = "validating",
        RcodeFailure = "rcode-failure",
        Success = "success",
        NoServers = "no-servers",
        Timeout = "timeout",
        AttemptsMaxReached = "attempts-max-reached",
        InvalidReply = "invalid-reply",
        Errno = "errno",
        Aborted = "aborted",
        DnssecFailed = "dnssec-failed",
        NoTrustAnchor = "no-trust-anchor",
        RrTypeUnsupported = "rr-type-unsupported",
        NetworkDown = "network-down",
        /// Like NXDOMAIN, but when connections for LLMNR by TCP fail.
        NotFound = "not-found",
        /// All sources that could be used are turned off.
        NoSource = "no-source",
        StubLoop = "stub-loop",
    }
}

impl DnsTransactionState {
    /// `DNS_TRANSACTION_IS_LIVE()`
    pub fn is_live(self) -> bool {
        matches!(self, Self::Null | Self::Pending | Self::Validating)
    }
}

string_table! {
    pub enum DnsTransactionSource {
        Network = "network",
        Cache = "cache",
        Zone = "zone",
        TrustAnchor = "trust-anchor",
    }
}

pub struct DnsTransaction {
    pub scope: Rc<DnsScope>,

    /// What is looked up, unless there is a `bypass`: then it is the question of that packet, which is passed on as it is.
    pub key: Option<Rc<DnsResourceKey>>,
    pub bypass: Option<Rc<DnsPacket>>,

    pub query_flags: u64,

    pub sent: Ptr<DnsPacket>,
    pub received: Ptr<DnsPacket>,

    pub answer: RefCell<DnsAnswer>,
    pub answer_rcode: Cell<i32>,
    pub answer_ede_rcode: Cell<i32>,
    pub answer_ede_msg: RefCell<Option<String>>,
    pub answer_dnssec_result: Cell<Option<DnssecResult>>,
    pub answer_source: Cell<Option<DnsTransactionSource>>,
    /// `u32::MAX` if there is none.
    pub answer_nsec_ttl: Cell<u32>,
    /// If the state is `Errno`.
    pub answer_errno: Cell<Option<Errno>>,

    pub state: Cell<DnsTransactionState>,

    /// `SD_RESOLVED_AUTHENTICATED` is about the records that match the question, or if there are none about that. Other records of
    /// the answer have flags of their own. The AD bit of packets is about all of the answer.
    pub answer_query_flags: Cell<u64>,

    /// DNSKEY, DS and SOA records that are verified already and needed to authenticate this answer.
    pub validated_keys: RefCell<DnsAnswer>,

    pub start_usec: Cell<Usec>,
    pub next_attempt_after: Cell<Usec>,
    pub timeout_event_source: Cell<Option<SourceId>>,
    pub n_attempts: Cell<u32>,

    pub dns_udp_fd: RefCell<Option<Rc<OwnedFd>>>,
    pub dns_udp_event_source: Cell<Option<SourceId>>,

    pub stream: Ptr<DnsStream>,

    /// The one that is asked now.
    pub server: Ptr<DnsServer>,

    /// Of the server, when the attempt started.
    pub current_feature_level: Cell<Option<DnsServerFeatureLevel>>,

    /// After SERVFAIL the next attempt has a lower level.
    pub clamp_feature_level_servfail: Cell<Option<DnsServerFeatureLevel>>,

    pub id: Cell<u16>,

    pub tried_stream: Cell<bool>,

    pub initial_jitter_scheduled: Cell<bool>,
    pub initial_jitter_elapsed: Cell<bool>,

    pub probing: Cell<bool>,

    pub seen_timeout: Cell<bool>,

    /// Who is told when this is complete, and whom that happened to already.
    pub notify_query_candidates: PtrSet<DnsQueryCandidate>,
    pub notify_query_candidates_done: PtrSet<DnsQueryCandidate>,
    pub notify_zone_items: PtrSet<DnsZoneItem>,
    pub notify_zone_items_done: PtrSet<DnsZoneItem>,
    /// Transactions that need the DNSKEY or DS records which this one looks for.
    pub notify_transactions: PtrSet<DnsTransaction>,
    pub notify_transactions_done: PtrSet<DnsTransaction>,

    /// The other way round: those that this one made to get DNSKEY or DS records.
    pub dnssec_transactions: PtrSet<DnsTransaction>,

    pub n_picked_servers: Cell<u32>,

    pub block_gc: Cell<u32>,

    /// Nobody is interested any more, but the answer may still come and is good for the cache.
    pub wait_for_answer: Cell<bool>,
}

impl DnsTransaction {
    fn has_flag(&self, flag: u64) -> bool {
        self.query_flags & flag != 0
    }

    fn set_answer_flag(&self, flag: u64, b: bool) {
        let flags = self.answer_query_flags.get();
        self.answer_query_flags
            .set(if b { flags | flag } else { flags & !flag });
    }

    fn is_authenticated(&self) -> bool {
        self.answer_query_flags.get() & SD_RESOLVED_AUTHENTICATED != 0
    }

    /// The server with the feature level that it was asked with.
    fn server_and_level(&self) -> Option<(Rc<DnsServer>, DnsServerFeatureLevel)> {
        Some((self.server.get()?, self.current_feature_level.get()?))
    }

    fn is_tls(&self) -> bool {
        self.current_feature_level
            .get()
            .is_some_and(DnsServerFeatureLevel::is_tls)
    }

    /// "scope %s on %s/%s" of messages.
    fn describe_scope(&self) -> String {
        let s = &self.scope;
        let ifname = s.link.as_ref().map_or("*".into(), |l| l.ifname());
        format!("{} on {ifname}/{}", s.protocol, af_to_name_short(s.family))
    }

    /// The extended error of messages, with its text.
    fn describe_ede(&self) -> String {
        let msg = self.answer_ede_msg.borrow();
        let msg = msg.as_deref().unwrap_or_default();
        let colon = if msg.is_empty() { "" } else { ": " };
        format!(
            "{}{colon}{msg}",
            format_dns_ede_rcode(self.answer_ede_rcode.get())
        )
    }

    fn set_ede(&self, p: &DnsPacket) {
        if let Ok((rcode, msg)) = dns_packet_ede_rcode(p) {
            self.answer_ede_rcode.set(rcode);
            self.answer_ede_msg.replace(Some(msg));
        }
    }
}

fn dns_transaction_reset_answer(t: &DnsTransaction) {
    t.received.take();
    t.answer.take();
    t.answer_rcode.set(0);
    t.answer_ede_rcode.set(DNS_EDE_RCODE_INVALID);
    t.answer_ede_msg.take();
    t.answer_dnssec_result.set(None);
    t.answer_source.set(None);
    t.answer_query_flags.set(0);
    t.answer_nsec_ttl.set(u32::MAX);
    t.answer_errno.set(None);
}

fn dns_transaction_flush_dnssec_transactions(m: &mut Manager, t: &Rc<DnsTransaction>) {
    while let Some(z) = t.dnssec_transactions.take_first() {
        z.notify_transactions.remove(t);
        z.notify_transactions_done.remove(t);
        dns_transaction_gc(m, &z);
    }
}

/// Without `use_graveyard` the connection is known to be dead, e.g. because the kernel reported an error.
fn dns_transaction_close_connection(m: &mut Manager, t: &Rc<DnsTransaction>, use_graveyard: bool) {
    if let Some(stream) = t.stream.take() {
        // Somebody else may keep the stream.
        stream.transactions.remove(t);
        if let Some(sent) = t.sent.get() {
            dns_stream_unqueue_packet(&stream, &sent);
        }
        dns_stream_unref(m, stream);
    }

    event_source_disable_unref(m.event_loop(), &t.dns_udp_event_source);

    let Some(fd) = t.dns_udp_fd.take() else {
        return;
    };
    // If the server still may answer, the socket stays open for a moment, or else it would get an ICMP error. Not when we are about
    // to exit, that needs the event loop.
    if use_graveyard
        && m.daemon.exit_code().is_none()
        && t.sent.is_some()
        && t.received.is_none()
        && let Ok(fd) = Rc::try_unwrap(fd)
        && let Err(e) = manager_add_socket_to_graveyard(m, fd)
    {
        log_debug_errno!(
            e,
            "Failed to add UDP socket to graveyard, closing immediately"
        );
    }
}

fn dns_transaction_stop_timeout(m: &mut Manager, t: &DnsTransaction) {
    event_source_disable_unref(m.event_loop(), &t.timeout_event_source);
}

pub fn dns_transaction_free(m: &mut Manager, t: &Rc<DnsTransaction>) {
    log_debug!("Freeing transaction {}.", t.id.get());

    dns_transaction_close_connection(m, t, true);
    dns_transaction_stop_timeout(m, t);

    t.sent.take();
    dns_transaction_reset_answer(t);

    if let Some(server) = t.server.take() {
        dns_server_unref(m, server);
    }

    if let Some(key) = &t.key {
        let mut by_key = t.scope.transactions_by_key.borrow_mut();
        if let Some(same_key) = by_key.get_mut(key) {
            same_key.retain(|other| !Rc::ptr_eq(other, t));
            if same_key.is_empty() {
                by_key.remove(key);
            }
        }
    }
    t.scope.transactions.remove(t);
    m.dns_transactions.remove(&t.id.get());

    for set in [&t.notify_query_candidates, &t.notify_query_candidates_done] {
        while let Some(c) = set.take_first() {
            c.transactions.remove(t);
        }
    }
    for set in [&t.notify_zone_items, &t.notify_zone_items_done] {
        while let Some(i) = set.take_first() {
            i.probe_transaction.take();
        }
    }
    for set in [&t.notify_transactions, &t.notify_transactions_done] {
        while let Some(z) = set.take_first() {
            z.dnssec_transactions.remove(t);
        }
    }

    dns_transaction_flush_dnssec_transactions(m, t);
    t.validated_keys.take();
}

/// Frees it if nobody is interested in it, in which case it returns false.
pub fn dns_transaction_gc(m: &mut Manager, t: &Rc<DnsTransaction>) -> bool {
    if t.block_gc.get() > 0 {
        return true;
    }

    if t.wait_for_answer.get()
        && matches!(
            t.state.get(),
            DnsTransactionState::Pending | DnsTransactionState::Validating
        )
    {
        return true;
    }

    if t.notify_query_candidates.is_empty()
        && t.notify_query_candidates_done.is_empty()
        && t.notify_zone_items.is_empty()
        && t.notify_zone_items_done.is_empty()
        && t.notify_transactions.is_empty()
        && t.notify_transactions_done.is_empty()
    {
        dns_transaction_free(m, t);
        return false;
    }
    true
}

/// The transaction is not freed while `f` runs. The caller has to do that afterwards, if it is to be.
fn with_block_gc<T>(t: &DnsTransaction, f: impl FnOnce() -> T) -> T {
    t.block_gc.set(t.block_gc.get() + 1);
    let r = f();
    t.block_gc.set(t.block_gc.get() - 1);
    r
}

/// An ID that nobody uses. There are many more of them than there can be transactions.
fn pick_new_id(m: &Manager) -> u16 {
    const {
        assert!(
            TRANSACTIONS_MAX < 0xFFFF,
            "there are not enough IDs for all transactions"
        )
    };
    loop {
        let mut id = [0; 2];
        random_bytes(&mut id);
        let id = u16::from_ne_bytes(id);
        if id != 0 && !m.dns_transactions.contains_key(&id) {
            return id;
        }
    }
}

fn key_ok(scope: &DnsScope, key: &DnsResourceKey) -> Result {
    if !dns_type_is_valid_query(key.type_) {
        return Err(Errno::EINVAL);
    }
    if dns_type_is_obsolete(key.type_) || !matches!(key.class, DNS_CLASS_IN | DNS_CLASS_ANY) {
        return Err(Errno::EOPNOTSUPP);
    }

    // They make no sense for LLMNR and mDNS, and refusing them right away saves time.
    if scope.protocol != DnsProtocol::Dns && dns_type_is_dnssec(key.type_) {
        return Err(Errno::EOPNOTSUPP);
    }
    Ok(())
}

/// Either a key, or a packet to pass on.
///
/// # Panics
/// If there are both, or neither of them.
#[expect(
    clippy::unreachable,
    reason = "C asserts this as well: each of the callers passes either one or the other"
)]
pub fn dns_transaction_new(
    m: &mut Manager,
    s: &Rc<DnsScope>,
    key: Option<&Rc<DnsResourceKey>>,
    bypass: Option<&Rc<DnsPacket>>,
    flags: u64,
) -> Result<Rc<DnsTransaction>> {
    match (key, bypass) {
        (Some(key), None) => key_ok(s, key)?,
        (None, Some(bypass)) => {
            dns_packet_validate_query(bypass)?;
            for key in bypass.question().keys() {
                key_ok(s, key)?;
            }
        }
        _ => unreachable!("a transaction needs either a key or a packet"),
    }

    if m.dns_transactions.len() >= TRANSACTIONS_MAX {
        return Err(Errno::EBUSY);
    }

    let id = pick_new_id(m);
    let t = Rc::new(DnsTransaction {
        scope: s.clone(),
        key: key.cloned(),
        bypass: bypass.cloned(),
        query_flags: flags,
        sent: Ptr::default(),
        received: Ptr::default(),
        answer: RefCell::default(),
        answer_rcode: Cell::new(0),
        answer_ede_rcode: Cell::new(DNS_EDE_RCODE_INVALID),
        answer_ede_msg: RefCell::new(None),
        answer_dnssec_result: Cell::new(None),
        answer_source: Cell::new(None),
        answer_nsec_ttl: Cell::new(u32::MAX),
        answer_errno: Cell::new(None),
        state: Cell::new(DnsTransactionState::Null),
        answer_query_flags: Cell::new(0),
        validated_keys: RefCell::default(),
        start_usec: Cell::new(0),
        next_attempt_after: Cell::new(0),
        timeout_event_source: Cell::new(None),
        n_attempts: Cell::new(0),
        dns_udp_fd: RefCell::new(None),
        dns_udp_event_source: Cell::new(None),
        stream: Ptr::default(),
        server: Ptr::default(),
        current_feature_level: Cell::new(None),
        clamp_feature_level_servfail: Cell::new(None),
        id: Cell::new(id),
        tried_stream: Cell::new(false),
        initial_jitter_scheduled: Cell::new(false),
        initial_jitter_elapsed: Cell::new(false),
        probing: Cell::new(false),
        seen_timeout: Cell::new(false),
        notify_query_candidates: PtrSet::default(),
        notify_query_candidates_done: PtrSet::default(),
        notify_zone_items: PtrSet::default(),
        notify_zone_items_done: PtrSet::default(),
        notify_transactions: PtrSet::default(),
        notify_transactions_done: PtrSet::default(),
        dnssec_transactions: PtrSet::default(),
        n_picked_servers: Cell::new(0),
        block_gc: Cell::new(0),
        wait_for_answer: Cell::new(false),
    });

    m.dns_transactions.insert(id, t.clone());

    if let Some(key) = key {
        s.transactions_by_key
            .borrow_mut()
            .entry(key.clone())
            .or_default()
            .insert(0, t.clone());
    }

    s.transactions.prepend(&t);

    m.n_transactions_total = m.n_transactions_total.wrapping_add(1);
    Ok(t)
}

fn dns_transaction_shuffle_id(m: &mut Manager, t: &Rc<DnsTransaction>) {
    let new_id = pick_new_id(m);
    m.dns_transactions.remove(&t.id.get());
    m.dns_transactions.insert(new_id, t.clone());

    log_debug!("Transaction {} is now {new_id}.", t.id.get());
    t.id.set(new_id);

    // The next one has to have the new ID.
    t.sent.take();
}

fn dns_transaction_tentative(m: &mut Manager, t: &Rc<DnsTransaction>, p: &DnsPacket) {
    if manager_packet_from_local_address(m, p) {
        return;
    }

    log_debug!(
        "Transaction {} for <{}> on scope {} got tentative packet from {}.",
        t.id.get(),
        dns_resource_key_to_string(&dns_transaction_key(t)),
        t.describe_scope(),
        p.sender.map_or("n/a".into(), |a| a.to_string())
    );

    // RFC 4795, Section 4.1: who has the smaller address loses.
    if p.sender >= p.destination {
        log_debug!("Peer has lexicographically larger IP address and thus lost in the conflict.");
        return;
    }

    log_debug!("We have the lexicographically larger IP address and thus lost in the conflict.");

    with_block_gc(t, || {
        while let Some(z) = t.notify_zone_items.first() {
            // This makes the item forget about us.
            dns_zone_item_probe_stop(m, &z);
            // Then we may have to look for another hostname.
            dns_zone_item_conflict(m, &z);
        }
    });

    dns_transaction_gc(m, t);
}

/// This may free the transaction, and the query that it is for. Callers must not go on with either.
///
/// # Panics
/// If the state is one in which a transaction is not complete.
pub fn dns_transaction_complete(
    m: &mut Manager,
    t: &Rc<DnsTransaction>,
    state: DnsTransactionState,
) {
    assert!(!state.is_live(), "{state} does not complete a transaction");

    let key = dns_resource_key_to_string(&dns_transaction_key(t));

    if state == DnsTransactionState::DnssecFailed {
        let result = t
            .answer_dnssec_result
            .get()
            .map_or("n/a", DnssecResult::as_str);
        let server = t.server.get();
        let level = server
            .as_ref()
            .map_or("n/a", |s| s.possible_feature_level.get().as_str());
        let server = server.map_or("n/a".into(), |s| dns_server_string_full(&s));
        log_struct!(
            LOG_NOTICE,
            [
                "MESSAGE_ID" => SD_MESSAGE_DNSSEC_FAILURE,
                "DNS_TRANSACTION" => t.id.get(),
                "DNS_QUESTION" => key,
                "DNSSEC_RESULT" => result,
                "DNS_SERVER" => server,
                "DNS_SERVER_FEATURE_LEVEL" => level,
            ],
            "DNSSEC validation failed for question {key}: {result}"
        );
    }

    log_debug!(
        "{} transaction {} for <{key}> on scope {} now complete with <{}> from {} ({}; {}).",
        if t.bypass.is_some() {
            "Bypass"
        } else {
            "Regular"
        },
        t.id.get(),
        t.describe_scope(),
        match t.answer_errno.get() {
            Some(e) if state == DnsTransactionState::Errno => {
                errno_to_name(e as i32).unwrap_or("n/a")
            }
            _ => state.as_str(),
        },
        t.answer_source
            .get()
            .map_or("none", DnsTransactionSource::as_str),
        if t.has_flag(SD_RESOLVED_NO_VALIDATE) {
            "not validated"
        } else if t.is_authenticated() {
            "authenticated"
        } else {
            "unsigned"
        },
        if t.answer_query_flags.get() & SD_RESOLVED_CONFIDENTIAL != 0 {
            "confidential"
        } else {
            "non-confidential"
        }
    );

    t.state.set(state);

    dns_transaction_close_connection(m, t, true);
    dns_transaction_stop_timeout(m, t);

    // Those that were told are put aside, so that everybody hears it once, also who joins meanwhile.
    with_block_gc(t, || {
        while let Some(c) = t.notify_query_candidates.first() {
            t.notify_query_candidates
                .move_to(&t.notify_query_candidates_done, &c);
            dns_query_candidate_notify(m, &c);
        }
        t.notify_query_candidates
            .swap(&t.notify_query_candidates_done);

        while let Some(z) = t.notify_zone_items.first() {
            t.notify_zone_items.move_to(&t.notify_zone_items_done, &z);
            dns_zone_item_notify(m, &z);
        }
        t.notify_zone_items.swap(&t.notify_zone_items_done);
        if t.probing.get() && t.state.get() == DnsTransactionState::AttemptsMaxReached {
            let _ = dns_scope_announce(m, Some(&t.scope), false);
        }

        while let Some(d) = t.notify_transactions.first() {
            t.notify_transactions
                .move_to(&t.notify_transactions_done, &d);
            dns_transaction_notify(m, &d, t);
        }
        t.notify_transactions.swap(&t.notify_transactions_done);
    });

    dns_transaction_gc(m, t);
}

fn dns_transaction_complete_errno(m: &mut Manager, t: &Rc<DnsTransaction>, error: Errno) {
    t.answer_errno.set(Some(error));
    dns_transaction_complete(m, t, DnsTransactionState::Errno);
}

/// Picks a server and a feature level for it. Returns whether it is another server than before, `ESRCH` if there is none.
fn dns_transaction_pick_server(m: &mut Manager, t: &Rc<DnsTransaction>) -> Result<bool> {
    let server = dns_scope_get_dns_server(m, &t.scope).ok_or(Errno::ESRCH)?;
    let is_new = !t.server.is(&server);

    // What we learnt about one server is not true for another.
    if is_new {
        t.clamp_feature_level_servfail.set(None);
    }

    let mut level = dns_server_possible_feature_level(m, &server);
    if let Some(clamp) = t.clamp_feature_level_servfail.get() {
        level = level.min(clamp);
    }
    t.current_feature_level.set(Some(level));

    log_debug!(
        "Using feature level {level} for transaction {}.",
        t.id.get()
    );

    if !is_new {
        return Ok(false);
    }

    if let Some(old) = t.server.set(Some(dns_server_ref(&server))) {
        dns_server_unref(m, old);
    }
    t.n_picked_servers.set(t.n_picked_servers.get() + 1);

    log_debug!(
        "Using DNS server {} for transaction {}.",
        dns_server_string_full(&server),
        t.id.get()
    );
    Ok(true)
}

fn dns_transaction_retry(m: &mut Manager, t: &Rc<DnsTransaction>, next_server: bool) {
    if next_server && t.scope.protocol == DnsProtocol::Dns {
        log_debug!(
            "Retrying transaction {}, after switching servers.",
            t.id.get()
        );
    } else {
        log_debug!("Retrying transaction {}.", t.id.get());
    }

    if next_server {
        dns_scope_next_dns_server(m, &t.scope, t.server.get().as_ref());
    }

    if let Err(e) = dns_transaction_go(m, t) {
        dns_transaction_complete_errno(m, t, e);
    }
}

/// Tries another server, unless all of them were tried.
fn dns_transaction_limited_retry(m: &mut Manager, t: &Rc<DnsTransaction>) -> bool {
    if t.n_picked_servers.get() as usize >= dns_scope_get_n_dns_servers(m, &t.scope) {
        return false;
    }
    dns_transaction_retry(m, t, true);
    true
}

/// If we learnt that the server can do less than we asked it for, starts again with the same server and a new ID. Some servers answer
/// with rubbish to an OPT record or the DO bit, see
/// the mailing list dnssec-trigger in November 2014. Returns whether it did so.
fn dns_transaction_maybe_restart(m: &mut Manager, t: &Rc<DnsTransaction>) -> Result<bool> {
    let Some((server, level)) = t.server_and_level() else {
        return Ok(false);
    };
    if level <= dns_server_possible_feature_level(m, &server) {
        return Ok(false);
    }

    log_debug!(
        "Server feature level is now lower than when we began our transaction. Restarting with new ID."
    );
    dns_transaction_shuffle_id(m, t);

    dns_transaction_go(m, t)?;
    Ok(true)
}

fn on_transaction_stream_error(m: &mut Manager, t: &Rc<DnsTransaction>, error: Errno) {
    dns_transaction_close_connection(m, t, true);

    if !errno_is_disconnect(error) {
        dns_transaction_complete_errno(m, t, error);
    } else if t.scope.protocol == DnsProtocol::Llmnr {
        // The host does not do LLMNR, so there is no answer in this scope.
        dns_transaction_complete(m, t, DnsTransactionState::NotFound);
    } else {
        dns_transaction_retry(m, t, true);
    }
}

fn dns_transaction_on_stream_packet(
    m: &mut Manager,
    t: &Rc<DnsTransaction>,
    s: &DnsStream,
    p: &Rc<DnsPacket>,
) {
    let encrypted = s.encrypted.get();

    dns_transaction_close_connection(m, t, true);

    if dns_packet_validate_reply(p) != Ok(true) {
        log_debug!("Invalid TCP reply packet.");
        dns_transaction_complete(m, t, DnsTransactionState::InvalidReply);
        return;
    }

    dns_scope_check_conflicts(m, &t.scope, p);

    with_block_gc(t, || dns_transaction_process_reply(m, t, p, encrypted));

    // If that was of no use there is no point in trying again, nothing works better than TCP.
    if t.state.get() == DnsTransactionState::Pending {
        dns_transaction_complete(m, t, DnsTransactionState::InvalidReply);
    } else {
        dns_transaction_gc(m, t);
    }
}

fn on_stream_complete(m: &mut Manager, s: &Rc<DnsStream>, error: Option<Errno>) -> Result {
    let Some(error) = error else {
        return Ok(());
    };

    if errno_is_disconnect(error) && s.protocol != DnsProtocol::Llmnr {
        log_debug_errno!(error, "Connection failure for DNS TCP stream");

        if error != Errno::ECONNRESET
            && let Some(t) = s.transactions.first()
            && let Some((server, level)) = t.server_and_level()
        {
            dns_server_packet_lost(m, &server, libc::IPPROTO_TCP, level);
        }
    }

    // Otherwise transactions that are started again below would pick the same stream.
    dns_stream_detach(m, s);

    // One of them may free others, so take the first of the list each time.
    while let Some(t) = s.transactions.first() {
        on_transaction_stream_error(m, &t, error);
    }
    Ok(())
}

fn on_stream_packet(m: &mut Manager, s: &Rc<DnsStream>, p: &Rc<DnsPacket>) -> Result {
    if let Some(t) = m.dns_transactions.get(&p.id()).cloned()
        && t.stream.is(s)
    {
        dns_transaction_on_stream_packet(m, &t, s, p);
        return Ok(());
    }

    // The transaction may have been cancelled.
    log_debug!(
        "Received unexpected TCP reply packet with id {}, ignoring.",
        p.id()
    );
    Ok(())
}

fn dns_transaction_port(t: &DnsTransaction, server: &DnsServer) -> u16 {
    match server.port {
        0 if t.is_tls() => 853,
        0 => 53,
        port => port,
    }
}

/// Without OpenSSL this is treated as if the connection was lost, so that opportunistic DNS-over-TLS falls back to plain DNS.
fn dns_transaction_connect_tls(m: &mut Manager, t: &DnsTransaction, s: &Rc<DnsStream>) -> Result {
    static LOGGED: AtomicBool = AtomicBool::new(false);

    let (server, level) = t.server_and_level().ok_or(Errno::ESRCH)?;
    let r = dnstls_stream_connect_tls(m, s, &server);
    if r != Err(Errno::EOPNOTSUPP) {
        return r;
    }

    if !LOGGED.swap(true, Ordering::Relaxed) {
        log_struct!(
            LOG_WARNING,
            [
                "MESSAGE_ID" => SD_MESSAGE_MISSING_DEPENDENCY,
                "FEATURE" => "DNS-over-TLS",
            ],
            "DNS-over-TLS has been requested but the required TLS libraries (libssl/libcrypto) are not installed."
        );
    }
    dns_server_packet_lost(m, &server, libc::IPPROTO_TCP, level);
    Err(Errno::ECONNREFUSED)
}

/// A new stream, which others can use as well if it is to a server.
fn dns_transaction_new_stream(
    m: &mut Manager,
    t: &DnsTransaction,
    type_: DnsStreamType,
    fd: OwnedFd,
    address: Option<&Sockaddr>,
    timeout: Usec,
) -> Result<Rc<DnsStream>> {
    let s = dns_stream_new(
        m,
        type_,
        t.scope.protocol,
        fd,
        address,
        on_stream_packet,
        Some(on_stream_complete),
        timeout,
    )?;

    if t.scope.protocol == DnsProtocol::Dns
        && t.is_tls()
        && let Err(e) = dns_transaction_connect_tls(m, t, &s)
    {
        dns_stream_unref(m, s);
        return Err(e);
    }

    if let Some(server) = t.server.get() {
        dns_server_unref_stream(m, &server);
        s.server.set(Some(dns_server_ref(&server)));
        server.stream.set(Some(dns_stream_ref(&s)));
    }

    // It would be hard to find out from the socket if we connect to the local host.
    s.ifindex.set(dns_scope_ifindex(&t.scope));
    Ok(s)
}

fn dns_transaction_emit_tcp(m: &mut Manager, t: &Rc<DnsTransaction>) -> Result {
    dns_transaction_close_connection(m, t, true);

    let mut timeout = DNS_STREAM_DEFAULT_TIMEOUT_USEC;
    let mut address = None;
    let s = match t.scope.protocol {
        DnsProtocol::Dns => {
            dns_transaction_pick_server(m, t)?;
            let (server, level) = t.server_and_level().ok_or(Errno::ESRCH)?;

            if manager_server_is_stub(m, &server) {
                return Err(Errno::ELOOP);
            }

            dns_transaction_check_type(m, t, &server)?;
            dns_transaction_adjust_opt(m, t, &server, level)?;

            // In opportunistic mode DNS-over-TLS may be blocked without any notice, and that for all servers.
            if level.is_tls()
                && dns_server_get_dns_over_tls_mode(m, &server) == DnsOverTlsMode::Opportunistic
            {
                timeout = DNS_STREAM_OPPORTUNISTIC_TLS_TIMEOUT_USEC;
            }

            match server.stream.get() {
                Some(s) if s.encrypted.get() == level.is_tls() => dns_stream_ref(&s),
                _ => {
                    let port = dns_transaction_port(t, &server);
                    let fd = dns_scope_socket_tcp(
                        m,
                        &t.scope,
                        None,
                        Some(&server),
                        port,
                        Some(&mut address),
                    )?;
                    let type_ = DnsStreamType::Lookup;
                    dns_transaction_new_stream(m, t, type_, fd, address.as_ref(), timeout)?
                }
            }
        }

        DnsProtocol::Llmnr => {
            let (peer, port) = if let Some(p) = t.received.get() {
                // There is a reply, but it was truncated: ask whoever sent it.
                (p.sender, p.sender_port)
            } else {
                // Or else the owner of the address, if we look for its name.
                let a = dns_name_address(dns_transaction_key(t).name())?.ok_or(Errno::EINVAL)?;
                if in_addr_family(a) != t.scope.family {
                    return Err(Errno::ESRCH);
                }
                (Some(a), LLMNR_PORT)
            };
            let fd = dns_scope_socket_tcp(m, &t.scope, peer, None, port, Some(&mut address))?;
            let type_ = DnsStreamType::LlmnrSend;
            dns_transaction_new_stream(m, t, type_, fd, address.as_ref(), timeout)?
        }

        DnsProtocol::Mdns => return Err(Errno::EAFNOSUPPORT),
    };

    t.stream.set(Some(s.clone()));
    s.transactions.prepend(t);

    let sent = t.sent.get().ok_or(Errno::EINVAL)?;
    if let Err(e) = dns_stream_write_packet(m, &s, &sent) {
        dns_transaction_close_connection(m, t, false);
        return Err(e);
    }

    dns_transaction_reset_answer(t);

    t.tried_stream.set(true);
    Ok(())
}

/// `EOPNOTSUPP` if we want records of DNSSEC from a server that does not do that.
fn dns_transaction_check_type(m: &Manager, t: &DnsTransaction, server: &DnsServer) -> Result {
    if t.bypass.is_none()
        && !dns_server_dnssec_supported(m, server)
        && dns_type_is_dnssec(dns_transaction_key(t).type_)
    {
        return Err(Errno::EOPNOTSUPP);
    }
    Ok(())
}

/// Gives the packet the OPT record for the feature level, unless it is one to be passed on as it is.
fn dns_transaction_adjust_opt(
    m: &Manager,
    t: &DnsTransaction,
    server: &DnsServer,
    level: DnsServerFeatureLevel,
) -> Result {
    if t.bypass.is_some() {
        return Ok(());
    }
    let mut sent = t.sent.take().ok_or(Errno::EINVAL)?;
    let r = dns_server_adjust_opt(m, server, Rc::make_mut(&mut sent), level);
    t.sent.set(Some(sent));
    r
}

fn dns_transaction_cache_answer(m: &Manager, t: &DnsTransaction) {
    // For mDNS this happens whenever there is a packet.
    if t.scope.protocol == DnsProtocol::Mdns {
        return;
    }

    if m.enable_cache == DnsCacheMode::No {
        return;
    }

    // Not if there is DNSSEC, but not for this transaction.
    if t.has_flag(SD_RESOLVED_NO_VALIDATE) && t.scope.dnssec_mode.get() != DnssecMode::No {
        return;
    }

    // Nor if it only could not be validated because the query went out without DO. Later ones may have it, and there is no
    // guarantee that the cache is flushed before.
    if t.answer_dnssec_result.get() == Some(DnssecResult::IncompatibleServer)
        && t.server
            .get()
            .is_some_and(|s| dns_server_dnssec_supported(m, &s))
    {
        return;
    }

    let Some(received) = t.received.get() else {
        return;
    };
    if !m.cache_from_localhost && received.sender.is_none_or(in_addr_is_localhost) {
        return;
    }

    // Without DO and without an extended error there is nothing in the packet that is not in the answer.
    let full_packet = dns_packet_do(&received)
        || t.answer_ede_rcode.get() > 0
        || t.answer_ede_msg.borrow().is_some();

    let _ = dns_cache_put(
        &mut t.scope.cache.borrow_mut(),
        m.enable_cache,
        t.scope.protocol,
        Some(&dns_transaction_key(t)),
        t.answer_rcode.get(),
        &t.answer.borrow(),
        full_packet.then_some(&received),
        t.answer_query_flags.get(),
        t.answer_dnssec_result.get(),
        t.answer_nsec_ttl.get(),
        received.sender,
        m.stale_retention_usec,
    );
}

fn dns_transaction_dnssec_is_live(t: &DnsTransaction) -> bool {
    t.dnssec_transactions
        .to_vec()
        .iter()
        .any(|dt| dt.state.get().is_live())
}

/// Whether all auxiliary transactions are complete and we can validate. False as well if this one is complete or was started again
/// because one of them failed.
fn dns_transaction_dnssec_ready(m: &mut Manager, t: &Rc<DnsTransaction>) -> Result<bool> {
    let mut failed = false;
    for dt in t.dnssec_transactions.to_vec() {
        match dt.state.get() {
            DnsTransactionState::Null
            | DnsTransactionState::Pending
            | DnsTransactionState::Validating => return Ok(false),

            DnsTransactionState::Success => (),

            // Some servers return these for empty non-terminals or missing DS records, which is good enough when we look for the
            // proof that something is not signed.
            DnsTransactionState::RcodeFailure
                if matches!(
                    dt.answer_rcode.get(),
                    DNS_RCODE_NXDOMAIN | DNS_RCODE_SERVFAIL
                ) => {}

            DnsTransactionState::RcodeFailure => {
                log_debug!(
                    "Auxiliary DNSSEC RR query failed with rcode={}.",
                    format_dns_rcode(dt.answer_rcode.get())
                );
                failed = true;
            }

            DnsTransactionState::DnssecFailed => {
                let ede_rcode = dt.answer_ede_rcode.get();
                log_debug!(
                    "Auxiliary DNSSEC RR query failed validation: {}{}",
                    dt.answer_dnssec_result
                        .get()
                        .map_or("n/a", DnssecResult::as_str),
                    if ede_rcode >= 0 {
                        format!(" ({})", dt.describe_ede())
                    } else {
                        String::new()
                    }
                );

                t.answer_dnssec_result.set(dt.answer_dnssec_result.get());
                t.answer_ede_rcode.set(ede_rcode);
                t.answer_ede_msg.replace(dt.answer_ede_msg.borrow().clone());

                // Nobody is going to validate it.
                t.answer.take();

                dns_transaction_complete(m, t, DnsTransactionState::DnssecFailed);
                return Ok(false);
            }

            state => {
                log_debug!("Auxiliary DNSSEC RR query failed with {state}");
                failed = true;
            }
        }
        if failed {
            break;
        }
    }
    if !failed {
        return Ok(true);
    }

    // It may have told us something about the server, e.g. that it does not do DNSSEC at all, and we are allowed to go without.
    if dns_transaction_maybe_restart(m, t)? {
        return Ok(false);
    }

    t.answer_dnssec_result
        .set(Some(DnssecResult::FailedAuxiliary));
    dns_transaction_complete(m, t, DnsTransactionState::DnssecFailed);
    Ok(false)
}

fn dns_transaction_process_dnssec(m: &mut Manager, t: &Rc<DnsTransaction>) {
    if let Err(e) = dns_transaction_process_dnssec_internal(m, t) {
        dns_transaction_complete_errno(m, t, e);
    }
}

fn dns_transaction_process_dnssec_internal(m: &mut Manager, t: &Rc<DnsTransaction>) -> Result {
    if !dns_transaction_dnssec_ready(m, t)? {
        return Ok(());
    }

    // The auxiliary transactions may have taught us something.
    if dns_transaction_maybe_restart(m, t)? {
        return Ok(());
    }

    match dns_transaction_validate_dnssec(m, t) {
        Err(Errno::EBADMSG) => {
            dns_transaction_complete(m, t, DnsTransactionState::InvalidReply);
            return Ok(());
        }
        r => drop(r?),
    }

    let result = t.answer_dnssec_result.get();
    let incompatible = result == Some(DnssecResult::IncompatibleServer);
    if incompatible && t.scope.dnssec_mode.get() == DnssecMode::Yes {
        // We insist on DNSSEC, so maybe another server is better.
        if !dns_transaction_limited_retry(m, t) {
            dns_transaction_complete(m, t, DnsTransactionState::DnssecFailed);
        }
        return Ok(());
    }

    // None is without validation. An incompatible server is one that we have to trust.
    if !matches!(
        result,
        None | Some(
            DnssecResult::Validated | DnssecResult::Unsigned | DnssecResult::IncompatibleServer
        )
    ) {
        dns_transaction_complete(m, t, DnsTransactionState::DnssecFailed);
        return Ok(());
    }

    // It is not to blame if we did not ask for DO.
    if incompatible
        && let Some(server) = t.server.get()
        && !dns_server_dnssec_supported(m, &server)
    {
        dns_server_warn_downgrade(&server);
    }

    dns_transaction_cache_answer(m, t);

    let state = if t.answer_rcode.get() == DNS_RCODE_SUCCESS {
        DnsTransactionState::Success
    } else {
        DnsTransactionState::RcodeFailure
    };
    dns_transaction_complete(m, t, state);
    Ok(())
}

/// Whether the question is answered, directly or by a CNAME or DNAME, and what is known about that.
fn dns_transaction_has_positive_answer(t: &DnsTransaction) -> Result<Option<DnsAnswerFlags>> {
    let (answer, key) = (t.answer.borrow(), dns_transaction_key(t));
    if let Some(flags) = dns_answer_match_key(&answer, &key)? {
        return Ok(Some(flags));
    }
    Ok(dns_answer_find_cname_or_dname(&answer, &key)?.map(|(_, flags)| flags))
}

/// If there is a record that matches, the rcode is success. By RFC 6604 Section 3 it is about the end of a chain of CNAME and DNAME, but
/// not all servers do that, and with DNSSEC we can only prove the first element. We look up the rest of the chain anyway, and find out
/// then that it does not exist.
fn dns_transaction_fix_rcode(t: &DnsTransaction) -> Result {
    if t.answer_rcode.get() == DNS_RCODE_NXDOMAIN
        && dns_transaction_has_positive_answer(t)?.is_some()
    {
        t.answer_rcode.set(DNS_RCODE_SUCCESS);
    }
    Ok(())
}

/// This may free the transaction, and the query that it is for. Callers must not go on with either.
pub fn dns_transaction_process_reply(
    m: &mut Manager,
    t: &Rc<DnsTransaction>,
    p: &Rc<DnsPacket>,
    encrypted: bool,
) {
    if let Err(e) = dns_transaction_process_reply_internal(m, t, p, encrypted) {
        dns_transaction_complete_errno(m, t, e);
    }
}

/// By UDP the reply is not complete, or may be forged. Tries again by TCP.
fn dns_transaction_retry_with_tcp(m: &mut Manager, t: &Rc<DnsTransaction>) -> Result {
    match dns_transaction_emit_tcp(m, t) {
        Ok(()) => (),
        Err(Errno::ESRCH) => dns_transaction_complete(m, t, DnsTransactionState::NoServers),
        Err(Errno::EOPNOTSUPP) => {
            dns_transaction_complete(m, t, DnsTransactionState::RrTypeUnsupported);
        }
        // There is nobody else to ask in LLMNR.
        Err(e) if t.scope.protocol != DnsProtocol::Dns => return Err(e),
        Err(_) => {
            if !dns_transaction_limited_retry(m, t) {
                dns_transaction_complete(m, t, DnsTransactionState::AttemptsMaxReached);
            }
        }
    }
    Ok(())
}

/// If a server of classic DNS reports a failure, it may be worth asking again. Returns false if that happens, or if the transaction is
/// complete, and true if the reply is to be processed.
fn dns_transaction_check_rcode(m: &mut Manager, t: &Rc<DnsTransaction>, p: &DnsPacket) -> bool {
    let rcode = dns_packet_rcode(p);
    let name = format_dns_rcode(rcode);

    if t.bypass.is_none()
        && matches!(
            rcode,
            DNS_RCODE_FORMERR | DNS_RCODE_SERVFAIL | DNS_RCODE_NOTIMP
        )
    {
        // If the server says in detail what is wrong, asking for less is not going to help.
        let ede_rcode = t.answer_ede_rcode.get();
        if ede_rcode >= 0 && rcode == DNS_RCODE_SERVFAIL {
            if dns_ede_rcode_is_dnssec(ede_rcode) {
                // That is up to who runs the domain.
                log_debug!(
                    "Server returned error: {name} ({}). Lookup failed.",
                    t.describe_ede()
                );
                t.answer_dnssec_result
                    .set(Some(DnssecResult::UpstreamFailure));
                dns_transaction_complete(m, t, DnsTransactionState::DnssecFailed);
                return false;
            }

            if ede_rcode == DNS_EDE_RCODE_NOT_READY {
                log_debug!(
                    "Server returned error: {name} ({}), retrying transaction.",
                    t.describe_ede()
                );
                dns_transaction_retry(m, t, false);
                return false;
            }

            log_debug!("Server returned error: {name} ({})", t.describe_ede());
            return true;
        }

        let level = t.current_feature_level.get();
        if level <= Some(DnsServerFeatureLevel::Udp) {
            // It cannot get simpler. TCP would help against lost packets, but there is a reply.
            if dns_transaction_limited_retry(m, t) {
                return false;
            }
            log_debug!("Server returned error: {name}");
            return true;
        }

        if rcode == DNS_RCODE_SERVFAIL && t.clamp_feature_level_servfail.get().is_none() {
            // There are many reasons for this, and it may be gone soon. So ask once more in the same way, and mark that we did.
            t.clamp_feature_level_servfail.set(level);
            log_debug!("Server returned error {name}, retrying transaction.");
        } else {
            let lower = match level {
                Some(DnsServerFeatureLevel::TlsDo) => Some(DnsServerFeatureLevel::TlsPlain),
                // Not to TLS, which we do not use now.
                Some(DnsServerFeatureLevel::Do) => Some(DnsServerFeatureLevel::Edns0),
                level => level.map(DnsServerFeatureLevel::lower),
            };
            t.clamp_feature_level_servfail.set(lower);
            log_debug!(
                "Server returned error {name}, retrying transaction with reduced feature level {}.",
                lower.map_or("n/a", DnsServerFeatureLevel::as_str)
            );
        }

        dns_transaction_retry(m, t, false);
        return false;
    }

    if rcode == DNS_RCODE_REFUSED {
        if t.answer_ede_rcode.get() >= 0 {
            log_debug!(
                "Server returned REFUSED ({}), switching servers, and retrying.",
                format_dns_ede_rcode(t.answer_ede_rcode.get())
            );
        } else {
            log_debug!("Server returned REFUSED, switching servers, and retrying.");
        }
        return !dns_transaction_limited_retry(m, t);
    }

    if p.tc()
        && let Some((server, level)) = t.server_and_level()
    {
        dns_server_packet_truncated(m, &server, level);
    }
    true
}

fn dns_transaction_process_reply_internal(
    m: &mut Manager,
    t: &Rc<DnsTransaction>,
    p: &Rc<DnsPacket>,
    encrypted: bool,
) -> Result {
    if t.state.get() != DnsTransactionState::Pending {
        return Ok(());
    }

    let rcode = dns_packet_rcode(p);

    // Only at the first attempt, so that this counts queries.
    if t.n_attempts.get() == 1 && !matches!(rcode, DNS_RCODE_SUCCESS | DNS_RCODE_NXDOMAIN) {
        m.n_failure_responses_total = m.n_failure_responses_total.wrapping_add(1);
    }

    log_debug!(
        "Processing incoming packet of size {} on transaction {} (rcode={}).",
        p.size(),
        t.id.get(),
        format_dns_rcode(rcode)
    );

    let protocol = t.scope.protocol;
    // For classic DNS the kernel looks after that, since the socket is connected.
    if protocol != DnsProtocol::Dns {
        if p.ifindex != dns_scope_ifindex(&t.scope) || p.family != t.scope.family {
            return Ok(());
        }

        // This is no reply, but tells during probing that somebody else has the name.
        if protocol == DnsProtocol::Llmnr && p.llmnr_t() {
            dns_transaction_tentative(m, t, p);
            return Ok(());
        }
    }

    t.received.set(Some(p.clone()));

    t.answer_source.set(Some(DnsTransactionSource::Network));

    // Truncated by TCP, or the reply to something else? Then somebody plays tricks on us. In mDNS they cannot be truncated either.
    let bogus = if p.ipproto == libc::IPPROTO_TCP {
        p.tc() || p.id() != t.id.get()
    } else {
        p.tc() && protocol == DnsProtocol::Mdns
    };
    if bogus {
        dns_transaction_complete(m, t, DnsTransactionState::InvalidReply);
        return Ok(());
    }

    if p.tc() {
        log_debug!("Reply truncated, retrying via TCP.");
        return dns_transaction_retry_with_tcp(m, t);
    }

    if protocol == DnsProtocol::Dns && p.is_fragmented() {
        if let Some(server) = t.server.get() {
            dns_server_packet_udp_fragmented(m, &server, dns_packet_size_unfragmented(p));
        }

        // Fragments are easy to forge. But servers that need the lowest level often do not have TCP.
        if t.current_feature_level.get() > Some(DnsServerFeatureLevel::Udp) {
            log_debug!(
                "Reply fragmented, retrying via TCP. (Largest fragment size: {}; Datagram size: {})",
                p.fragsize,
                p.size()
            );
            return dns_transaction_retry_with_tcp(m, t);
        }
    }

    if dns_packet_extract(p).is_err() {
        if let Some((server, level)) = t.server_and_level() {
            dns_server_packet_invalid(m, &server, level);

            if dns_transaction_maybe_restart(m, t)? {
                return Ok(());
            }
        }

        dns_transaction_complete(m, t, DnsTransactionState::InvalidReply);
        return Ok(());
    }
    // The OPT record has more bits of it.
    let rcode = dns_packet_rcode(p);

    if protocol == DnsProtocol::Dns {
        t.set_ede(p);
        if !dns_transaction_check_rcode(m, t, p) {
            return Ok(());
        }
    } else {
        dns_scope_packet_received(&t.scope, p.timestamp.wrapping_sub(t.start_usec.get()));
    }

    if let Some((server, level)) = t.server_and_level() {
        // The packet is fine, and it was not before we lowered the feature level.
        if matches!(rcode, DNS_RCODE_SUCCESS | DNS_RCODE_NXDOMAIN)
            && let Some(clamp) = t.clamp_feature_level_servfail.get()
        {
            dns_server_packet_rcode_downgrade(m, &server, clamp);
        }

        if p.opt().is_none() {
            dns_server_packet_bad_opt(m, &server, level);
        }

        if t.sent.get().is_some_and(|sent| dns_packet_do(&sent)) && !dns_packet_do(p) {
            dns_server_packet_do_off(m, &server, level);
        }

        // This also keeps track of the largest size, for what we announce in EDNS(0).
        dns_server_packet_received(
            m,
            &server,
            p.ipproto,
            level,
            dns_packet_size_unfragmented(p),
        );
    }

    if dns_transaction_maybe_restart(m, t)? {
        return Ok(());
    }

    // By section 6 of RFC 6762 there is no question in replies of mDNS.
    if protocol != DnsProtocol::Mdns && !dns_packet_is_reply_for(p, &dns_transaction_key(t))? {
        dns_transaction_complete(m, t, DnsTransactionState::InvalidReply);
        return Ok(());
    }

    // Only the validated part of this is going to be left. All of it, with RRSIG and so on, still is in `received`, for clients that
    // want it.
    t.answer.replace(p.answer());
    t.answer_rcode.set(rcode);
    t.answer_dnssec_result.set(None);
    t.set_answer_flag(SD_RESOLVED_AUTHENTICATED, false);
    t.set_answer_flag(SD_RESOLVED_CONFIDENTIAL, encrypted);

    dns_transaction_fix_rcode(t)?;

    let r = with_block_gc(t, || dns_transaction_request_dnssec_keys(m, t));
    if !dns_transaction_gc(m, t) {
        return Ok(());
    }

    // An auxiliary transaction may have failed at once, and this one with it.
    if t.state.get() != DnsTransactionState::Pending {
        return Ok(());
    }
    if r? {
        t.state.set(DnsTransactionState::Validating);
        dns_transaction_close_connection(m, t, true);
        dns_transaction_stop_timeout(m, t);
        return Ok(());
    }

    dns_transaction_process_dnssec(m, t);
    Ok(())
}

fn on_dns_packet(m: &mut Manager, t: &Rc<DnsTransaction>) {
    let r = {
        let fd = t.dns_udp_fd.borrow().clone();
        let Some(fd) = fd else {
            return;
        };
        manager_recv(m, fd.as_fd(), DnsProtocol::Dns)
    };
    let p = match r {
        Ok(Some(p)) => p,
        Ok(None) => return,
        Err(e) => {
            if errno_is_disconnect(e) {
                // This is how the kernel tells about errors by ICMP. The packet is as good as lost.
                log_debug_errno!(e, "Connection failure for DNS UDP packet");
                if let Some((server, level)) = t.server_and_level() {
                    dns_server_packet_lost(m, &server, libc::IPPROTO_UDP, level);
                }

                dns_transaction_close_connection(m, t, false);

                if dns_transaction_limited_retry(m, t) {
                    return;
                }
            }
            dns_transaction_complete_errno(m, t, e);
            return;
        }
    };

    match dns_packet_validate_reply(&p) {
        Err(e) => {
            log_debug_errno!(e, "Received invalid DNS packet as response, ignoring");
            return;
        }
        Ok(false) => {
            log_debug!("Received inappropriate DNS packet as response, ignoring.");
            return;
        }
        Ok(true) => (),
    }

    if p.id() != t.id.get() {
        log_debug!("Received packet with incorrect transaction ID, ignoring.");
        return;
    }

    dns_transaction_process_reply(m, t, &p, false);
}

/// `EAGAIN` if the server is to be asked by TCP.
fn dns_transaction_emit_udp(m: &mut Manager, t: &Rc<DnsTransaction>) -> Result {
    if t.scope.protocol == DnsProtocol::Dns {
        let is_new = dns_transaction_pick_server(m, t)?;
        let (server, level) = t.server_and_level().ok_or(Errno::ESRCH)?;

        if manager_server_is_stub(m, &server) {
            return Err(Errno::ELOOP);
        }

        if level < DnsServerFeatureLevel::Udp || level.is_tls() {
            return Err(Errno::EAGAIN);
        }

        dns_transaction_check_type(m, t, &server)?;

        if is_new || t.dns_udp_fd.borrow().is_none() {
            dns_transaction_close_connection(m, t, true);

            // That may set some descriptors free.
            manager_socket_graveyard_process(m);

            let fd = dns_scope_socket_udp(m, &t.scope, &server)?;

            let transaction = t.clone();
            let source = m.event_loop().add_io(
                fd.as_raw_fd(),
                libc::EPOLLIN as u32,
                Rc::new(move |m: &mut Manager, _, _| {
                    on_dns_packet(m, &transaction);
                    Ok(())
                }),
            )?;
            m.event_loop()
                .set_description(source, "dns-transaction-udp");
            t.dns_udp_event_source.set(Some(source));
            t.dns_udp_fd.replace(Some(Rc::new(fd)));
        }

        dns_transaction_adjust_opt(m, t, &server, level)?;
    } else {
        dns_transaction_close_connection(m, t, true);
    }

    let sent = t.sent.get().ok_or(Errno::EINVAL)?;
    let fd = t.dns_udp_fd.borrow().clone();
    let family = t
        .server
        .get()
        .map_or(AF_UNSPEC, |s| in_addr_family(s.address));
    dns_scope_emit_udp(m, &t.scope, fd.as_ref().map(|fd| fd.as_fd()), family, &sent)?;

    dns_transaction_reset_answer(t);
    Ok(())
}

fn on_transaction_timeout(m: &mut Manager, t: &Rc<DnsTransaction>, usec: Usec) {
    t.seen_timeout.set(true);

    if t.initial_jitter_scheduled.get() && !t.initial_jitter_elapsed.get() {
        log_debug!(
            "Initial jitter phase for transaction {} elapsed.",
            t.id.get()
        );
        t.initial_jitter_elapsed.set(true);
    } else {
        if t.scope.protocol != DnsProtocol::Dns {
            dns_scope_packet_lost(&t.scope, usec.wrapping_sub(t.start_usec.get()));
        } else if let Some((server, level)) = t.server_and_level() {
            let protocol = if t.stream.is_some() {
                libc::IPPROTO_TCP
            } else {
                libc::IPPROTO_UDP
            };
            dns_server_packet_lost(m, &server, protocol, level);

            // If the next attempt has another feature level, a late reply to this one must not pass for its reply. The connection has
            // to be closed first, as long as we know the packet that may be in its queue.
            if level != dns_server_possible_feature_level(m, &server) {
                dns_transaction_close_connection(m, t, true);
                dns_transaction_shuffle_id(m, t);
            }
        }

        log_debug!("Timeout reached on transaction {}.", t.id.get());
    }

    // This is a lost packet, so take another server even if we tried them all.
    dns_transaction_retry(m, t, true);
}

/// `next_usec` is absolute, by `CLOCK_BOOTTIME`.
fn dns_transaction_setup_timeout(
    m: &mut Manager,
    t: &Rc<DnsTransaction>,
    timeout_usec: Usec,
    next_usec: Usec,
) -> Result {
    dns_transaction_stop_timeout(m, t);

    let transaction = t.clone();
    let source = m.event_loop().add_time_relative(
        CLOCK_BOOTTIME,
        timeout_usec,
        0,
        Rc::new(move |m: &mut Manager, _, fired| {
            if let Fired::Time(usec) = fired {
                on_transaction_timeout(m, &transaction, usec);
            }
            Ok(())
        }),
    )?;
    m.event_loop()
        .set_description(source, "dns-transaction-timeout");
    t.timeout_event_source.set(Some(source));

    t.next_attempt_after.set(next_usec);
    t.state.set(DnsTransactionState::Pending);
    Ok(())
}

fn transaction_get_resend_timeout(t: &DnsTransaction) -> Usec {
    match t.scope.protocol {
        DnsProtocol::Dns if t.stream.is_some() => TRANSACTION_TCP_TIMEOUT_USEC,
        DnsProtocol::Dns => TRANSACTION_UDP_TIMEOUT_USEC,

        DnsProtocol::Mdns if t.probing.get() => MDNS_PROBING_INTERVAL_USEC,
        // RFC 6762 Section 5.1 suggests a few seconds.
        DnsProtocol::Mdns => {
            assert!(
                t.n_attempts.get() > 0,
                "the transaction was not prepared for an attempt"
            );
            // There are MDNS_TRANSACTION_ATTEMPTS_MAX attempts at most.
            (1 << (t.n_attempts.get() - 1)) * USEC_PER_SEC
        }

        DnsProtocol::Llmnr => t.scope.resend_timeout.get(),
    }
}

/// Another order for each answer from the cache, as a simple way to spread the load. Not for LLMNR and mDNS, where the order can have a
/// meaning.
fn dns_transaction_randomize_answer(t: &DnsTransaction) {
    let mut answer = t.answer.borrow_mut();
    if t.scope.protocol == DnsProtocol::Dns && answer.len() > 1 {
        dns_answer_randomize(&mut answer);
    }
}

fn dns_transaction_complete_with_answer(
    m: &mut Manager,
    t: &Rc<DnsTransaction>,
    source: DnsTransactionSource,
    answer: DnsAnswer,
    authenticated: bool,
) {
    t.answer.replace(answer);
    t.answer_rcode.set(DNS_RCODE_SUCCESS);
    t.answer_source.set(Some(source));
    t.set_answer_flag(SD_RESOLVED_AUTHENTICATED, authenticated);
    t.set_answer_flag(SD_RESOLVED_CONFIDENTIAL, true);
    dns_transaction_complete(m, t, DnsTransactionState::Success);
}

/// Whether the cache has the answer, in which case the transaction is complete.
fn dns_transaction_try_cache(m: &mut Manager, t: &Rc<DnsTransaction>) -> Result<bool> {
    // If this changes the server, the cache may be flushed.
    dns_scope_get_dns_server(m, &t.scope);

    dns_cache_prune(&mut t.scope.cache.borrow_mut());

    // Stale data is only for the second attempt, when a server of classic DNS did not reply. In LLMNR and mDNS no reply means that
    // nobody has the name any more.
    let mut query_flags = t.query_flags;
    if t.n_attempts.get() == 1
        || t.scope.protocol != DnsProtocol::Dns
        || m.stale_retention_usec == 0
    {
        query_flags |= SD_RESOLVED_NO_STALE;
    }

    let key = dns_transaction_key(t);
    let found = dns_cache_lookup(&mut t.scope.cache.borrow_mut(), &key, query_flags)?;
    let Some(found) = found else {
        return Ok(false);
    };
    t.answer_rcode.set(found.rcode);
    t.answer.replace(found.answer);
    t.received.set(found.full_packet);
    t.answer_query_flags.set(found.query_flags);
    t.answer_dnssec_result.set(found.dnssec_result);

    dns_transaction_randomize_answer(t);

    // Who wants the packet as it is needs all of it.
    if t.bypass.is_some() && t.scope.protocol == DnsProtocol::Dns && t.received.is_none() {
        dns_transaction_reset_answer(t);
        return Ok(false);
    }

    if t.n_attempts.get() > 1 && query_flags & SD_RESOLVED_NO_STALE == 0 {
        if t.answer_rcode.get() == DNS_RCODE_SUCCESS {
            let n = if t.seen_timeout.get() {
                &mut m.n_timeouts_served_stale_total
            } else {
                &mut m.n_failure_responses_served_stale_total
            };
            *n = n.wrapping_add(1);
        }

        log_debug!(
            "Serve Stale response rcode={} for {}",
            format_dns_rcode(t.answer_rcode.get()),
            dns_resource_key_to_string(&key)
        );
    }

    t.answer_source.set(Some(DnsTransactionSource::Cache));
    if t.answer_rcode.get() == DNS_RCODE_SUCCESS {
        dns_transaction_complete(m, t, DnsTransactionState::Success);
    } else {
        if let Some(received) = t.received.get() {
            t.set_ede(&received);
        }
        dns_transaction_complete(m, t, DnsTransactionState::RcodeFailure);
    }
    Ok(true)
}

/// Whether the network has to be asked. If not, the transaction is complete, and it and its query may be gone.
fn dns_transaction_prepare(m: &mut Manager, t: &Rc<DnsTransaction>, ts: Usec) -> Result<bool> {
    dns_transaction_stop_timeout(m, t);

    if t.n_attempts.get() == 1 && t.seen_timeout.get() {
        m.n_timeouts_total = m.n_timeouts_total.wrapping_add(1);
    }

    if !dns_scope_network_good(m, &t.scope) {
        dns_transaction_complete(m, t, DnsTransactionState::NetworkDown);
        return Ok(false);
    }

    let protocol = t.scope.protocol;
    if t.n_attempts.get() >= dns_transaction_attempts_max(protocol, t.query_flags) {
        // That nobody answers is no error in LLMNR, but means that there is no such name.
        let state = if protocol == DnsProtocol::Llmnr {
            DnsTransactionState::NotFound
        } else {
            DnsTransactionState::AttemptsMaxReached
        };
        dns_transaction_complete(m, t, state);
        return Ok(false);
    }

    // RFC 4795, Section 2.7: not again after TCP.
    if protocol == DnsProtocol::Llmnr && t.tried_stream.get() {
        dns_transaction_complete(m, t, DnsTransactionState::AttemptsMaxReached);
        return Ok(false);
    }

    t.n_attempts.set(t.n_attempts.get() + 1);
    t.start_usec.set(ts);

    dns_transaction_reset_answer(t);
    dns_transaction_flush_dnssec_transactions(m, t);

    let key = dns_transaction_key(t);

    // DNSSEC is about classic DNS only.
    if protocol == DnsProtocol::Dns && !t.has_flag(SD_RESOLVED_NO_TRUST_ANCHOR) {
        let source = DnsTransactionSource::TrustAnchor;
        if let Some(answer) = dns_trust_anchor_lookup_positive(&m.trust_anchor, &key)? {
            dns_transaction_complete_with_answer(m, t, source, answer, true);
            return Ok(false);
        }

        if dns_name_is_root(key.name()) && key.type_ == DNS_TYPE_DS {
            // There is no DS record in the root zone, only we can know it. If we do not, nothing can be validated. If that is
            // allowed, an empty answer that is not signed makes whoever needs this take the root zone for unsigned.
            if t.scope.dnssec_mode.get() == DnssecMode::AllowDowngrade {
                let answer = DnsAnswer::default();
                dns_transaction_complete_with_answer(m, t, source, answer, false);
            } else {
                dns_transaction_complete(m, t, DnsTransactionState::NoTrustAnchor);
            }
            return Ok(false);
        }
    }

    // Records that we only probe for are not ours yet.
    if !t.has_flag(SD_RESOLVED_NO_ZONE)
        && let Some(found) = dns_zone_lookup(&t.scope.zone, &key, dns_scope_ifindex(&t.scope))?
            .filter(|found| !found.tentative)
    {
        let source = DnsTransactionSource::Zone;
        dns_transaction_complete_with_answer(m, t, source, found.answer, true);
        return Ok(false);
    }

    if !t.has_flag(SD_RESOLVED_NO_CACHE) && dns_transaction_try_cache(m, t)? {
        return Ok(false);
    }

    if t.has_flag(SD_RESOLVED_NO_NETWORK) {
        dns_transaction_complete(m, t, DnsTransactionState::NoSource);
        return Ok(false);
    }

    Ok(true)
}

/// For a query with type ANY, which is a probe: the records that we want to have. Adds to `nscount`.
fn dns_packet_append_zone(
    p: &mut DnsPacket,
    t: &DnsTransaction,
    k: &DnsResourceKey,
    nscount: &mut u32,
) -> Result {
    if k.type_ != DNS_TYPE_ANY {
        return Ok(());
    }
    let ifindex = t.scope.link.as_ref().map_or(0, |l| l.ifindex);
    let answer = dns_zone_lookup(&t.scope.zone, k, ifindex)?
        .map(|found| found.answer)
        .unwrap_or_default();
    dns_packet_append_answer(p, &answer, nscount)
}

/// What several queries of mDNS have in common that go out together.
struct MdnsQueries {
    keys: IndexSet<Rc<DnsResourceKey>>,
    /// If some of the records can have several owners, those that we know already are appended.
    add_known_answers: bool,
    /// How many of them fit into the first packet.
    ancount: u16,
}

/// Finds out what else can go into the packet of a transaction: the keys of those that would be sent now as well. `EAGAIN` if this
/// has to be done again, since one of them was completed.
fn mdns_make_dummy_packet(m: &mut Manager, t: &Rc<DnsTransaction>) -> Result<MdnsQueries> {
    let mut p = dns_packet_new_query(t.scope.protocol, 0, false)?;
    let key = dns_transaction_key(t);
    dns_packet_append_key(&mut p, &key, DnsAnswerFlags::empty())?;
    dns_packet_append_zone(&mut p, t, &key, &mut 0)?;

    let mut add_known_answers = key.is_shared();
    let mut qdcount = 1;
    let mut keys = IndexSet::from([key]);

    let ts = m.now(CLOCK_BOOTTIME);

    for other in t.scope.transactions.to_vec() {
        if Rc::ptr_eq(&other, t)
            || other.state.get() != DnsTransactionState::Pending
            || other.next_attempt_after.get() > ts
        {
            continue;
        }

        let key = dns_transaction_key(&other);
        if !keys.contains(&key) {
            // If there is no more room, one of the others is going to take care of the rest.
            let saved_size = match dns_packet_append_key(&mut p, &key, DnsAnswerFlags::empty()) {
                Err(Errno::EMSGSIZE) => break,
                r => r?,
            };
            match dns_packet_append_zone(&mut p, t, &key, &mut 0) {
                Err(Errno::EMSGSIZE) => {
                    dns_packet_truncate(&mut p, saved_size);
                    break;
                }
                r => r?,
            }
            keys.insert(key.clone());
        }

        if !dns_transaction_prepare(m, &other, ts)? {
            // This may have freed more than one.
            return Err(Errno::EAGAIN);
        }

        let timeout = transaction_get_resend_timeout(&other);
        dns_transaction_setup_timeout(m, &other, timeout, usec_add(ts, timeout))?;

        add_known_answers |= key.is_shared();

        qdcount += 1;
        if qdcount == u16::MAX {
            break;
        }
    }

    p.set_qdcount(qdcount);

    if add_known_answers {
        dns_cache_export_shared_to_packet(&t.scope.cache.borrow(), &mut p, ts, 0)?;
    }

    Ok(MdnsQueries {
        keys,
        add_known_answers,
        ancount: p.ancount(),
    })
}

/// If there are several packets, all but the last one say so by the TC bit.
fn dns_packet_mark_more(p: &mut DnsPacket) {
    let Some(mut more) = p.more() else {
        return;
    };
    // To have the only reference.
    p.set_more(None);
    dns_packet_set_flags(p, true, true);
    dns_packet_mark_more(Rc::make_mut(&mut more));
    p.set_more(Some(more));
}

fn dns_transaction_make_packet_mdns(m: &mut Manager, t: &Rc<DnsTransaction>) -> Result {
    // Always again, since there may be others by now to go out together.
    t.sent.take();

    let queries = loop {
        match mdns_make_dummy_packet(m, t) {
            Err(Errno::EAGAIN) => (),
            r => break r?,
        }
    };

    let mut p = dns_packet_new_query(t.scope.protocol, 0, false)?;

    for key in &queries.keys {
        dns_packet_append_key(&mut p, key, DnsAnswerFlags::empty())?;
    }
    p.set_qdcount(queries.keys.len() as u16);

    if queries.add_known_answers {
        let ts = m.now(CLOCK_BOOTTIME);
        let cache = t.scope.cache.borrow();
        dns_cache_export_shared_to_packet(&cache, &mut p, ts, queries.ancount.into())?;
    }

    let mut nscount = 0;
    for key in &queries.keys {
        dns_packet_append_zone(&mut p, t, key, &mut nscount)?;
    }
    p.set_nscount(nscount as u16);

    dns_packet_mark_more(&mut p);

    t.sent.set(Some(Rc::new(p)));
    Ok(())
}

fn dns_transaction_make_packet(m: &mut Manager, t: &Rc<DnsTransaction>) -> Result {
    if t.scope.protocol == DnsProtocol::Mdns {
        return dns_transaction_make_packet_mdns(m, t);
    }

    if t.sent.is_some() {
        return Ok(());
    }

    let mut p = match &t.bypass {
        // The original with our ID.
        Some(bypass) if bypass.protocol == t.scope.protocol => dns_packet_dup(bypass)?,
        _ => {
            let checking_disabled =
                !t.has_flag(SD_RESOLVED_NO_VALIDATE) && t.scope.dnssec_mode.get() != DnssecMode::No;
            let mut p = dns_packet_new_query(t.scope.protocol, 0, checking_disabled)?;
            dns_packet_append_key(&mut p, &dns_transaction_key(t), DnsAnswerFlags::empty())?;
            p.set_qdcount(1);
            p
        }
    };
    p.set_id(t.id.get());

    t.sent.set(Some(Rc::new(p)));
    Ok(())
}

/// Returns whether the transaction is pending now. If not, it is complete already, and it and the candidate of its query must not be
/// used any more.
pub fn dns_transaction_go(m: &mut Manager, t: &Rc<DnsTransaction>) -> Result<bool> {
    let ts = m.now(CLOCK_BOOTTIME);

    if !dns_transaction_prepare(m, t, ts)? {
        return Ok(false);
    }

    let key = dns_transaction_key(t);
    log_debug!(
        "Firing {} transaction {} for <{}> scope {} (validate={}).",
        if t.bypass.is_some() {
            "bypass"
        } else {
            "regular"
        },
        t.id.get(),
        dns_resource_key_to_string(&key),
        t.describe_scope(),
        if t.has_flag(SD_RESOLVED_NO_VALIDATE) {
            "no"
        } else {
            "yes"
        }
    );

    let protocol = t.scope.protocol;
    if !t.initial_jitter_scheduled.get() && protocol != DnsProtocol::Dns {
        t.initial_jitter_scheduled.set(true);
        t.n_attempts.set(0);

        // RFC 4795 Section 2.7 wants this for all queries of LLMNR, RFC 6762 Section 8.1 for probes of mDNS.
        let jitter = match protocol {
            DnsProtocol::Llmnr => random_u64_range(LLMNR_JITTER_INTERVAL_USEC),
            _ if t.probing.get() => random_u64_range(MDNS_PROBING_INTERVAL_USEC),
            _ => 0,
        };
        dns_transaction_setup_timeout(m, t, jitter, ts)?;

        log_debug!(
            "Delaying {protocol} transaction {} for {jitter}us.",
            t.id.get()
        );
        return Ok(true);
    }

    dns_transaction_make_packet(m, t)?;

    let is_below = |domain| dns_name_endswith(key.name(), domain) == Ok(true);
    let r = if protocol == DnsProtocol::Llmnr && (is_below("in-addr.arpa") || is_below("ip6.arpa"))
    {
        // RFC 4795, Section 2.4: names of addresses are always looked up by TCP.
        dns_transaction_emit_tcp(m, t)
    } else {
        let r = dns_transaction_emit_udp(m, t);
        let reason = match r {
            Err(Errno::EMSGSIZE) => Some("it is too large"),
            Err(Errno::EAGAIN) => Some("UDP isn't supported or DNS-over-TLS is selected"),
            Err(Errno::EPERM) => Some("UDP is blocked"),
            _ => None,
        };
        if let Some(reason) = reason {
            log_debug!("Sending query via TCP since {reason}.");
            dns_transaction_emit_tcp(m, t)
        } else {
            r
        }
    };

    if let Err(e) = r {
        return dns_transaction_go_failed(m, t, e);
    }

    let timeout = transaction_get_resend_timeout(t);
    dns_transaction_setup_timeout(m, t, timeout, usec_add(ts, timeout))?;
    Ok(true)
}

/// The packet could not be sent. The result is the one of [`dns_transaction_go`].
fn dns_transaction_go_failed(
    m: &mut Manager,
    t: &Rc<DnsTransaction>,
    error: Errno,
) -> Result<bool> {
    let protocol = t.scope.protocol;
    let state = match error {
        Errno::ELOOP if protocol == DnsProtocol::Dns => {
            sd_basic::log_full_errno_field!(
                LOG_DEBUG,
                error,
                "Detected that specified DNS server is our own extra listener, switching DNS servers."
            );

            dns_scope_next_dns_server(m, &t.scope, t.server.get().as_ref());

            let next = dns_scope_get_dns_server(m, &t.scope);
            if !same(next.as_ref(), t.server.get().as_ref()) {
                return dns_transaction_go(m, t);
            }
            sd_basic::log_full_errno_field!(
                LOG_DEBUG,
                error,
                "Still pointing to extra listener after switching DNS servers, refusing operation."
            );
            DnsTransactionState::StubLoop
        }
        Errno::ELOOP => return Err(error),
        Errno::ESRCH => DnsTransactionState::NoServers,
        // The server does not do DNSSEC, and we asked for its records.
        Errno::EOPNOTSUPP => DnsTransactionState::RrTypeUnsupported,
        // The owner of an address does not do LLMNR, so it has no name there.
        _ if protocol == DnsProtocol::Llmnr && errno_is_disconnect(error) => {
            DnsTransactionState::NotFound
        }
        _ if protocol != DnsProtocol::Dns => return Err(error),
        _ => {
            dns_scope_next_dns_server(m, &t.scope, t.server.get().as_ref());
            return dns_transaction_go(m, t);
        }
    };
    dns_transaction_complete(m, t, state);
    Ok(false)
}

fn dns_transaction_find_cyclic(t: &Rc<DnsTransaction>, aux: &Rc<DnsTransaction>) -> bool {
    Rc::ptr_eq(t, aux)
        || aux
            .dnssec_transactions
            .to_vec()
            .iter()
            .any(|n| dns_transaction_find_cyclic(t, n))
}

/// Finds or makes a transaction for `key` that `t` waits for. `ELOOP` if the former already waits for the latter.
fn dns_transaction_add_dnssec_transaction(
    m: &mut Manager,
    t: &Rc<DnsTransaction>,
    key: &Rc<DnsResourceKey>,
) -> Result<Rc<DnsTransaction>> {
    let aux = match dns_scope_find_transaction(&t.scope, key, t.query_flags) {
        None => dns_transaction_new(m, &t.scope, Some(key), None, t.query_flags)?,
        Some(aux) if t.dnssec_transactions.contains(&aux) => return Ok(aux),
        Some(aux) => {
            if dns_transaction_find_cyclic(t, &aux) {
                log_debug!(
                    "Potential cyclic dependency, refusing to add transaction {} ({}) as dependency for {} ({}).",
                    aux.id.get(),
                    dns_resource_key_to_string(&dns_transaction_key(t)),
                    t.id.get(),
                    dns_resource_key_to_string(&dns_transaction_key(&aux))
                );
                dns_transaction_gc(m, &aux);
                return Err(Errno::ELOOP);
            }
            aux
        }
    };

    t.dnssec_transactions.insert(&aux);
    aux.notify_transactions.insert(t);
    Ok(aux)
}

/// Returns whether there is a transaction for it, and no other way to get it.
fn dns_transaction_request_dnssec_rr(
    m: &mut Manager,
    t: &Rc<DnsTransaction>,
    key: &Rc<DnsResourceKey>,
) -> Result<bool> {
    if let Some(a) = dns_trust_anchor_lookup_positive(&m.trust_anchor, key)? {
        dns_answer_extend(&mut t.validated_keys.borrow_mut(), &a)?;
        return Ok(false);
    }

    let aux = match dns_transaction_add_dnssec_transaction(m, t, key) {
        Err(Errno::ELOOP) => return Ok(false),
        r => r?,
    };
    if aux.state.get() == DnsTransactionState::Null {
        dns_transaction_go(m, &aux)?;
    }
    Ok(true)
}

/// Whether the configuration says that the domain is not signed, for everything or for the link.
fn dns_transaction_negative_trust_anchor_lookup(
    m: &Manager,
    t: &DnsTransaction,
    name: &str,
) -> Result<bool> {
    Ok(dns_trust_anchor_lookup_negative(&m.trust_anchor, name)?
        || t.scope
            .link
            .as_ref()
            .is_some_and(|l| link_negative_trust_anchor_lookup(l, name)))
}

/// Whether the answer is negative and should be proven by NSEC or NSEC3.
fn dns_transaction_has_negative_answer(m: &Manager, t: &DnsTransaction) -> Result<bool> {
    if dns_transaction_has_positive_answer(t)?.is_some() {
        return Ok(false);
    }
    dns_transaction_negative_trust_anchor_lookup(m, t, dns_transaction_key(t).name()).map(|b| !b)
}

/// Whether the record answers the question, directly or by a CNAME or DNAME.
fn dns_transaction_is_primary_response(t: &DnsTransaction, rr: &DnsResourceRecord) -> Result<bool> {
    let key = dns_transaction_key(t);
    Ok(dns_resource_key_match_rr(&key, rr, None)?
        || dns_resource_key_match_cname_or_dname(&key, &rr.key, None)?)
}

/// Whether the reply can have what it takes to validate it, by what we know about the server now.
fn dns_transaction_dnssec_supported(m: &Manager, t: &DnsTransaction) -> bool {
    if t.scope.protocol != DnsProtocol::Dns {
        return false;
    }

    // Without a server the answer came from somewhere else. The same if it came from the cache at a later attempt, when there still is
    // the server of the one before.
    let Some(server) = t.server.get() else {
        return true;
    };
    if t.answer_source.get() != Some(DnsTransactionSource::Network) {
        return true;
    }

    // Without DO there are no signatures, whatever the server can do. In strict mode this is left to the validation, which knows what
    // has to be signed. A packet that we pass on goes out as the client made it, with or without DO. `sent` does not tell, since
    // we never extract that.
    let asked = match &t.bypass {
        Some(bypass) => dns_packet_do(bypass),
        None => t
            .current_feature_level
            .get()
            .is_some_and(DnsServerFeatureLevel::is_dnssec),
    };
    (asked || t.scope.dnssec_mode.get() == DnssecMode::Yes)
        && dns_server_dnssec_supported(m, &server)
}

fn dns_transaction_dnssec_supported_full(m: &Manager, t: &DnsTransaction) -> bool {
    dns_transaction_dnssec_supported(m, t)
        && t.dnssec_transactions
            .to_vec()
            .iter()
            .all(|dt| dns_transaction_dnssec_supported(m, dt))
}

/// Gets everything that is needed to verify the signatures of an answer, or to prove that it rightly has none:
///
/// - for RRSIG the matching DNSKEY
/// - for DNSKEY the matching DS
/// - for SOA and NS without signature the matching DS
/// - for CNAME, DNAME and DS without signature the DS of the parent
/// - for other records without signature the matching DS
/// - if there is no record that matches, and no NSEC or NSEC3, the DS, or the one of the parent if that was the question
///
/// Returns whether there are transactions to wait for.
pub fn dns_transaction_request_dnssec_keys(
    m: &mut Manager,
    t: &Rc<DnsTransaction>,
) -> Result<bool> {
    if t.has_flag(SD_RESOLVED_NO_VALIDATE) || t.scope.dnssec_mode.get() == DnssecMode::No {
        return Ok(false);
    }
    // Only what came from the network has to be validated.
    if t.answer_source.get() != Some(DnsTransactionSource::Network)
        || !dns_transaction_dnssec_supported(m, t)
    {
        return Ok(false);
    }

    // Whether we asked for something that can prove an insecure delegation.
    let mut chased_insecure = false;

    let answer = t.answer.borrow().clone();
    for item in &answer {
        dns_transaction_request_dnssec_keys_for(m, t, &answer, &item.rr, &mut chased_insecure)?;
    }

    // Now for what we did not get.
    if dns_transaction_has_negative_answer(m, t)? {
        let key = dns_transaction_key(t);
        let was_signed = dns_answer_contains_nsec_or_nsec3(&t.answer.borrow());

        // There may be a zone cut right here. SOA and NS could start at the parent, but there are servers that return NXDOMAIN for
        // names which have others below. If this is about DS, go up until there is a zone or a DS.
        let mut name = key.name();
        let wanted = !chased_insecure
            && !was_signed
            && (key.type_ != DNS_TYPE_DS || dns_name_parent(&mut name) == Ok(true));

        if wanted {
            log_debug!(
                "Requesting DS ({} {name}) to validate transaction {} ({} empty response).",
                glyph(Glyph::ArrowRight),
                t.id.get(),
                key.name()
            );
            let ds = dns_resource_key_new(key.class, DNS_TYPE_DS, name);
            dns_transaction_request_dnssec_rr(m, t, &ds)?;
        }
    }

    Ok(dns_transaction_dnssec_is_live(t))
}

/// For one record of the answer. Many are of no interest, because they are not about what we asked: if we looked for the keys of these
/// as well there would be more traffic than necessary, and transactions could wait for each other in a circle.
fn dns_transaction_request_dnssec_keys_for(
    m: &mut Manager,
    t: &Rc<DnsTransaction>,
    answer: &DnsAnswer,
    rr: &DnsResourceRecord,
    chased_insecure: &mut bool,
) -> Result {
    let key = dns_transaction_key(t);
    let (id, name, class) = (t.id.get(), rr.key.name(), rr.key.class);

    if dns_type_is_pseudo(rr.key.type_) || dns_transaction_negative_trust_anchor_lookup(m, t, name)?
    {
        return Ok(());
    }

    match rr.key.type_ {
        DNS_TYPE_RRSIG => {
            let rrsig = rr.rrsig().ok_or(Errno::EINVAL)?;

            // The key that the zone signs its keys with is part of these.
            if rrsig.type_covered == DNS_TYPE_DNSKEY && dns_name_equal(&rrsig.signer, name)? {
                return Ok(());
            }

            // The signer has to be a parent of what we asked for.
            if !dns_name_endswith(key.name(), &rrsig.signer)? {
                return Ok(());
            }

            log_debug!(
                "Requesting DNSKEY to validate transaction {id} ({name}, RRSIG with key tag: {}).",
                rrsig.key_tag
            );
            let dnskey = dns_resource_key_new(class, DNS_TYPE_DNSKEY, rrsig.signer.as_str());
            if dns_transaction_request_dnssec_rr(m, t, &dnskey)? {
                // We are going to need this one next, so do not wait for it later.
                let ds = dns_resource_key_new(class, DNS_TYPE_DS, dnskey.name());
                dns_transaction_request_dnssec_rr(m, t, &ds)?;
            }
        }

        DNS_TYPE_DNSKEY => {
            if !dns_name_endswith(key.name(), name)? {
                return Ok(());
            }

            log_debug!(
                "Requesting DS to validate transaction {id} ({name}, DNSKEY with key tag: {}).",
                dnssec_keytag(rr, false)
            );
            let ds = dns_resource_key_new(class, DNS_TYPE_DS, name);
            dns_transaction_request_dnssec_rr(m, t, &ds)?;
        }

        DNS_TYPE_SOA | DNS_TYPE_NS => {
            // This is where a zone begins, and whether there is a DS tells if it is signed.
            if !dns_resource_key_match_rr(&key, rr, None)? {
                // It may still be a negative reply, where the TTL of SOA tells how long to remember that. Then it has to be validated,
                // provided that it is about a parent.
                if dns_answer_match_key(answer, &key)?.is_some()
                    || !dns_name_endswith(key.name(), name)?
                {
                    return Ok(());
                }

                // This is the DS that we asked for.
                if dns_name_equal(key.name(), name)? && key.type_ == DNS_TYPE_DS {
                    return Ok(());
                }
            }

            if dnssec_has_rrsig(answer, &rr.key)? {
                return Ok(());
            }

            *chased_insecure = true;
            log_debug!(
                "Requesting DS to validate transaction {id} ({name}, unsigned SOA/NS RRset)."
            );
            let ds = dns_resource_key_new(class, DNS_TYPE_DS, name);
            dns_transaction_request_dnssec_rr(m, t, &ds)?;
        }

        DNS_TYPE_DS | DNS_TYPE_CNAME | DNS_TYPE_DNAME => {
            // These never are where a zone begins, or in the case of DS are signed by the parent.
            if !dns_transaction_is_primary_response(t, rr)?
                || dnssec_has_rrsig(answer, &rr.key)?
                || dns_answer_has_dname_for_cname(answer, rr)?
            {
                return Ok(());
            }

            let mut parent = name;
            if !dns_name_parent(&mut parent)? {
                return Ok(());
            }

            log_debug!(
                "Requesting parent DS to validate transaction {id} ({name}, unsigned CNAME/DNAME/DS RRset)."
            );
            let ds = dns_resource_key_new(class, DNS_TYPE_DS, parent);
            dns_transaction_request_dnssec_rr(m, t, &ds)?;

            if t.scope.dnssec_mode.get() == DnssecMode::AllowDowngrade && dns_name_is_root(parent) {
                // This one is signed for sure. If it is not, the server does not do DNSSEC.
                log_debug!("Requesting root zone SOA to probe dnssec support.");
                let soa = dns_resource_key_new(class, DNS_TYPE_SOA, parent);
                dns_transaction_request_dnssec_rr(m, t, &soa)?;
            }
        }

        _ => {
            if !dns_transaction_is_primary_response(t, rr)? || dnssec_has_rrsig(answer, &rr.key)? {
                return Ok(());
            }

            log_debug!(
                "Requesting DS to validate transaction {id} ({name}, unsigned non-SOA/NS RRset <{}>).",
                dns_resource_record_to_string(rr)
            );
            let ds = dns_resource_key_new(class, DNS_TYPE_DS, name);
            dns_transaction_request_dnssec_rr(m, t, &ds)?;
        }
    }
    Ok(())
}

/// What is looked up, also for those with a bypass packet.
///
/// # Panics
/// If the packet has no question. `dns_query_new()` does not take such packets.
#[expect(
    clippy::expect_used,
    reason = "C relies on this as well: packets to be passed on have exactly one question"
)]
pub fn dns_transaction_key(t: &DnsTransaction) -> Rc<DnsResourceKey> {
    if let Some(key) = &t.key {
        return key.clone();
    }
    t.bypass
        .as_ref()
        .and_then(|p| dns_question_first_key(&p.question()).cloned())
        .expect("a transaction has a key or a packet with a question")
}

/// An auxiliary transaction is complete.
pub fn dns_transaction_notify(
    m: &mut Manager,
    t: &Rc<DnsTransaction>,
    _source: &Rc<DnsTransaction>,
) {
    // As long as it is `Pending`, more of them are being added.
    if t.state.get() == DnsTransactionState::Validating {
        dns_transaction_process_dnssec(m, t);
    }
}

/// Adds all DNSKEY of the answer to the validated keys that a validated DS vouches for.
fn dns_transaction_validate_dnskey_by_ds(t: &DnsTransaction) -> Result {
    for item in &t.answer.borrow().clone() {
        let mut validated = t.validated_keys.borrow_mut();
        let (flags, rrsig) = match dnssec_verify_dnskey_by_ds_search(&item.rr, &validated) {
            Ok(false) => continue,
            Ok(true) => (
                item.flags | DnsAnswerFlags::AUTHENTICATED,
                item.rrsig.as_ref(),
            ),
            // We do not know the algorithm of the DS, so that this is as good as unsigned.
            Err(Errno::EOPNOTSUPP) => (item.flags, None),
            Err(e) => return Err(e),
        };
        dns_answer_add(&mut validated, &item.rr, item.ifindex, flags, rrsig)?;
    }
    Ok(())
}

/// Whether the auxiliary lookup of a DS shows that what is below has to be signed: there is one, and it is authenticated.
fn dns_transaction_ds_requires_signature(dt: &DnsTransaction) -> Result<bool> {
    if !dt.is_authenticated() {
        return Ok(false);
    }
    dns_answer_match_key(&dt.answer.borrow(), &dns_transaction_key(dt)).map(|f| f.is_some())
}

/// The first auxiliary lookup of a DS for `name` or a parent of it.
fn dns_transaction_find_ds(
    t: &DnsTransaction,
    class: u16,
    name: &str,
) -> Result<Option<Rc<DnsTransaction>>> {
    for dt in t.dnssec_transactions.to_vec() {
        let key = dns_transaction_key(&dt);
        if key.class == class && key.type_ == DNS_TYPE_DS && dns_name_endswith(name, key.name())? {
            return Ok(Some(dt));
        }
    }
    Ok(None)
}

/// Whether there has to be a signature for a record of a positive answer. If nothing proves the contrary there has to be one.
fn dns_transaction_requires_rrsig(
    m: &Manager,
    t: &DnsTransaction,
    rr: &DnsResourceRecord,
) -> Result<bool> {
    if t.scope.dnssec_mode.get() == DnssecMode::No {
        return Ok(false);
    }

    if dns_type_is_pseudo(rr.key.type_) {
        return Err(Errno::EINVAL);
    }

    if dns_transaction_negative_trust_anchor_lookup(m, t, rr.key.name())? {
        return Ok(false);
    }

    let class = rr.key.class;
    let mut name = rr.key.name();
    match rr.key.type_ {
        DNS_TYPE_RRSIG => return Ok(false),

        // Never where a zone begins, or signed by the parent: so it is the DS of that which matters.
        DNS_TYPE_DS | DNS_TYPE_CNAME | DNS_TYPE_DNAME => {
            let any = t.dnssec_transactions.to_vec().iter().any(|dt| {
                let key = dns_transaction_key(dt);
                key.class == class && key.type_ == DNS_TYPE_DS
            });
            if any && !dns_name_parent(&mut name)? {
                if rr.key.type_ == DNS_TYPE_DS {
                    return Ok(true);
                }
                log_debug_errno!(
                    Errno::EBADMSG,
                    "Transaction {} claims CNAME/DNAME at root. Refusing.",
                    t.id.get()
                );
                return Err(Errno::EBADMSG);
            }
        }

        _ => (),
    }

    match dns_transaction_find_ds(t, class, name)? {
        Some(dt) => dns_transaction_ds_requires_signature(&dt),
        None => Ok(true),
    }
}

/// Some routers serve a zone of their own below a top level domain that does not exist, e.g. "fritz.box". If downgrades are allowed, such
/// zones do not have to be signed. This does not work if the zone is the top level domain itself, since then the router answers all
/// questions about it.
fn dns_transaction_in_private_tld(t: &DnsTransaction, key: &DnsResourceKey) -> Result<bool> {
    if t.scope.dnssec_mode.get() != DnssecMode::AllowDowngrade {
        return Ok(false);
    }

    let mut tld = key.name();
    if !dns_name_parent(&mut tld)? || !dns_name_is_single_label(tld) {
        return Ok(false);
    }

    for dt in t.dnssec_transactions.to_vec() {
        let dt_key = dns_transaction_key(&dt);
        if dt_key.class == key.class && dns_name_equal(dt_key.name(), tld)? {
            return Ok(dt.answer_rcode.get() == DNS_RCODE_NXDOMAIN);
        }
    }
    Ok(false)
}

/// Whether a negative answer has to be proven by NSEC or NSEC3. If in doubt it has to be.
fn dns_transaction_requires_nsec(m: &Manager, t: &DnsTransaction) -> Result<bool> {
    if t.scope.dnssec_mode.get() == DnssecMode::No {
        return Ok(false);
    }

    let key = dns_transaction_key(t);
    if dns_type_is_pseudo(key.type_) {
        return Err(Errno::EINVAL);
    }

    if dns_transaction_negative_trust_anchor_lookup(m, t, key.name())? {
        return Ok(false);
    }

    if dns_transaction_in_private_tld(t, &key)? {
        log_info!(
            "Detected a negative query {} in a private DNS zone, permitting unsigned response.",
            dns_resource_key_to_string(&key)
        );
        return Ok(false);
    }

    match dns_transaction_find_ds(t, key.class, key.name())? {
        Some(dt) => dns_transaction_ds_requires_signature(&dt),
        None => Ok(true),
    }
}

/// Whether one of the keys that signed a record is authenticated, i.e. has a DS. `ENXIO` if we know none of the keys.
fn dns_transaction_dnskey_authenticated(
    m: &Manager,
    t: &DnsTransaction,
    rr: &DnsResourceRecord,
) -> Result<bool> {
    if dns_transaction_negative_trust_anchor_lookup(m, t, rr.key.name())? {
        return Ok(false);
    }

    let mut found = false;
    for item in &t.answer.borrow().clone() {
        if !dnssec_key_match_rrsig(&rr.key, &item.rr)? {
            continue;
        }
        let Some(rrsig) = item.rr.rrsig() else {
            continue;
        };

        for dt in t.dnssec_transactions.to_vec() {
            let key = dns_transaction_key(&dt);
            if key.class != rr.key.class
                || !matches!(key.type_, DNS_TYPE_DNSKEY | DNS_TYPE_DS)
                || !dns_name_equal(key.name(), &rrsig.signer)?
            {
                continue;
            }

            if key.type_ == DNS_TYPE_DS {
                return dns_transaction_ds_requires_signature(&dt);
            }

            if dt.is_authenticated() {
                return Ok(true);
            }
            found = true;
        }
    }

    if found { Ok(false) } else { Err(Errno::ENXIO) }
}

/// The root zone is signed. If it seems not to be, something is wrong with the server.
fn dns_transaction_known_signed(rr: &DnsResourceRecord) -> bool {
    rr.key.class == DNS_CLASS_IN && dns_name_is_root(rr.key.name())
}

/// Tells about keys of our trust anchor that are revoked. It does not matter who says so, as long as the key itself signed that.
fn dns_transaction_check_revoked_trust_anchors(m: &mut Manager, t: &DnsTransaction) -> Result {
    let answer = t.answer.borrow().clone();
    for item in &answer {
        dns_trust_anchor_check_revoked(&mut m.trust_anchor, &item.rr, &answer)?;
    }
    Ok(())
}

fn dns_transaction_invalidate_revoked_keys(m: &Manager, t: &DnsTransaction) -> Result {
    let mut validated = t.validated_keys.borrow_mut();
    for item in &validated.clone() {
        if dns_trust_anchor_is_revoked(&m.trust_anchor, &item.rr)? {
            dns_answer_remove_by_rr(&mut validated, &item.rr)?;
        }
    }
    Ok(())
}

/// Takes over what the auxiliary transactions validated.
fn dns_transaction_copy_validated(t: &DnsTransaction) -> Result {
    let mut validated = t.validated_keys.borrow_mut();
    for dt in t.dnssec_transactions.to_vec() {
        if dt.state.get().is_live() {
            continue;
        }

        // Some of these are not authenticated, but still tell if a domain is signed only by algorithms that we do not know.
        dns_answer_extend(&mut validated, &dt.validated_keys.borrow())?;

        if dt.is_authenticated() {
            dns_answer_extend(&mut validated, &dt.answer.borrow())?;
        }
    }
    Ok(())
}

/// Moves records from the answer to the validated ones, and reports what we think of them.
fn dns_transaction_move_validated(
    m: &mut Manager,
    t: &DnsTransaction,
    validated: &mut DnsAnswer,
    key: &DnsResourceKey,
    rrsig: Option<&Rc<DnsResourceRecord>>,
    authenticated: bool,
) -> Result<Validation> {
    let (flags, verdict) = if authenticated {
        (
            DnsAnswerFlags::AUTHENTICATED | DnsAnswerFlags::CACHEABLE,
            DnssecVerdict::Secure,
        )
    } else {
        (DnsAnswerFlags::empty(), DnssecVerdict::Insecure)
    };
    dns_answer_move_by_key(validated, &mut t.answer.borrow_mut(), key, flags, rrsig)?;
    manager_dnssec_verdict(m, verdict, key);
    Ok(Validation::Restart)
}

/// The keys of the answer are validated, or not worse than others in the case that the algorithm is unknown.
fn dns_transaction_add_validated_dnskey(
    m: &Manager,
    t: &DnsTransaction,
    key: &DnsResourceKey,
    flags: DnsAnswerFlags,
    rrsig: Option<&Rc<DnsResourceRecord>>,
) -> Result {
    dns_answer_copy_by_key(
        &mut t.validated_keys.borrow_mut(),
        &t.answer.borrow(),
        key,
        flags,
        rrsig,
    )?;
    // Some of them may be revoked.
    dns_transaction_invalidate_revoked_keys(m, t)
}

/// Goes over the answer until there is something that can be taken out of it.
fn dnssec_validate_records(
    m: &mut Manager,
    t: &Rc<DnsTransaction>,
    phase: Phase,
    have_nsec: &mut bool,
    nvalidations: &mut u32,
    validated: &mut DnsAnswer,
) -> Result<Validation> {
    let answer = t.answer.borrow().clone();
    for item in &answer {
        let rr = &item.rr;
        let wanted = match rr.key.type_ {
            DNS_TYPE_RRSIG => false,
            DNS_TYPE_DNSKEY => phase != Phase::Nsec,
            DNS_TYPE_NSEC | DNS_TYPE_NSEC3 => {
                *have_nsec = true;
                phase != Phase::Dnskey
            }
            _ => phase == Phase::All,
        };
        if !wanted {
            continue;
        }

        let search = {
            let keys = t.validated_keys.borrow();
            dnssec_verify_rrset_search(&answer, &rr.key, &keys, USEC_INFINITY)?
        };
        *nvalidations += search.n_validations;
        let (mut result, rrsig) = (search.result, search.rrsig.as_ref());

        log_debug!("Looking at {}: {result}", dns_resource_record_to_string(rr));

        if result == DnssecResult::Validated {
            if rr.key.type_ == DNS_TYPE_DNSKEY {
                let flags = DnsAnswerFlags::AUTHENTICATED;
                dns_transaction_add_validated_dnskey(m, t, &rr.key, flags, rrsig)?;
            }
            return dns_transaction_move_validated(m, t, validated, &rr.key, rrsig, true);
        }

        // There may be more keys to come, and what it takes to validate wildcards.
        if phase != Phase::All {
            continue;
        }

        if result == DnssecResult::ValidatedWildcard {
            // NSEC or NSEC3 has to prove that there is no such name apart from the wildcard.
            let rrsig = rrsig.ok_or(Errno::EINVAL)?;
            let source = dns_resource_record_source(rrsig)?;
            let signer = &rrsig.rrsig().ok_or(Errno::EINVAL)?.signer;

            // C takes an error for a proof that is not authenticated.
            match dnssec_test_positive_wildcard(validated, rr.key.name(), source, signer) {
                Ok((false, _)) => result = DnssecResult::Invalid,
                r => {
                    let authenticated = r.is_ok_and(|(_, authenticated)| authenticated);
                    let rrsig = Some(rrsig);
                    return dns_transaction_move_validated(
                        m,
                        t,
                        validated,
                        &rr.key,
                        rrsig,
                        authenticated,
                    );
                }
            }
        }

        if result == DnssecResult::NoSignature {
            // That can be all right, but proves nothing about the data.
            if !dns_transaction_requires_rrsig(m, t, rr)? {
                return dns_transaction_move_validated(m, t, validated, &rr.key, None, false);
            }

            if dns_transaction_known_signed(rr) {
                if let Some((server, level)) = t.server_and_level() {
                    dns_server_packet_rrsig_missing(m, &server, level);
                }

                if t.scope.dnssec_mode.get() == DnssecMode::AllowDowngrade {
                    return dns_transaction_move_validated(m, t, validated, &rr.key, None, false);
                }

                t.answer_dnssec_result
                    .set(Some(DnssecResult::IncompatibleServer));
                return Ok(Validation::Failed);
            }

            if dns_transaction_in_private_tld(t, &rr.key)? {
                log_info!(
                    "Detected RRset {} is in a private DNS zone, permitting unsigned RRs.",
                    dns_resource_key_to_string(&rr.key)
                );
                return dns_transaction_move_validated(m, t, validated, &rr.key, None, false);
            }
        }

        // RFC 6840 Section 5.2: this is as good as unsigned.
        if result == DnssecResult::UnsupportedAlgorithm {
            if rr.key.type_ == DNS_TYPE_DNSKEY {
                // There may be nothing better, so keep it, but not as authenticated.
                let flags = DnsAnswerFlags::empty();
                dns_transaction_add_validated_dnskey(m, t, &rr.key, flags, None)?;
            }
            return dns_transaction_move_validated(m, t, validated, &rr.key, None, false);
        }

        if matches!(
            result,
            DnssecResult::MissingKey | DnssecResult::SignatureExpired
        ) {
            match dns_transaction_dnskey_authenticated(m, t, rr) {
                // There is no DS for the key, so the signature means nothing.
                Ok(false) => {
                    return dns_transaction_move_validated(m, t, validated, &rr.key, None, false);
                }
                Ok(true) | Err(Errno::ENXIO) => (),
                Err(e) => return Err(e),
            }
        }

        // A CNAME needs no signature of its own if there is a DNAME that it is made from.
        if dns_transaction_is_primary_response(t, rr)?
            && !dns_answer_has_dname_for_cname(&answer, rr)?
            && !dns_answer_has_dname_for_cname(validated, rr)?
        {
            let verdict = match result {
                DnssecResult::Invalid
                | DnssecResult::SignatureExpired
                | DnssecResult::NoSignature => DnssecVerdict::Bogus,
                // There is no key, or there were too many signatures.
                _ => DnssecVerdict::Indeterminate,
            };
            manager_dnssec_verdict(m, verdict, &rr.key);

            // This is what we asked for, so that it is of no use without it.
            t.answer_dnssec_result.set(Some(result));
            return Ok(Validation::Failed);
        }

        // It is something additional, which nobody misses.
        dns_answer_remove_by_key(&mut t.answer.borrow_mut(), &rr.key)?;
        return Ok(Validation::Restart);
    }

    Ok(Validation::Done)
}

/// To be called once all auxiliary transactions are complete: checks the signatures, and leaves only what is fine in the answer. The
/// result is in `answer_dnssec_result`. Returns false if there was nothing to do, or if it failed early.
pub fn dns_transaction_validate_dnssec(m: &mut Manager, t: &Rc<DnsTransaction>) -> Result<bool> {
    if t.has_flag(SD_RESOLVED_NO_VALIDATE) || t.scope.dnssec_mode.get() == DnssecMode::No {
        return Ok(false);
    }

    if t.answer_dnssec_result.get().is_some() {
        return Ok(false);
    }

    match t.answer_source.get() {
        Some(DnsTransactionSource::Network) => (),
        // These are our own.
        Some(DnsTransactionSource::Zone | DnsTransactionSource::TrustAnchor) => {
            t.answer_dnssec_result.set(Some(DnssecResult::Validated));
            t.set_answer_flag(SD_RESOLVED_AUTHENTICATED, true);
            return Ok(false);
        }
        // This was validated before.
        Some(DnsTransactionSource::Cache) | None => return Ok(false),
    }

    let id = t.id.get();
    if !dns_transaction_dnssec_supported_full(m, t) {
        t.answer_dnssec_result
            .set(Some(DnssecResult::IncompatibleServer));
        log_debug!(
            "Not validating response for {id}, the server does not support DNSSEC, or the query or an auxiliary one was sent without DO."
        );
        return Ok(false);
    }

    let key = dns_transaction_key(t);
    let key_str = dns_resource_key_to_string(&key);
    log_debug!("Validating response from transaction {id} ({key_str}).");

    dns_transaction_check_revoked_trust_anchors(m, t)?;

    // Collect the keys, first those that others validated, then those of the answer.
    dns_transaction_copy_validated(t)?;
    dns_transaction_validate_dnskey_by_ds(t)?;
    dns_transaction_invalidate_revoked_keys(m, t)?;

    let mut validated = DnsAnswer::default();
    let r = dns_transaction_validate_all(m, t, &mut validated);
    t.answer.replace(validated);
    if !r? {
        return Ok(false);
    }

    // What is left is fine. But is it an answer to the question?
    match dns_transaction_has_positive_answer(t) {
        Ok(Some(flags)) => {
            if flags.contains(DnsAnswerFlags::AUTHENTICATED) {
                t.answer_dnssec_result.set(Some(DnssecResult::Validated));
                t.answer_rcode.set(DNS_RCODE_SUCCESS);
                t.set_answer_flag(SD_RESOLVED_AUTHENTICATED, true);
            } else {
                t.answer_dnssec_result.set(Some(DnssecResult::Unsigned));
                t.set_answer_flag(SD_RESOLVED_AUTHENTICATED, false);
            }
        }
        Ok(None) => dns_transaction_validate_negative(m, t, &key, &key_str)?,
        Err(_) => (),
    }

    Ok(true)
}

/// Returns false if the validation failed, which `answer_dnssec_result` tells about.
fn dns_transaction_validate_all(
    m: &mut Manager,
    t: &Rc<DnsTransaction>,
    validated: &mut DnsAnswer,
) -> Result<bool> {
    let mut phase = Phase::Dnskey;
    let mut nvalidations = 0;
    loop {
        let mut have_nsec = false;
        let r = dnssec_validate_records(m, t, phase, &mut have_nsec, &mut nvalidations, validated)?;
        if matches!(r, Validation::Failed) {
            return Ok(false);
        }

        // Nobody has a good reason for this many.
        if nvalidations > DNSSEC_VALIDATION_MAX {
            t.answer_dnssec_result
                .set(Some(DnssecResult::TooManyValidations));
            return Ok(false);
        }

        if matches!(r, Validation::Restart) {
            continue;
        }

        phase = match phase {
            Phase::Dnskey if have_nsec => Phase::Nsec,
            Phase::Dnskey | Phase::Nsec => Phase::All,
            Phase::All => return Ok(true),
        };
    }
}

/// Whether NSEC or NSEC3 prove that there is no answer.
fn dns_transaction_validate_negative(
    m: &mut Manager,
    t: &DnsTransaction,
    key: &DnsResourceKey,
    key_str: &str,
) -> Result {
    let id = t.id.get();
    let (nr, authenticated, ttl) = dnssec_nsec_test(&t.answer.borrow(), key)?;
    t.answer_nsec_ttl.set(ttl);
    let proven = if authenticated {
        DnssecVerdict::Secure
    } else {
        DnssecVerdict::Insecure
    };

    let (result, verdict) = match nr {
        DnssecNsecResult::Nxdomain => {
            log_debug!("Proved NXDOMAIN via NSEC/NSEC3 for transaction {id} ({key_str})");
            t.answer_rcode.set(DNS_RCODE_NXDOMAIN);
            t.set_answer_flag(SD_RESOLVED_AUTHENTICATED, authenticated);
            (DnssecResult::Validated, proven)
        }

        DnssecNsecResult::Nodata => {
            log_debug!("Proved NODATA via NSEC/NSEC3 for transaction {id} ({key_str})");
            t.answer_rcode.set(DNS_RCODE_SUCCESS);
            t.set_answer_flag(SD_RESOLVED_AUTHENTICATED, authenticated);
            (DnssecResult::Validated, proven)
        }

        DnssecNsecResult::Optout => {
            log_debug!("Data is NSEC3 opt-out via NSEC/NSEC3 for transaction {id} ({key_str})");
            t.set_answer_flag(SD_RESOLVED_AUTHENTICATED, false);
            (DnssecResult::Unsigned, DnssecVerdict::Insecure)
        }

        DnssecNsecResult::NoRr => {
            if dns_transaction_requires_nsec(m, t)? {
                (DnssecResult::NoSignature, DnssecVerdict::Bogus)
            } else {
                t.set_answer_flag(SD_RESOLVED_AUTHENTICATED, false);
                (DnssecResult::Unsigned, DnssecVerdict::Insecure)
            }
        }

        DnssecNsecResult::UnsupportedAlgorithm => (
            DnssecResult::UnsupportedAlgorithm,
            DnssecVerdict::Indeterminate,
        ),

        // There has to be something, but it was not in the reply.
        DnssecNsecResult::Found | DnssecNsecResult::Cname => {
            (DnssecResult::NsecMismatch, DnssecVerdict::Bogus)
        }
    };

    t.answer_dnssec_result.set(Some(result));
    manager_dnssec_verdict(m, verdict, key);
    Ok(())
}

pub fn dns_transaction_source_to_query_flags(s: Option<DnsTransactionSource>) -> u64 {
    match s {
        Some(DnsTransactionSource::Network) => SD_RESOLVED_FROM_NETWORK,
        Some(DnsTransactionSource::Cache) => SD_RESOLVED_FROM_CACHE,
        Some(DnsTransactionSource::Zone) => SD_RESOLVED_FROM_ZONE,
        Some(DnsTransactionSource::TrustAnchor) => SD_RESOLVED_FROM_TRUST_ANCHOR,
        None => 0,
    }
}

#[cfg(test)]
#[path = "tests/dns_transaction.rs"]
mod tests;
