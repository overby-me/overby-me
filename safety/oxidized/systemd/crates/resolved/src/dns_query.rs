//! A query is what a client asks for. It has a candidate for each scope that may know it, which have a transaction for each key
//! and search domain.

use std::collections::HashMap;

use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::in_addr_util::in_addr_to_string;
use sd_basic::string_util::strna;
use sd_dns::dns_answer::dns_answer_extend;
use sd_dns::dns_domain::dns_name_dot_suffixed;
use sd_dns::dns_packet::{
    DNS_EDE_RCODE_INVALID, DNS_RCODE_NXDOMAIN, DNS_RCODE_SUCCESS, sd_resolved_flags_make,
};
use sd_dns::dns_question::*;
use sd_dns::dns_rr::{dns_resource_key_match_rr, dns_resource_key_new_append_suffix};
use sd_dns::dns_type::{DNS_TYPE_A, DNS_TYPE_AAAA, DNS_TYPE_TXT};
use sd_dns::resolved_def::*;
use sd_event::Enabled;

use crate::dns_browse_services::{
    DnsServiceBrowser, DnssdDiscoveredService, dns_service_browser_unref,
    dnssd_discovered_service_unref,
};
use crate::dns_scope::{
    DnsScopeMatch, dns_scope_find_transaction, dns_scope_get_search_domains, dns_scope_good_domain,
    dns_scope_good_key, dns_scope_name_wants_search_domain,
};
use crate::dns_stream::dns_stream_unref;
use crate::dns_stub::{DnsStubListenerExtra, StubPacket};
use crate::dns_synthesize::{
    dns_synthesize_answer, dns_synthesize_family, dns_synthesize_protocol,
};
use crate::dns_transaction::{
    dns_transaction_gc, dns_transaction_go, dns_transaction_new,
    dns_transaction_source_to_query_flags,
};
use crate::etc_hosts::manager_etc_hosts_lookup;
use crate::hook::{HookQuery, hook_query_free, manager_hook_query};
use crate::manager::manager_monitor_send;
use crate::prelude::*;
use crate::static_records::manager_static_records_lookup;
use crate::timeouts::CANDIDATE_EXPEDITED_TIMEOUT_USEC;

pub struct DnsQueryCandidate {
    /// Whoever keeps a candidate calls [`dns_query_candidate_ref`] and [`dns_query_candidate_unref`], as in C. Other clones of the
    /// `Rc` do not count.
    pub n_ref: Cell<u32>,
    pub error_code: Cell<Option<Errno>>,
    pub generation: Cell<u64>,

    /// Gone once the candidate is unlinked.
    pub query: Ptr<DnsQuery>,
    pub scope: Ptr<DnsScope>,

    pub search_domain: Ptr<DnsSearchDomain>,

    pub transactions: PtrSet<DnsTransaction>,
    pub timeout_event_source: Cell<Option<SourceId>>,
}

/// Called when a query is complete, and responsible for `dns_query_free()`.
pub type DnsQueryComplete = fn(&mut Manager, &Rc<DnsQuery>);

pub struct DnsQuery {
    /// The question for classic DNS, in IDNA, and the one for LLMNR and mDNS, in UTF-8. The names of services are UTF-8 in either.
    /// All keys have the same name: this is for A with AAAA, or TXT with SRV.
    pub question_idna: RefCell<DnsQuestion>,
    pub question_utf8: RefCell<DnsQuestion>,

    /// If this is there, the packet is passed on as it is, and there are no questions.
    pub question_bypass: Ptr<DnsPacket>,

    /// All questions before we were redirected by a CNAME.
    pub collected_questions: RefCell<DnsQuestion>,

    pub flags: Cell<u64>,
    pub ifindex: i32,

    /// The query for TXT and SRV of a service has others for the addresses of the hosts. This points from these to the former.
    pub auxiliary_result: Cell<Option<Errno>>,
    pub auxiliary_for: Ptr<DnsQuery>,
    pub auxiliary_queries: List<DnsQuery>,

    pub candidates: List<DnsQueryCandidate>,
    pub timeout_event_source: Cell<Option<SourceId>>,

    pub answer: RefCell<DnsAnswer>,
    pub answer_rcode: Cell<i32>,
    pub answer_ede_rcode: Cell<i32>,
    pub answer_ede_msg: RefCell<Option<String>>,
    pub answer_dnssec_result: Cell<Option<DnssecResult>>,
    pub answer_query_flags: Cell<u64>,
    pub answer_protocol: Cell<Option<DnsProtocol>>,
    pub answer_family: Cell<i32>,
    pub answer_full_packet: Ptr<DnsPacket>,
    pub answer_search_domain: Ptr<DnsSearchDomain>,

    pub state: Cell<DnsTransactionState>,
    /// If the state is `Errno`.
    pub answer_errno: Cell<Option<Errno>>,

    pub block_ready: Cell<u32>,

    pub n_cname_redirects: Cell<u8>,

    pub previous_redirect_unauthenticated: Cell<bool>,
    pub previous_redirect_non_confidential: Cell<bool>,
    pub previous_redirect_non_synthetic: Cell<bool>,
    pub request_address_valid: Cell<bool>,

    /// Of clients on the bus and by Varlink.
    pub bus_request: RefCell<Option<BusMessage>>,
    pub varlink_request: RefCell<Option<VarlinkLink>>,
    /// The family that was asked for, also if there is no address.
    pub request_family: Cell<i32>,
    pub request_address: Cell<Option<IpAddr>>,
    pub block_all_complete: Cell<u32>,
    pub request_address_string: RefCell<Option<String>>,

    /// Of the stub.
    pub request_packet: Ptr<DnsPacket>,
    pub request_stream: Ptr<DnsStream>,
    pub reply_answer: RefCell<DnsAnswer>,
    pub reply_authoritative: RefCell<DnsAnswer>,
    pub reply_additional: RefCell<DnsAnswer>,
    pub stub_listener_extra: Ptr<DnsStubListenerExtra>,

    /// Of browsing for services.
    pub dnsservice_request: Ptr<DnssdDiscoveredService>,
    pub service_browser_request: Ptr<DnsServiceBrowser>,

    /// While hooks are asked.
    pub hook_query: Ptr<HookQuery>,

    pub complete: Cell<Option<DnsQueryComplete>>,

    pub bus_track: RefCell<Option<BusTrack>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DnsQueryCname {
    Match,
    NoMatch,
    Cname,
}

const QUERIES_MAX: usize = 2048;
const AUXILIARY_QUERIES_MAX: usize = 64;
const CNAME_REDIRECTS_MAX: u8 = 16;

fn dns_query_candidate_new(q: &Rc<DnsQuery>, s: &Rc<DnsScope>) -> Rc<DnsQueryCandidate> {
    let c = Rc::new(DnsQueryCandidate {
        n_ref: Cell::new(1),
        error_code: Cell::new(None),
        generation: Cell::new(0),
        query: Some(q.clone()).into(),
        scope: Some(s.clone()).into(),
        search_domain: Ptr::default(),
        transactions: PtrSet::default(),
        timeout_event_source: Cell::new(None),
    });

    q.candidates.prepend(&c);
    s.query_candidates.prepend(&c);
    c
}

fn dns_query_candidate_stop(m: &mut Manager, c: &Rc<DnsQueryCandidate>) {
    event_source_disable(m.event_loop(), &c.timeout_event_source);

    while let Some(t) = c.transactions.take_first() {
        t.notify_query_candidates.remove(c);
        t.notify_query_candidates_done.remove(c);
        dns_transaction_gc(m, &t);
    }
}

fn dns_query_candidate_abandon(m: &mut Manager, c: &Rc<DnsQueryCandidate>) {
    event_source_disable(m.event_loop(), &c.timeout_event_source);

    while let Some(t) = c.transactions.take_first() {
        t.wait_for_answer.set(true);
        t.notify_query_candidates.remove(c);
        t.notify_query_candidates_done.remove(c);
        dns_transaction_gc(m, &t);
    }
}

fn dns_query_candidate_unlink(c: &Rc<DnsQueryCandidate>) {
    if let Some(q) = c.query.take() {
        q.candidates.remove(c);
    }
    if let Some(s) = c.scope.take() {
        s.query_candidates.remove(c);
    }
}

fn dns_query_candidate_free(m: &mut Manager, c: &Rc<DnsQueryCandidate>) {
    event_source_disable_unref(m.event_loop(), &c.timeout_event_source);

    dns_query_candidate_stop(m, c);
    dns_query_candidate_unlink(c);

    c.search_domain.take();
}

pub fn dns_query_candidate_ref(c: &Rc<DnsQueryCandidate>) -> Rc<DnsQueryCandidate> {
    c.n_ref.set(c.n_ref.get() + 1);
    c.clone()
}

/// The last reference frees it.
///
/// # Panics
/// If there are more calls of this than references.
#[expect(
    clippy::needless_pass_by_value,
    reason = "the caller gives its reference back and must not go on with it"
)]
pub fn dns_query_candidate_unref(m: &mut Manager, c: Rc<DnsQueryCandidate>) {
    assert!(c.n_ref.get() > 0, "the candidate has no reference left");
    c.n_ref.set(c.n_ref.get() - 1);
    if c.n_ref.get() == 0 {
        dns_query_candidate_free(m, &c);
    }
}

/// False if there is none left.
fn dns_query_candidate_next_search_domain(m: &Manager, c: &DnsQueryCandidate) -> bool {
    let Some(scope) = c.scope.get() else {
        return false;
    };
    let domains = dns_scope_get_search_domains(m, &scope);

    let start = match c.search_domain.get().filter(|d| d.linked.get()) {
        Some(d) => domains
            .iter()
            .position(|other| Rc::ptr_eq(other, &d))
            .map_or(domains.len(), |i| i + 1),
        None => 0,
    };

    let Some(next) = domains[start..].iter().find(|d| !d.route_only.get()) else {
        return false;
    };
    c.search_domain.set(Some(next.clone()));
    true
}

/// The query and the scope of a candidate to which transactions are added.
#[expect(
    clippy::expect_used,
    reason = "C asserts this as well: nothing is added to a candidate that is detached already"
)]
fn dns_query_candidate_owners(c: &DnsQueryCandidate) -> (Rc<DnsQuery>, Rc<DnsScope>) {
    let q = c.query.get().expect("the candidate has no query");
    let scope = c.scope.get().expect("the candidate has no scope");
    (q, scope)
}

/// Either `key` or `bypass`. False if there is such a transaction already.
#[expect(clippy::panic_in_result_fn, reason = "C asserts these as well")]
fn dns_query_candidate_add_transaction(
    m: &mut Manager,
    c: &Rc<DnsQueryCandidate>,
    key: Option<&Rc<DnsResourceKey>>,
    bypass: Option<&Rc<DnsPacket>>,
) -> Result<bool> {
    let (q, scope) = dns_query_candidate_owners(c);

    let t = match key {
        Some(key) => {
            assert!(bypass.is_none(), "there is a packet as well as a key");
            match dns_scope_find_transaction(&scope, key, q.flags.get()) {
                Some(t) if c.transactions.contains(&t) => return Ok(false),
                Some(t) => t,
                None => dns_transaction_new(m, &scope, Some(key), None, q.flags.get())?,
            }
        }
        None => {
            assert!(bypass.is_some(), "there is neither a key nor a packet");
            dns_transaction_new(m, &scope, None, bypass, q.flags.get())?
        }
    };

    t.notify_query_candidates.insert(c);
    c.transactions.insert(&t);
    Ok(true)
}

fn dns_query_candidate_go(m: &mut Manager, c: &Rc<DnsQueryCandidate>) -> Result {
    let keep_c = dns_query_candidate_ref(c);
    let r = dns_query_candidate_go_inner(m, c);
    dns_query_candidate_unref(m, keep_c);
    r
}

fn dns_query_candidate_go_inner(m: &mut Manager, c: &Rc<DnsQueryCandidate>) -> Result {
    let generation = c.generation.get();
    let mut n = 0;

    for t in c.transactions.to_vec() {
        if t.state.get() != DnsTransactionState::Null || !c.transactions.contains(&t) {
            continue;
        }

        dns_transaction_go(m, &t)?;

        if c.generation.get() != generation {
            // The transaction is complete, and dns_transaction_complete() went on to dns_query_candidate_notify(), which made
            // new transactions for the next search domain and has started them.
            return Ok(());
        }

        n += 1;
    }

    // If there was nothing to start, then proceed immediately.
    if n == 0 {
        dns_query_candidate_notify(m, c);
    }

    Ok(())
}

fn dns_query_candidate_state(c: &DnsQueryCandidate) -> DnsTransactionState {
    if c.error_code.get().is_some() {
        return DnsTransactionState::Errno;
    }

    let mut state = DnsTransactionState::NoServers;
    for t in c.transactions.to_vec() {
        match t.state.get() {
            // One that is not started yet means that we are called by who is about to start the remaining ones. And while one is
            // validating another one is pending.
            DnsTransactionState::Null
            | DnsTransactionState::Pending
            | DnsTransactionState::Validating => return DnsTransactionState::Pending,
            DnsTransactionState::Success => state = DnsTransactionState::Success,
            other if state != DnsTransactionState::Success => state = other,
            _ => (),
        }
    }
    state
}

/// Returns how many there are.
#[expect(
    clippy::panic_in_result_fn,
    reason = "C asserts this as well: dns_query_new() has looked at the packet"
)]
fn dns_query_candidate_setup_transactions(
    m: &mut Manager,
    c: &Rc<DnsQueryCandidate>,
) -> Result<usize> {
    let (q, scope) = dns_query_candidate_owners(c);

    dns_query_candidate_stop(m, c);

    c.generation.set(c.generation.get() + 1);

    if let Some(bypass) = q.question_bypass.get() {
        let question = bypass.question();
        assert_eq!(
            dns_question_size(&question),
            1,
            "a packet to be passed on has exactly one question"
        );

        if !dns_question_first_key(&question).is_some_and(|key| dns_scope_good_key(m, &scope, key))
        {
            return Ok(0);
        }

        return match dns_query_candidate_add_transaction(m, c, None, Some(&bypass)) {
            Ok(_) => Ok(1),
            Err(r) => {
                dns_query_candidate_stop(m, c);
                Err(r)
            }
        };
    }

    let question = dns_query_question_for_protocol(&q, scope.protocol);
    let mut n = 0;
    for key in question.keys() {
        let qkey = match c.search_domain.get() {
            Some(d) => dns_resource_key_new_append_suffix(key, &d.name),
            None => Ok(key.clone()),
        };
        let r = match qkey {
            Ok(qkey) if !dns_scope_good_key(m, &scope, &qkey) => continue,
            Ok(qkey) => dns_query_candidate_add_transaction(m, c, Some(&qkey), None),
            Err(r) => Err(r),
        };
        if let Err(r) = r {
            dns_query_candidate_stop(m, c);
            return Err(r);
        }
        n += 1;
    }

    Ok(n)
}

fn on_candidate_timeout(m: &mut Manager, c: &Rc<DnsQueryCandidate>) -> Result {
    log_debug!("Accepting incomplete query candidate after expedited timeout on partial success.");
    if let Some(q) = c.query.get() {
        dns_query_accept(m, &q, Some(c));
    }
    Ok(())
}

fn dns_query_candidate_has_partially_succeeded(c: &DnsQueryCandidate) -> bool {
    c.transactions
        .to_vec()
        .iter()
        .any(|t| t.state.get() == DnsTransactionState::Success)
}

pub fn dns_query_candidate_notify(m: &mut Manager, c: &Rc<DnsQueryCandidate>) {
    let Some(q) = c.query.get() else {
        return; // abandoned
    };

    let state = dns_query_candidate_state(c);

    if state.is_live() {
        // Time does not start anew with the next transaction that succeeds.
        let is_running = c
            .timeout_event_source
            .get()
            .is_some_and(|s| m.event_loop().enabled(s) != Enabled::Off);
        if dns_query_candidate_has_partially_succeeded(c) && !is_running {
            let candidate = c.clone();
            let _ = event_reset_time_relative(
                m.event_loop(),
                &c.timeout_event_source,
                CLOCK_BOOTTIME,
                CANDIDATE_EXPEDITED_TIMEOUT_USEC,
                0,
                Rc::new(move |m, _, _| on_candidate_timeout(m, &candidate)),
                0,
                "candidate-timeout",
            );
        }
        return;
    }

    if state != DnsTransactionState::Success && c.search_domain.is_some() {
        event_source_disable(m.event_loop(), &c.timeout_event_source);

        if dns_query_candidate_next_search_domain(m, c) {
            let r = match dns_query_candidate_setup_transactions(m, c) {
                Ok(0) => Ok(false),
                // New transactions are queued. Start them and wait.
                Ok(_) => dns_query_candidate_go(m, c).map(|()| true),
                Err(r) => Err(r),
            };
            match r {
                Ok(true) => return,
                Ok(false) => (),
                Err(r) => {
                    c.error_code.set(Some(log_warning_errno!(
                        r,
                        "Failed to follow search domains"
                    )));
                }
            }
        }
    }

    dns_query_ready(m, &q);
}

fn dns_query_stop(m: &mut Manager, q: &Rc<DnsQuery>) {
    event_source_disable(m.event_loop(), &q.timeout_event_source);

    for c in q.candidates.to_vec() {
        dns_query_candidate_stop(m, &c);
    }
}

fn dns_query_abandon(m: &mut Manager, q: &Rc<DnsQuery>) {
    // Transactions have timeouts of their own.
    event_source_disable(m.event_loop(), &q.timeout_event_source);

    for c in q.candidates.to_vec() {
        dns_query_candidate_abandon(m, &c);
    }
}

fn dns_query_unlink_candidates(m: &mut Manager, q: &Rc<DnsQuery>) {
    // This drops our references only, somebody else may have one.
    while let Some(c) = q.candidates.first() {
        dns_query_candidate_unlink(&c);
        dns_query_candidate_unref(m, c);
    }
}

fn dns_query_reset_answer(q: &DnsQuery) {
    q.answer.take();
    q.answer_rcode.set(0);
    q.answer_ede_rcode.set(DNS_EDE_RCODE_INVALID);
    q.answer_ede_msg.take();
    q.answer_dnssec_result.set(None);
    q.answer_errno.set(None);
    q.answer_query_flags.set(0);
    q.answer_protocol.set(None);
    q.answer_family.set(AF_UNSPEC);
    q.answer_search_domain.take();
    q.answer_full_packet.take();
}

/// Harmless if it is freed already.
pub fn dns_query_free(m: &mut Manager, q: &Rc<DnsQuery>) {
    event_source_disable_unref(m.event_loop(), &q.timeout_event_source);

    while let Some(auxiliary) = q.auxiliary_queries.first() {
        dns_query_free(m, &auxiliary);
    }

    if let Some(auxiliary_for) = q.auxiliary_for.take() {
        auxiliary_for.auxiliary_queries.remove(q);
    }

    dns_query_unlink_candidates(m, q);

    q.question_idna.take();
    q.question_utf8.take();
    q.question_bypass.take();
    q.collected_questions.take();

    dns_query_reset_answer(q);

    q.bus_request.take();
    q.bus_track.take();

    if let Some(link) = q.varlink_request.take() {
        let query = link.userdata().data.query.take();
        drop(query);
    }

    if let Some(p) = q.request_packet.take() {
        let p = StubPacket::new(&p);
        match q.stub_listener_extra.take() {
            Some(l) => stub_queries_remove(&mut l.queries_by_packet.borrow_mut(), &p, q),
            None => stub_queries_remove(&mut m.stub_queries_by_packet, &p, q),
        }
    }

    q.reply_answer.take();
    q.reply_authoritative.take();
    q.reply_additional.take();

    if let Some(s) = q.request_stream.take() {
        // Something else may keep a reference to it.
        s.queries.remove(q);
        dns_stream_unref(m, s);
    }

    q.request_address_string.take();

    if let Some(s) = q.dnsservice_request.take() {
        dnssd_discovered_service_unref(m, s);
    }

    if let Some(sb) = q.service_browser_request.take() {
        dns_service_browser_unref(m, sb);
    }

    if let Some(hq) = q.hook_query.take() {
        hook_query_free(m, &hq);
    }

    m.dns_queries.remove(q);
}

/// `hashmap_remove_value()`
fn stub_queries_remove(
    queries: &mut HashMap<StubPacket, Rc<DnsQuery>>,
    p: &StubPacket,
    q: &Rc<DnsQuery>,
) {
    if queries.get(p).is_some_and(|other| Rc::ptr_eq(other, q)) {
        queries.remove(p);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefuseRecordTypeResult {
    Bad,
    Good,
    Partial,
}

fn test_refuse_record_types(
    refuse_record_types: &IndexSet<u16>,
    question: &DnsQuestion,
) -> RefuseRecordTypeResult {
    let (mut has_good, mut has_bad) = (false, false);

    for key in question.keys() {
        if refuse_record_types.contains(&key.type_) {
            has_bad = true;
        } else {
            has_good = true;
        }
    }

    match (has_good, has_bad) {
        (false, true) => RefuseRecordTypeResult::Bad,
        (true, true) => RefuseRecordTypeResult::Partial,
        (_, false) => {
            assert!(has_good, "a question has at least one key");
            RefuseRecordTypeResult::Good
        }
    }
}

/// Returns the question without the types that are refused, `ENOANO` if none is left.
fn manager_validate_and_mangle_question(
    m: &Manager,
    question: &DnsQuestion,
) -> Result<DnsQuestion> {
    if dns_question_isempty(question) || m.refuse_record_types.is_empty() {
        return Ok(question.clone());
    }

    match test_refuse_record_types(&m.refuse_record_types, question) {
        RefuseRecordTypeResult::Bad => return Err(Errno::ENOANO),
        RefuseRecordTypeResult::Good => return Ok(question.clone()),
        RefuseRecordTypeResult::Partial => (),
    }

    let mut new_question = dns_question_new(dns_question_size(question));
    for item in question {
        if !m.refuse_record_types.contains(&item.key.type_) {
            dns_question_add_raw(&mut new_question, &item.key, item.flags)?;
        }
    }
    Ok(new_question)
}

/// Whoever makes a query has to free it, unless its handler `complete` does. An empty question is C's NULL.
///
/// # Panics
/// If the packet does not have exactly one question, which `dns_packet_validate_query()` and `dns_packet_extract()` make sure of.
#[expect(
    clippy::panic_in_result_fn,
    reason = "C asserts this as well: the stub has checked the packet"
)]
pub fn dns_query_new(
    m: &mut Manager,
    question_utf8: &DnsQuestion,
    question_idna: &DnsQuestion,
    question_bypass: Option<&Rc<DnsPacket>>,
    ifindex: i32,
    flags: u64,
) -> Result<Rc<DnsQuery>> {
    let question_utf8 = manager_validate_and_mangle_question(m, question_utf8)?;
    let mut question_idna = manager_validate_and_mangle_question(m, question_idna)?;

    if let Some(bypass) = question_bypass {
        // It's either a "bypass" query, or a regular one, but can't be both.
        if !question_utf8.is_empty() || !question_idna.is_empty() {
            return Err(Errno::EINVAL);
        }

        let question = bypass.question();
        assert_eq!(
            dns_question_size(&question),
            1,
            "a packet to be passed on has exactly one question"
        );

        // With a single key there is nothing to be mangled, only to allow or to deny.
        if test_refuse_record_types(&m.refuse_record_types, &question)
            != RefuseRecordTypeResult::Good
        {
            return Err(Errno::ENOANO);
        }
    } else {
        // A query is for one name and may ask for several types, but not for lookups that have nothing to do with each other.
        let mut good = false;

        if dns_question_size(&question_utf8) > 0 {
            if !dns_question_is_valid_for_query(&question_utf8)? {
                return Err(Errno::EINVAL);
            }
            good = true;
        }

        // If the IDNA and UTF8 questions are the same, merge their references.
        if dns_question_is_equal(&question_idna, &question_utf8)? {
            question_idna = question_utf8.clone();
        } else if dns_question_size(&question_idna) > 0 {
            if !dns_question_is_valid_for_query(&question_idna)? {
                return Err(Errno::EINVAL);
            }
            good = true;
        }

        if !good {
            return Err(Errno::EINVAL);
        }
    }

    if m.dns_queries.len() >= QUERIES_MAX {
        return Err(Errno::EBUSY);
    }

    if let Some(bypass) = question_bypass {
        for key in bypass.question().keys() {
            log_debug!("Looking up bypass packet for {key}.");
        }
    } else {
        for key in question_utf8.keys() {
            log_debug!("Looking up RR for {key}.");
        }

        for key in question_idna.keys() {
            if !dns_question_contains_key(&question_utf8, key)? {
                log_debug!("Looking up IDNA RR for {key}.");
            }
        }
    }

    let q = Rc::new(DnsQuery {
        question_idna: RefCell::new(question_idna),
        question_utf8: RefCell::new(question_utf8),
        question_bypass: question_bypass.cloned().into(),
        collected_questions: RefCell::default(),
        flags: Cell::new(flags),
        ifindex,
        auxiliary_result: Cell::new(None),
        auxiliary_for: Ptr::default(),
        auxiliary_queries: List::default(),
        candidates: List::default(),
        timeout_event_source: Cell::new(None),
        answer: RefCell::default(),
        answer_rcode: Cell::new(0),
        answer_ede_rcode: Cell::new(DNS_EDE_RCODE_INVALID),
        answer_ede_msg: RefCell::new(None),
        answer_dnssec_result: Cell::new(None),
        answer_query_flags: Cell::new(0),
        answer_protocol: Cell::new(None),
        answer_family: Cell::new(AF_UNSPEC),
        answer_full_packet: Ptr::default(),
        answer_search_domain: Ptr::default(),
        state: Cell::new(DnsTransactionState::Null),
        answer_errno: Cell::new(None),
        block_ready: Cell::new(0),
        n_cname_redirects: Cell::new(0),
        previous_redirect_unauthenticated: Cell::new(false),
        previous_redirect_non_confidential: Cell::new(false),
        previous_redirect_non_synthetic: Cell::new(false),
        request_address_valid: Cell::new(false),
        bus_request: RefCell::new(None),
        varlink_request: RefCell::new(None),
        request_family: Cell::new(AF_UNSPEC),
        request_address: Cell::new(None),
        block_all_complete: Cell::new(0),
        request_address_string: RefCell::new(None),
        request_packet: Ptr::default(),
        request_stream: Ptr::default(),
        reply_answer: RefCell::default(),
        reply_authoritative: RefCell::default(),
        reply_additional: RefCell::default(),
        stub_listener_extra: Ptr::default(),
        dnsservice_request: Ptr::default(),
        service_browser_request: Ptr::default(),
        hook_query: Ptr::default(),
        complete: Cell::new(None),
        bus_track: RefCell::new(None),
    });

    m.dns_queries.prepend(&q);
    Ok(q)
}

/// `EAGAIN` if there are too many already.
///
/// # Panics
/// If one of them is an auxiliary query already, or if `q` has some of its own: there is only one level of them.
#[expect(clippy::panic_in_result_fn, reason = "C asserts these as well")]
pub fn dns_query_make_auxiliary(q: &Rc<DnsQuery>, auxiliary_for: &Rc<DnsQuery>) -> Result {
    assert!(
        q.auxiliary_for.is_none(),
        "the query is an auxiliary one already"
    );
    assert!(
        q.auxiliary_queries.is_empty(),
        "the query has auxiliary ones itself"
    );
    assert!(
        auxiliary_for.auxiliary_for.is_none(),
        "an auxiliary query cannot have others"
    );

    if auxiliary_for.auxiliary_queries.len() >= AUXILIARY_QUERIES_MAX {
        return Err(Errno::EAGAIN);
    }

    auxiliary_for.auxiliary_queries.prepend(q);
    q.auxiliary_for.set(Some(auxiliary_for.clone()));
    Ok(())
}

/// The query may be freed when this returns, the same goes for `dns_query_ready()`.
///
/// # Panics
/// If the query is complete already, or if the state is one in which it is not.
pub fn dns_query_complete(m: &mut Manager, q: &Rc<DnsQuery>, state: DnsTransactionState) {
    assert!(!state.is_live(), "{state} does not complete a query");
    assert!(q.state.get().is_live(), "the query is complete already");

    q.state.set(state);

    let _ = manager_monitor_send(m, q);

    dns_query_abandon(m, q);
    if let Some(complete) = q.complete.get() {
        complete(m, q);
    }
}

fn on_query_timeout(m: &mut Manager, q: &Rc<DnsQuery>) -> Result {
    dns_query_complete(m, q, DnsTransactionState::Timeout);
    Ok(())
}

fn dns_query_add_candidate(m: &mut Manager, q: &Rc<DnsQuery>, s: &Rc<DnsScope>) -> Result {
    let c = dns_query_candidate_new(q, s);

    // If this a single-label domain on DNS, we might append a suitable search domain first.
    if q.flags.get() & SD_RESOLVED_NO_SEARCH == 0
        && dns_question_first_name(&q.question_idna.borrow())
            .is_some_and(|name| dns_scope_name_wants_search_domain(m, s, name))
    {
        dns_query_candidate_next_search_domain(m, &c);
    }

    match dns_query_candidate_setup_transactions(m, &c) {
        Ok(_) => Ok(()),
        Err(r) => {
            dns_query_candidate_unref(m, c);
            Err(r)
        }
    }
}

/// `q->question_bypass ? q->question_bypass->question : question`
fn bypass_question_or(q: &DnsQuery, question: &RefCell<DnsQuestion>) -> DnsQuestion {
    q.question_bypass
        .get()
        .map_or_else(|| question.borrow().clone(), |p| p.question())
}

fn dns_query_set_synthetic_answer(q: &DnsQuery, answer: DnsAnswer, rcode: i32) {
    dns_query_reset_answer(q);

    q.answer.replace(answer);
    q.answer_rcode.set(rcode);
    q.answer_protocol
        .set(Some(dns_synthesize_protocol(q.flags.get())));
    q.answer_family.set(dns_synthesize_family(q.flags.get()));
    q.answer_query_flags
        .set(SD_RESOLVED_AUTHENTICATED | SD_RESOLVED_CONFIDENTIAL | SD_RESOLVED_SYNTHETIC);
}

/// Makes up an answer about localhost and others, once the lookup failed: what the network knows about them takes precedence.
fn dns_query_synthesize_reply(
    m: &mut Manager,
    q: &Rc<DnsQuery>,
    state: &mut DnsTransactionState,
) -> Result {
    if !matches!(
        state,
        DnsTransactionState::RcodeFailure
            | DnsTransactionState::NoServers
            | DnsTransactionState::Timeout
            | DnsTransactionState::AttemptsMaxReached
            | DnsTransactionState::NetworkDown
            | DnsTransactionState::NotFound
    ) {
        return Ok(());
    }

    if q.flags.get() & SD_RESOLVED_NO_SYNTHESIZE != 0 {
        return Ok(());
    }

    let question = bypass_question_or(q, &q.question_utf8);
    match dns_synthesize_answer(m, &question, q.ifindex) {
        Err(Errno::ENXIO) => {
            // This tells us to generate NXDOMAIN unconditionally.
            dns_query_set_synthetic_answer(q, DnsAnswer::default(), DNS_RCODE_NXDOMAIN);
            *state = DnsTransactionState::RcodeFailure;
            log_debug!("Found synthetic NXDOMAIN response.");
        }
        Err(r) => return Err(r),
        Ok(None) => (),
        Ok(Some(answer)) => {
            dns_query_set_synthetic_answer(q, answer, DNS_RCODE_SUCCESS);
            *state = DnsTransactionState::Success;
            log_debug!("Found synthetic success response.");
        }
    }
    Ok(())
}

/// Done before the lookup, so that `/etc/hosts` takes precedence over the network.
fn dns_query_try_etc_hosts(m: &mut Manager, q: &Rc<DnsQuery>) -> Result<bool> {
    if q.flags.get() & SD_RESOLVED_NO_SYNTHESIZE != 0 {
        return Ok(false);
    }

    let question = bypass_question_or(q, &q.question_utf8);
    let Some(answer) = manager_etc_hosts_lookup(m, &question)? else {
        return Ok(false);
    };

    dns_query_set_synthetic_answer(q, answer, DNS_RCODE_SUCCESS);
    Ok(true)
}

fn dns_query_try_static_records(m: &mut Manager, q: &Rc<DnsQuery>) -> Result<bool> {
    if q.flags.get() & SD_RESOLVED_NO_SYNTHESIZE != 0 {
        return Ok(false);
    }

    let question = bypass_question_or(q, &q.question_utf8);
    let Some(answer) = manager_static_records_lookup(m, &question)? else {
        return Ok(false);
    };

    dns_query_set_synthetic_answer(q, answer, DNS_RCODE_SUCCESS);
    Ok(true)
}

#[expect(clippy::panic_in_result_fn, reason = "C asserts these as well")]
fn dns_query_go_scopes(m: &mut Manager, q: &Rc<DnsQuery>) -> Result {
    assert!(q.hook_query.is_none(), "the query still waits for hooks");
    assert_eq!(
        q.state.get(),
        DnsTransactionState::Null,
        "the query was started already"
    );

    let scopes = m.dns_scopes.to_vec();

    // Which match is the best, and which scope is the first one that matches this well?
    let mut found = DnsScopeMatch::No;
    let mut first = None;
    for (i, s) in scopes.iter().enumerate() {
        let match_ = dns_scope_good_domain(m, s, q, q.flags.get());
        if match_ > found {
            found = match_;
            first = Some(i);
        }
    }

    let Some(first) = first else {
        let mut state = DnsTransactionState::NoServers;
        dns_query_synthesize_reply(m, q, &mut state)?;
        dns_query_complete(m, q, state);
        return Ok(());
    };

    let r = dns_query_start_candidates(m, q, &scopes[first..], found);
    if r.is_err() {
        dns_query_stop(m, q);
        return r;
    }

    dns_query_ready(m, q);
    Ok(())
}

/// The first scope is known to match as well as `found`.
fn dns_query_start_candidates(
    m: &mut Manager,
    q: &Rc<DnsQuery>,
    scopes: &[Rc<DnsScope>],
    found: DnsScopeMatch,
) -> Result {
    dns_query_add_candidate(m, q, &scopes[0])?;

    for s in &scopes[1..] {
        if dns_scope_good_domain(m, s, q, q.flags.get()) >= found {
            dns_query_add_candidate(m, q, s)?;
        }
    }

    dns_query_reset_answer(q);

    let query = q.clone();
    event_reset_time_relative(
        m.event_loop(),
        &q.timeout_event_source,
        CLOCK_BOOTTIME,
        SD_RESOLVED_QUERY_TIMEOUT_USEC,
        0,
        Rc::new(move |m, _, _| on_query_timeout(m, &query)),
        0,
        "query-timeout",
    )?;

    q.state.set(DnsTransactionState::Pending);
    q.block_ready.set(q.block_ready.get() + 1);

    let r = q
        .candidates
        .to_vec()
        .iter()
        .try_for_each(|c| dns_query_candidate_go(m, c));

    q.block_ready.set(q.block_ready.get() - 1);
    r
}

fn on_hook_complete(
    m: &mut Manager,
    q: &Rc<DnsQuery>,
    hq: &Rc<HookQuery>,
    rcode: i32,
    answer: &DnsAnswer,
) {
    assert!(q.hook_query.is(hq), "the query waits for other hooks");
    assert_eq!(
        q.state.get(),
        DnsTransactionState::Null,
        "the query was started already"
    );

    q.hook_query.take();
    hook_query_free(m, hq);

    if rcode < 0 {
        log_debug!("Hook yielded no results, proceeding.");
        if let Err(r) = dns_query_go_scopes(m, q) {
            dns_query_reset_answer(q);
            q.answer_errno.set(Some(r));
            dns_query_complete(m, q, DnsTransactionState::Errno);
        }
        return;
    }

    dns_query_reset_answer(q);

    q.answer.replace(answer.clone());
    q.answer_rcode.set(rcode);
    q.answer_protocol
        .set(Some(dns_synthesize_protocol(q.flags.get())));
    q.answer_family.set(dns_synthesize_family(q.flags.get()));
    q.answer_query_flags.set(SD_RESOLVED_FROM_HOOK);
    dns_query_complete(
        m,
        q,
        if rcode == DNS_RCODE_SUCCESS {
            DnsTransactionState::Success
        } else {
            DnsTransactionState::RcodeFailure
        },
    );
}

/// False if it was started before, or if it waits for hooks.
pub fn dns_query_go(m: &mut Manager, q: &Rc<DnsQuery>) -> Result<bool> {
    // Already ongoing? Then suppress
    if q.hook_query.is_some() || q.state.get() != DnsTransactionState::Null {
        return Ok(false);
    }

    if dns_query_try_static_records(m, q)? || dns_query_try_etc_hosts(m, q)? {
        dns_query_complete(m, q, DnsTransactionState::Success);
        return Ok(true);
    }

    let question_idna = bypass_question_or(q, &q.question_idna);
    let question_utf8 = bypass_question_or(q, &q.question_utf8);
    let query = q.clone();
    let hook_query = manager_hook_query(
        m,
        &question_idna,
        &question_utf8,
        Rc::new(move |m, hq, rcode, answer| on_hook_complete(m, &query, hq, rcode, answer)),
    )?;
    if hook_query.is_some() {
        q.hook_query.set(hook_query);
        return Ok(false);
    }

    dns_query_go_scopes(m, q)?;
    Ok(true)
}

/// Without a candidate there was none, or none of them could be asked.
fn dns_query_accept(m: &mut Manager, q: &Rc<DnsQuery>, c: Option<&Rc<DnsQueryCandidate>>) {
    let mut state = DnsTransactionState::NoServers;

    if let Some(c) = c {
        state = dns_query_take_answer(q, c);
    }

    if let Err(r) = dns_query_synthesize_reply(m, q, &mut state) {
        q.answer_errno.set(Some(r));
        state = DnsTransactionState::Errno;
    }

    dns_query_complete(m, q, state);
}

fn dns_query_take_answer(q: &DnsQuery, c: &DnsQueryCandidate) -> DnsTransactionState {
    let mut state = DnsTransactionState::NoServers;
    let (mut has_authenticated, mut has_non_authenticated) = (false, false);
    let (mut has_confidential, mut has_non_confidential) = (false, false);
    let (mut dnssec_result_authenticated, mut dnssec_result_non_authenticated) = (None, None);

    if let Some(e) = c.error_code.get() {
        // If the candidate had an error condition of its own, start with that.
        state = DnsTransactionState::Errno;
        q.answer.take();
        q.answer_rcode.set(0);
        q.answer_dnssec_result.set(None);
        q.answer_query_flags.set(0);
        q.answer_errno.set(Some(e));
        q.answer_full_packet.take();
    }

    for t in c.transactions.to_vec() {
        let source_flags = dns_transaction_source_to_query_flags(t.answer_source.get());

        match t.state.get() {
            DnsTransactionState::Success => {
                if state == DnsTransactionState::Success {
                    if let Err(r) =
                        dns_answer_extend(&mut q.answer.borrow_mut(), &t.answer.borrow())
                    {
                        q.answer_errno.set(Some(r));
                        return DnsTransactionState::Errno;
                    }
                    q.answer_query_flags
                        .set(q.answer_query_flags.get() | source_flags);
                } else {
                    // Override non-successful previous answers.
                    q.answer.replace(t.answer.borrow().clone());
                    q.answer_query_flags.set(source_flags);
                }

                q.answer_rcode.set(t.answer_rcode.get());
                q.answer_errno.set(None);
                q.answer_full_packet.set(t.received.get());

                if t.answer_query_flags.get() & SD_RESOLVED_AUTHENTICATED != 0 {
                    has_authenticated = true;
                    dnssec_result_authenticated = t.answer_dnssec_result.get();
                } else {
                    has_non_authenticated = true;
                    dnssec_result_non_authenticated = t.answer_dnssec_result.get();
                }

                if t.answer_query_flags.get() & SD_RESOLVED_CONFIDENTIAL != 0 {
                    has_confidential = true;
                } else {
                    has_non_confidential = true;
                }

                state = DnsTransactionState::Success;
            }

            DnsTransactionState::Null
            | DnsTransactionState::Pending
            | DnsTransactionState::Validating
            | DnsTransactionState::Aborted => (),

            failure => {
                if state == DnsTransactionState::Success {
                    continue;
                }

                // An authenticated negative reply is better than any that is not.
                if q.answer_query_flags.get() & SD_RESOLVED_AUTHENTICATED != 0
                    && t.answer_query_flags.get() & SD_RESOLVED_AUTHENTICATED == 0
                {
                    continue;
                }

                q.answer.replace(t.answer.borrow().clone());
                q.answer_rcode.set(t.answer_rcode.get());
                q.answer_ede_rcode.set(t.answer_ede_rcode.get());
                q.answer_ede_msg.replace(t.answer_ede_msg.borrow().clone());
                q.answer_dnssec_result.set(t.answer_dnssec_result.get());
                q.answer_query_flags
                    .set(t.answer_query_flags.get() | source_flags);
                q.answer_errno.set(t.answer_errno.get());
                q.answer_full_packet.set(t.received.get());

                state = failure;
            }
        }
    }

    if state == DnsTransactionState::Success {
        let mut flags =
            q.answer_query_flags.get() & !(SD_RESOLVED_AUTHENTICATED | SD_RESOLVED_CONFIDENTIAL);
        if has_authenticated && !has_non_authenticated {
            flags |= SD_RESOLVED_AUTHENTICATED;
        }
        if has_confidential && !has_non_confidential {
            flags |= SD_RESOLVED_CONFIDENTIAL;
        }
        q.answer_query_flags.set(flags);
        q.answer_dnssec_result
            .set(if flags & SD_RESOLVED_AUTHENTICATED != 0 {
                dnssec_result_authenticated
            } else {
                dnssec_result_non_authenticated
            });
    }

    if let Some(scope) = c.scope.get() {
        q.answer_protocol.set(Some(scope.protocol));
        q.answer_family.set(scope.family);
    }

    q.answer_search_domain.set(c.search_domain.get());

    state
}

/// The query may be freed when this returns, unless `block_ready` was increased before.
///
/// # Panics
/// If the query is complete already.
pub fn dns_query_ready(m: &mut Manager, q: &Rc<DnsQuery>) {
    assert!(q.state.get().is_live(), "the query is complete already");

    if q.hook_query.is_some() || q.block_ready.get() > 0 {
        return;
    }

    let mut bad = None;
    let mut pending = false;
    for c in q.candidates.to_vec() {
        match dns_query_candidate_state(&c) {
            DnsTransactionState::Success => {
                dns_query_accept(m, q, Some(&c));
                return;
            }

            DnsTransactionState::Null
            | DnsTransactionState::Pending
            | DnsTransactionState::Validating => pending = true,

            // Keep the latest error of those that are conclusive, i.e. come from a lookup that took place. If there is none, the
            // first of the others.
            DnsTransactionState::NoServers
            | DnsTransactionState::NetworkDown
            | DnsTransactionState::NoSource
                if bad.is_some() => {}
            _ => bad = Some(c),
        }
    }

    if !pending {
        dns_query_accept(m, q, bad.as_ref());
    }
}

fn dns_query_collect_question(q: &DnsQuery, question: &DnsQuestion) -> Result {
    if dns_question_size(question) == 0 {
        return Ok(());
    }

    // When redirecting, save the first element in the chain, for informational purposes when monitoring.
    let merged = dns_question_merge(&q.collected_questions.borrow(), question)?;
    q.collected_questions.replace(merged);
    Ok(())
}

fn dns_query_cname_redirect(
    m: &mut Manager,
    q: &Rc<DnsQuery>,
    cname: &DnsResourceRecord,
) -> Result {
    if q.n_cname_redirects.get() >= CNAME_REDIRECTS_MAX {
        return Err(Errno::ELOOP);
    }
    q.n_cname_redirects.set(q.n_cname_redirects.get() + 1);

    let question_idna = q.question_idna.borrow().clone();
    let question_utf8 = q.question_utf8.borrow().clone();

    let nq_idna = dns_question_cname_redirect(&question_idna, cname)?;
    if let Some(nq_idna) = &nq_idna {
        log_debug!(
            "Following CNAME/DNAME {} {} {}.",
            strna(dns_question_first_name(&question_idna)),
            glyph(Glyph::ArrowRight),
            strna(dns_question_first_name(nq_idna))
        );
    }

    let nq_utf8 = if dns_question_is_equal(&question_idna, &question_utf8)? {
        // Same question? Shortcut new question generation
        nq_idna.clone()
    } else {
        let nq_utf8 = dns_question_cname_redirect(&question_utf8, cname)?;
        if let Some(nq_utf8) = &nq_utf8 {
            log_debug!(
                "Following UTF8 CNAME/DNAME {} {} {}.",
                strna(dns_question_first_name(&question_utf8)),
                glyph(Glyph::ArrowRight),
                strna(dns_question_first_name(nq_utf8))
            );
        }
        nq_utf8
    };

    if nq_idna.is_none() && nq_utf8.is_none() {
        return Err(Errno::ELOOP); // No actual cname happened?
    }

    if q.answer_protocol.get() == Some(DnsProtocol::Dns) {
        // Global names must not get into the local namespace of LLMNR and mDNS. The other way round it is fine.
        q.flags
            .set(q.flags.get() & !(SD_RESOLVED_LLMNR | SD_RESOLVED_MDNS));
    }

    // Turn off searching for the new name.
    q.flags.set(q.flags.get() | SD_RESOLVED_NO_SEARCH);

    dns_query_collect_question(q, &question_idna)?;
    dns_query_collect_question(q, &question_utf8)?;

    // Install the redirected question.
    if let Some(nq_idna) = nq_idna {
        q.question_idna.replace(nq_idna);
    }
    if let Some(nq_utf8) = nq_utf8 {
        q.question_utf8.replace(nq_utf8);
    }

    dns_query_unlink_candidates(m, q);

    // The answer stays, since it may include everything we need. The caller checks that first.
    q.state.set(DnsTransactionState::Null);

    Ok(())
}

/// Follows a CNAME or DNAME, if there is one and no direct match, by a single step.
///
/// - `Match`: the records of the answer are what was asked for.
/// - `NoMatch`: neither these nor a CNAME are there. The caller may start the query again, or take it as NODATA.
/// - `Cname`: there is no direct match, but a CNAME that we followed. The caller may start the query again.
///
/// `ELOOP` if there were too many of them, or if following them is turned off.
pub fn dns_query_process_cname_one(m: &mut Manager, q: &Rc<DnsQuery>) -> Result<DnsQueryCname> {
    if !matches!(
        q.state.get(),
        DnsTransactionState::Success | DnsTransactionState::Null
    ) {
        return Ok(DnsQueryCname::NoMatch);
    }

    let question = dns_query_question_for_protocol(q, q.answer_protocol.get());
    let answer = q.answer.borrow().clone();
    let search_domain = q.answer_search_domain.get();
    let search_domain = search_domain.as_ref().map(|d| d.name.as_str());

    // The keys have the same name, and most of the time ask for A and AAAA. Both have to be answered for a full match, but a
    // CNAME is good for either.
    let mut full_match = true;
    for k in question.keys() {
        let mut is_match = false;
        for item in &answer {
            if dns_resource_key_match_rr(k, &item.rr, search_domain)? {
                is_match = true;
                break;
            }
        }

        if !is_match {
            full_match = false;
            break;
        }
    }

    if full_match {
        return Ok(DnsQueryCname::Match);
    }

    let mut cname = None;
    for item in &answer {
        if dns_question_matches_cname_or_dname(&question, &item.rr, search_domain)?
            && cname.is_none()
        {
            cname = Some(item.rr.clone());
        }
    }

    let Some(cname) = cname else {
        return Ok(DnsQueryCname::NoMatch);
    };

    if q.flags.get() & SD_RESOLVED_NO_CNAME != 0 {
        return Err(Errno::ELOOP);
    }

    if q.answer_query_flags.get() & SD_RESOLVED_AUTHENTICATED == 0 {
        q.previous_redirect_unauthenticated.set(true);
    }
    if q.answer_query_flags.get() & SD_RESOLVED_CONFIDENTIAL == 0 {
        q.previous_redirect_non_confidential.set(true);
    }
    if q.answer_query_flags.get() & SD_RESOLVED_SYNTHETIC == 0 {
        q.previous_redirect_non_synthetic.set(true);
    }

    dns_query_cname_redirect(m, q, &cname)?;

    Ok(DnsQueryCname::Cname)
}

/// Follows CNAMEs as long as the answer we have is good for them, and starts the query again when it is not.
///
/// - `Match`: as above.
/// - `NoMatch`: there never was a CNAME, and no match either: NODATA.
/// - `Cname`: the query was started again.
pub fn dns_query_process_cname_many(m: &mut Manager, q: &Rc<DnsQuery>) -> Result<DnsQueryCname> {
    // The first redirect is special: if it doesn't answer the question that's no reason to restart the query, we just accept this
    // as a NODATA answer.
    let r = dns_query_process_cname_one(m, q)?;
    if r != DnsQueryCname::Cname {
        return Ok(r);
    }

    loop {
        match dns_query_process_cname_one(m, q)? {
            DnsQueryCname::Match => return Ok(DnsQueryCname::Match),
            DnsQueryCname::NoMatch => {
                // The chain ends without an answer, so we have to ask for the rest of it ourselves. That happens a lot, since
                // the cache has CNAMEs from lookups of other types.
                dns_query_go(m, q)?;
                return Ok(DnsQueryCname::Cname);
            }
            DnsQueryCname::Cname => (),
        }
    }
}

/// Empty if there is no protocol.
pub fn dns_query_question_for_protocol(
    q: &DnsQuery,
    protocol: impl Into<Option<DnsProtocol>>,
) -> DnsQuestion {
    if let Some(p) = q.question_bypass.get() {
        return p.question();
    }

    match protocol.into() {
        Some(DnsProtocol::Dns) => q.question_idna.borrow().clone(),
        Some(DnsProtocol::Mdns | DnsProtocol::Llmnr) => q.question_utf8.borrow().clone(),
        None => DnsQuestion::default(),
    }
}

/// What was asked for, for humans.
pub fn dns_query_string(q: &DnsQuery) -> Option<String> {
    if let Some(p) = q.question_bypass.get() {
        return dns_question_first_name(&p.question()).map(str::to_owned);
    }

    if let Some(s) = &*q.request_address_string.borrow() {
        return Some(s.clone());
    }

    if q.request_address_valid.get()
        && let Some(a) = q.request_address.get()
    {
        let s = in_addr_to_string(a);
        q.request_address_string.replace(Some(s.clone()));
        return Some(s);
    }

    dns_question_first_name(&q.question_utf8.borrow())
        .or(dns_question_first_name(&q.question_idna.borrow()))
        .map(str::to_owned)
}

pub fn dns_query_fully_authenticated(q: &DnsQuery) -> bool {
    q.answer_query_flags.get() & SD_RESOLVED_AUTHENTICATED != 0
        && !q.previous_redirect_unauthenticated.get()
}

pub fn dns_query_fully_confidential(q: &DnsQuery) -> bool {
    q.answer_query_flags.get() & SD_RESOLVED_CONFIDENTIAL != 0
        && !q.previous_redirect_non_confidential.get()
}

pub fn dns_query_fully_authoritative(q: &DnsQuery) -> bool {
    // SD_RESOLVED_SYNTHETIC is reset with each redirect, hence the explicit check.
    if q.answer_query_flags.get() & SD_RESOLVED_SYNTHETIC != 0
        && !q.previous_redirect_non_synthetic.get()
    {
        return true;
    }

    // The flags SD_RESOLVED_FROM_* are merged on each redirect.
    q.answer_query_flags.get()
        & SD_RESOLVED_FROM_MASK
        & !(SD_RESOLVED_FROM_TRUST_ANCHOR | SD_RESOLVED_FROM_ZONE)
        == 0
}

/// Checks the flags that a client gave us, and returns the ones to use. A method that knows more than the common ones has them in
/// `ok`. No protocol at all means all of them, so that clients do not have to know which there are.
pub fn validate_and_mangle_query_flags(
    manager: &Manager,
    mut flags: u64,
    name: Option<&str>,
    ok: u64,
) -> Result<u64> {
    if flags
        & !(SD_RESOLVED_PROTOCOLS_ALL
            | SD_RESOLVED_NO_CNAME
            | SD_RESOLVED_NO_VALIDATE
            | SD_RESOLVED_NO_SYNTHESIZE
            | SD_RESOLVED_NO_CACHE
            | SD_RESOLVED_NO_ZONE
            | SD_RESOLVED_NO_TRUST_ANCHOR
            | SD_RESOLVED_NO_NETWORK
            | SD_RESOLVED_NO_STALE
            | SD_RESOLVED_RELAX_SINGLE_LABEL
            | ok)
        != 0
    {
        return Err(Errno::EINVAL);
    }

    if flags & SD_RESOLVED_PROTOCOLS_ALL == 0 {
        flags |= SD_RESOLVED_PROTOCOLS_ALL;
    }

    // Imply SD_RESOLVED_NO_SEARCH if permitted and name is dot suffixed.
    if ok & SD_RESOLVED_NO_SEARCH != 0
        && name.is_some_and(|name| dns_name_dot_suffixed(name).unwrap_or(false))
    {
        flags |= SD_RESOLVED_NO_SEARCH;
    }

    let refused = |type_| manager.refuse_record_types.contains(&type_);

    if refused(DNS_TYPE_A) && refused(DNS_TYPE_AAAA) {
        flags |= ok & SD_RESOLVED_NO_ADDRESS;
    }

    if refused(DNS_TYPE_TXT) {
        flags |= ok & SD_RESOLVED_NO_TXT;
    }

    Ok(flags)
}

pub fn dns_query_reply_flags_make(q: &DnsQuery) -> u64 {
    sd_resolved_flags_make(
        q.answer_protocol.get(),
        q.answer_family.get(),
        dns_query_fully_authenticated(q),
        dns_query_fully_confidential(q),
    ) | q.answer_query_flags.get() & (SD_RESOLVED_FROM_MASK | SD_RESOLVED_SYNTHETIC)
}

#[cfg(test)]
#[path = "tests/dns_query.rs"]
mod tests;
