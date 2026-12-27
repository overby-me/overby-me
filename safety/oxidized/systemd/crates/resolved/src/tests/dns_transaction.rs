//! `src/resolve/test-dns-transaction.c`

use sd_dns::dns_answer::dns_answer_new;
use sd_dns::dns_packet::{DNS_PACKET_UNICAST_SIZE_MAX, dns_packet_append_opt};
use sd_dns::dns_question::{DnsQuestionFlags, dns_question_add, dns_question_new};
use sd_dns::dns_rr::DnsRData;

use super::*;
use crate::conf::ResolveConfigSource;
use crate::dns_cache::{DEFAULT_CACHE_MAX, dns_cache_size};
use crate::dns_scope::{
    DnsScopeOrigin, dns_scope_free, dns_scope_make_reply_packet, dns_scope_new,
};
use crate::dns_server::{DnsServerType, dns_server_new, dns_server_unlink};
use crate::dns_zone::{dns_zone_flush, dns_zone_put};

struct TransactionEnv {
    m: Manager,
    scope: Rc<DnsScope>,
    server: Rc<DnsServer>,
}

impl Drop for TransactionEnv {
    fn drop(&mut self) {
        dns_scope_free(&mut self.m, &self.scope);
        dns_server_unlink(&mut self.m, &self.server);
        if !std::thread::panicking() {
            assert!(self.m.dns_transactions.is_empty());
            assert_eq!(self.server.n_ref.get(), 0);
        }
    }
}

impl TransactionEnv {
    fn new(dnssec_mode: DnssecMode) -> Self {
        let mut m = Manager::new_for_test();
        m.dnssec_mode = Some(dnssec_mode);
        m.enable_cache = DnsCacheMode::Yes;
        m.cache_max[DnsProtocol::Dns as usize] = DEFAULT_CACHE_MAX;

        let origin = DnsScopeOrigin::Global;
        let scope = dns_scope_new(&mut m, origin, None, None, DnsProtocol::Dns, AF_INET).unwrap();
        assert_eq!(scope.dnssec_mode.get(), dnssec_mode);

        let server = dns_server_new(
            &mut m,
            DnsServerType::System,
            None,
            None,
            Ipv4Addr::new(192, 0, 2, 1).into(),
            53,
            0,
            None,
            ResolveConfigSource::Dbus,
        )
        .unwrap();
        Self { m, scope, server }
    }

    fn set_level(&self, level: DnsServerFeatureLevel) {
        self.server.verified_feature_level.set(Some(level));
        self.server.possible_feature_level.set(level);
    }

    fn cache_size(&self) -> usize {
        dns_cache_size(&self.scope.cache.borrow())
    }

    /// The transaction was kept for us to look at it.
    fn release(&mut self, t: &Rc<DnsTransaction>) {
        t.block_gc.set(t.block_gc.get() - 1);
        assert!(!dns_transaction_gc(&mut self.m, t));
    }

    fn append_opt(p: &mut DnsPacket, edns0_do: bool) {
        let size = DNS_PACKET_UNICAST_SIZE_MAX as u16;
        dns_packet_append_opt(p, size, edns0_do, false, None, DNS_RCODE_SUCCESS).unwrap();
    }

    /// The query of a client as the stub hands it on: extracted, and with an OPT record that has this DO bit.
    fn make_bypass_packet(key: &DnsResourceKey, edns0_do: bool) -> Rc<DnsPacket> {
        let mut p = dns_packet_new_query(DnsProtocol::Dns, 0, false).unwrap();
        dns_packet_append_key(&mut p, key, DnsAnswerFlags::empty()).unwrap();
        p.set_qdcount(1);
        Self::append_opt(&mut p, edns0_do);
        dns_packet_extract(&p).unwrap();
        assert_eq!(dns_packet_do(&p), edns0_do);
        Rc::new(p)
    }

    /// A transaction whose query was sent at this feature level, and the reply to it: one A record without signature, and an OPT
    /// record, with DO if the query had it. With `bypass_do` it is a client's query with that DO bit, which is not changed, so that the
    /// feature level is only about the server then.
    fn setup_sent(
        &mut self,
        level: DnsServerFeatureLevel,
        bypass_do: Option<bool>,
    ) -> (Rc<DnsTransaction>, Rc<DnsPacket>) {
        let sent_do = bypass_do.unwrap_or(level.is_dnssec());
        let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "www.example.com");

        // The auxiliary transactions fail at once, since the manager has no links. They would not use the network either way.
        let bypass = bypass_do.map(|b| Self::make_bypass_packet(&key, b));
        let regular = bypass.is_none().then_some(&key);
        let flags = SD_RESOLVED_NO_NETWORK;
        let t =
            dns_transaction_new(&mut self.m, &self.scope, regular, bypass.as_ref(), flags).unwrap();
        t.block_gc.set(t.block_gc.get() + 1);

        // What dns_transaction_pick_server() and dns_transaction_prepare() would have done.
        t.server.set(Some(dns_server_ref(&self.server)));
        t.n_picked_servers.set(1);
        t.current_feature_level.set(Some(level));
        t.state.set(DnsTransactionState::Pending);
        t.n_attempts.set(1);

        dns_transaction_make_packet(&mut self.m, &t).unwrap();
        dns_transaction_adjust_opt(&self.m, &t, &self.server, level).unwrap();
        assert_eq!(t.sent.get().unwrap().id(), t.id.get());

        let rr = DnsResourceRecord::new(key.clone(), DnsRData::A(Ipv4Addr::new(192, 0, 2, 2)));
        rr.ttl.set(3600);

        let mut question = dns_question_new(1);
        dns_question_add(&mut question, &key, DnsQuestionFlags::empty()).unwrap();

        let mut answer = dns_answer_new(1);
        let none = DnsAnswerFlags::empty();
        dns_answer_add(&mut answer, &Rc::new(rr), 0, none, None).unwrap();

        let mut reply = dns_scope_make_reply_packet(
            &self.scope,
            t.id.get(),
            DNS_RCODE_SUCCESS,
            &question,
            &answer,
            &DnsAnswer::default(),
            false,
        )
        .unwrap();
        if bypass_do.is_some() || level.is_edns0() {
            Self::append_opt(&mut reply, sent_do);
        }
        reply.ipproto = libc::IPPROTO_UDP;
        reply.family = AF_INET;
        reply.sender = Some(self.server.address);

        (t, Rc::new(reply))
    }
}

/// Feeds a reply without signature to a transaction that was sent at this feature level, to a server that is at that level. Unless
/// `server_incapable`, nothing says that the server does not do DNSSEC, which is what lost packets leave behind.
fn process_unsigned_reply(
    dnssec_mode: DnssecMode,
    level: DnsServerFeatureLevel,
    bypass_do: Option<bool>,
    server_incapable: bool,
) -> (TransactionEnv, Rc<DnsTransaction>) {
    let mut env = TransactionEnv::new(dnssec_mode);
    env.set_level(level);
    env.server.packet_rrsig_missing.set(server_incapable);
    assert_eq!(
        dns_server_dnssec_supported(&env.m, &env.server),
        !server_incapable
    );

    let (t, reply) = env.setup_sent(level, bypass_do);
    dns_transaction_process_reply(&mut env.m, &t, &reply, false);
    (env, t)
}

#[test]
fn dns_transaction_process_reply_no_do_allow_downgrade() {
    let level = DnsServerFeatureLevel::Tcp;
    let (mut env, t) = process_unsigned_reply(DnssecMode::AllowDowngrade, level, None, false);

    // Accepted as unsigned, without auxiliary lookups, and without blaming the server.
    assert_eq!(t.state.get(), DnsTransactionState::Success);
    let incompatible = Some(DnssecResult::IncompatibleServer);
    assert_eq!(t.answer_dnssec_result.get(), incompatible);
    assert!(!t.is_authenticated());
    assert!(t.dnssec_transactions.is_empty());
    assert_eq!(t.answer.borrow().len(), 1);
    assert!(!env.server.warned_downgrade.get());

    // But not cached, as later lookups may go out with DO again before the cache is flushed.
    assert_eq!(env.cache_size(), 0);

    env.release(&t);
}

#[test]
fn dns_transaction_process_reply_no_do_strict() {
    let level = DnsServerFeatureLevel::Tcp;
    let (mut env, t) = process_unsigned_reply(DnssecMode::Yes, level, None, false);

    // Still validated, so it fails on the DS lookup this needs, not on the server.
    assert_eq!(t.state.get(), DnsTransactionState::DnssecFailed);
    let failed = Some(DnssecResult::FailedAuxiliary);
    assert_eq!(t.answer_dnssec_result.get(), failed);
    assert!(!t.is_authenticated());

    env.release(&t);
}

#[test]
fn dns_transaction_process_reply_do_allow_downgrade() {
    let level = DnsServerFeatureLevel::Do;
    let (mut env, t) = process_unsigned_reply(DnssecMode::AllowDowngrade, level, None, false);

    // Sent with DO, so the reply is validated as usual: the DS lookup is requested, and fails here.
    assert_eq!(t.state.get(), DnsTransactionState::DnssecFailed);
    let failed = Some(DnssecResult::FailedAuxiliary);
    assert_eq!(t.answer_dnssec_result.get(), failed);
    assert!(!t.dnssec_transactions.is_empty());
    assert!(dns_server_dnssec_supported(&env.m, &env.server));

    env.release(&t);
}

#[test]
fn dns_transaction_process_reply_no_do_incapable_server() {
    let level = DnsServerFeatureLevel::Tcp;
    let (mut env, t) = process_unsigned_reply(DnssecMode::AllowDowngrade, level, None, true);

    // Same outcome, but this time the server is to blame, and the downgrade notice is due.
    assert_eq!(t.state.get(), DnsTransactionState::Success);
    let incompatible = Some(DnssecResult::IncompatibleServer);
    assert_eq!(t.answer_dnssec_result.get(), incompatible);
    assert!(env.server.warned_downgrade.get());

    // Cached too, later lookups cannot be validated either.
    assert!(env.cache_size() > 0);

    env.release(&t);
}

#[test]
fn dns_transaction_process_reply_no_do_server_back_at_do() {
    let mut env = TransactionEnv::new(DnssecMode::AllowDowngrade);
    env.set_level(DnsServerFeatureLevel::Do);

    // A query sent below DO while the server was degraded, whose reply arrives once the server is back at DO, e.g. because the
    // grace period ended in between.
    let (t, reply) = env.setup_sent(DnsServerFeatureLevel::Edns0, None);
    dns_transaction_process_reply(&mut env.m, &t, &reply, false);

    // Accepted as unsigned, as it cannot be validated, but not cached, as later lookups go out with DO and get validated.
    assert_eq!(t.state.get(), DnsTransactionState::Success);
    let incompatible = Some(DnssecResult::IncompatibleServer);
    assert_eq!(t.answer_dnssec_result.get(), incompatible);
    let level = dns_server_possible_feature_level(&mut env.m, &env.server);
    assert_eq!(level, DnsServerFeatureLevel::Do);
    assert_eq!(env.cache_size(), 0);

    env.release(&t);
}

#[test]
fn dns_transaction_process_reply_bypass_do_degraded_server() {
    // A client query with DO, passed on as is to a server that packet loss degraded below DO.
    let level = DnsServerFeatureLevel::Edns0;
    let mode = DnssecMode::AllowDowngrade;
    let (mut env, t) = process_unsigned_reply(mode, level, Some(true), false);

    // The query went out with DO whatever the server is at, so the reply is validated as usual: the DS lookup is requested, and
    // fails here.
    assert_eq!(t.state.get(), DnsTransactionState::DnssecFailed);
    let failed = Some(DnssecResult::FailedAuxiliary);
    assert_eq!(t.answer_dnssec_result.get(), failed);
    assert!(!t.dnssec_transactions.is_empty());
    assert!(dns_server_dnssec_supported(&env.m, &env.server));

    env.release(&t);
}

#[test]
fn dns_transaction_process_reply_bypass_no_do() {
    // A client query without DO, passed on as is to a server that is at DO.
    let level = DnsServerFeatureLevel::Do;
    let mode = DnssecMode::AllowDowngrade;
    let (mut env, t) = process_unsigned_reply(mode, level, Some(false), false);

    // The query went out without DO whatever the server is at, so the reply is accepted as unsigned, without auxiliary lookups, and
    // without blaming the server.
    assert_eq!(t.state.get(), DnsTransactionState::Success);
    let incompatible = Some(DnssecResult::IncompatibleServer);
    assert_eq!(t.answer_dnssec_result.get(), incompatible);
    assert!(!t.is_authenticated());
    assert!(t.dnssec_transactions.is_empty());
    assert!(dns_server_dnssec_supported(&env.m, &env.server));
    assert!(!env.server.warned_downgrade.get());

    // But not cached, as later lookups would go out with DO and get validated.
    assert_eq!(env.cache_size(), 0);

    env.release(&t);
}

#[test]
fn dns_transaction_process_reply_do_cached_auxiliary() {
    let mut env = TransactionEnv::new(DnssecMode::AllowDowngrade);
    env.set_level(DnsServerFeatureLevel::Do);

    // The DS lookup the reply needs, already answered from the cache on a retry, so that server and feature level are still those of
    // an earlier attempt that went out below DO.
    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_DS, "www.example.com");
    let flags = SD_RESOLVED_NO_NETWORK;
    let aux = dns_transaction_new(&mut env.m, &env.scope, Some(&key), None, flags).unwrap();
    aux.block_gc.set(aux.block_gc.get() + 1);
    aux.server.set(Some(dns_server_ref(&env.server)));
    aux.current_feature_level
        .set(Some(DnsServerFeatureLevel::Tcp));
    aux.answer_source.set(Some(DnsTransactionSource::Cache));
    aux.answer_rcode.set(DNS_RCODE_SUCCESS);
    aux.state.set(DnsTransactionState::Success);

    let (t, reply) = env.setup_sent(DnsServerFeatureLevel::Do, None);
    dns_transaction_process_reply(&mut env.m, &t, &reply, false);

    // The stale feature level of the auxiliary transaction must not turn off validation.
    assert!(t.dnssec_transactions.contains(&aux));
    let incompatible = Some(DnssecResult::IncompatibleServer);
    assert_ne!(t.answer_dnssec_result.get(), incompatible);
    assert!(!t.is_authenticated());

    env.release(&t);
    env.release(&aux);
}

// The rest is not in C: how several queries of mDNS go out in one packet.

struct MdnsEnv {
    m: Manager,
    scope: Rc<DnsScope>,
    transactions: Vec<Rc<DnsTransaction>>,
}

impl MdnsEnv {
    fn new() -> Self {
        let mut m = Manager::new_for_test();
        m.enable_cache = DnsCacheMode::Yes;
        let link = Rc::new(Link::with_defaults(4711));
        let (origin, protocol) = (DnsScopeOrigin::Link, DnsProtocol::Mdns);
        let scope = DnsScope::with_defaults(origin, Some(&link), None, protocol, AF_INET);
        scope.cache.borrow_mut().cache_max = DEFAULT_CACHE_MAX;
        Self {
            m,
            scope: Rc::new(scope),
            transactions: Vec::new(),
        }
    }

    /// One that waits to be sent, since `next_attempt_after` is in the past or in the future.
    fn pending(&mut self, type_: u16, name: &str, now: bool) -> Rc<DnsTransaction> {
        let key = dns_resource_key_new(DNS_CLASS_IN, type_, name);
        let t = dns_transaction_new(&mut self.m, &self.scope, Some(&key), None, 0).unwrap();
        t.block_gc.set(1);
        t.state.set(DnsTransactionState::Pending);
        t.next_attempt_after
            .set(if now { 0 } else { USEC_INFINITY });
        self.transactions.push(t.clone());
        t
    }

    fn put_ptr(&self, name: &str, target: &str) {
        self.put_shared(DNS_TYPE_PTR, name, DnsRData::Ptr(target.into()));
    }

    /// Into the cache.
    fn put_shared(&self, type_: u16, name: &str, rdata: DnsRData) {
        let key = dns_resource_key_new(DNS_CLASS_IN, type_, name);
        let rr = DnsResourceRecord::new(key, rdata);
        rr.ttl.set(120);
        let mut answer = dns_answer_new(1);
        let flags = DnsAnswerFlags::CACHEABLE | DnsAnswerFlags::SHARED_OWNER;
        dns_answer_add(&mut answer, &Rc::new(rr), 0, flags, None).unwrap();
        dns_cache_put(
            &mut self.scope.cache.borrow_mut(),
            DnsCacheMode::Yes,
            DnsProtocol::Mdns,
            None,
            DNS_RCODE_SUCCESS,
            &answer,
            None,
            0,
            None,
            u32::MAX,
            Some(Ipv4Addr::new(192, 0, 2, 9).into()),
            0,
        )
        .unwrap();
    }

    fn sent(&mut self, t: &Rc<DnsTransaction>) -> Rc<DnsPacket> {
        dns_transaction_make_packet(&mut self.m, t).unwrap();
        t.sent.get().unwrap()
    }
}

impl Drop for MdnsEnv {
    fn drop(&mut self) {
        for t in std::mem::take(&mut self.transactions) {
            t.block_gc.set(0);
            dns_transaction_gc(&mut self.m, &t);
        }
        if !std::thread::panicking() {
            assert!(self.m.dns_transactions.is_empty());
            assert!(self.scope.transactions.is_empty());
            assert!(self.scope.transactions_by_key.borrow().is_empty());
        }
    }
}

fn questions(p: &DnsPacket) -> Vec<(String, u16)> {
    dns_packet_extract(p).unwrap();
    let question = p.question();
    question
        .keys()
        .map(|k| (k.name().to_owned(), k.type_))
        .collect()
}

#[test]
fn mdns_queries_are_merged() {
    let mut env = MdnsEnv::new();
    let t = env.pending(DNS_TYPE_A, "one.local", true);
    let second = env.pending(DNS_TYPE_AAAA, "two.local", true);
    // The same key once more, but with a transaction of its own.
    let same = env.pending(DNS_TYPE_A, "one.local", true);
    let later = env.pending(DNS_TYPE_A, "later.local", false);

    let p = env.sent(&t);
    assert_eq!(p.qdcount(), 2);
    assert_eq!((p.ancount(), p.nscount(), p.tc()), (0, 0, false));
    let expected = [("one.local", DNS_TYPE_A), ("two.local", DNS_TYPE_AAAA)]
        .map(|(name, type_)| (name.to_owned(), type_));
    assert_eq!(questions(&p), expected);

    // Those that went out with the first one are not sent again soon.
    for t in [&second, &same] {
        assert_eq!(t.n_attempts.get(), 1);
        assert!(t.timeout_event_source.get().is_some());
        let next = t.next_attempt_after.get();
        assert!(next > env.m.now(CLOCK_BOOTTIME) && next != USEC_INFINITY);
    }
    assert_eq!(later.n_attempts.get(), 0);
    assert!(later.timeout_event_source.get().is_none());
}

/// One of the others is answered by the cache meanwhile, which may free any of them.
#[test]
fn mdns_query_is_completed_while_merging() {
    let mut env = MdnsEnv::new();
    let t = env.pending(DNS_TYPE_A, "one.local", true);
    let other = env.pending(DNS_TYPE_PTR, "_http._tcp.local", true);
    env.put_ptr("_http._tcp.local", "a._http._tcp.local");

    let p = env.sent(&t);
    assert_eq!(other.state.get(), DnsTransactionState::Success);
    assert_eq!(other.answer.borrow().len(), 1);
    assert_eq!(questions(&p), [("one.local".to_owned(), DNS_TYPE_A)]);
}

#[test]
fn mdns_known_answers() {
    let mut env = MdnsEnv::new();
    let t = env.pending(DNS_TYPE_PTR, "_http._tcp.local", true);
    env.put_ptr("_http._tcp.local", "a._http._tcp.local");
    env.put_ptr("_http._tcp.local", "b._http._tcp.local");
    let p = env.sent(&t);
    assert_eq!((p.qdcount(), p.ancount(), p.tc()), (1, 2, false));
    assert!(p.more().is_none());

    // These are too many for one packet. All but the last one tell that there is more.
    let n = 100;
    for i in 0..n {
        let rdata = DnsRData::Txt(vec![vec![i as u8; 250]; 4]);
        env.put_shared(DNS_TYPE_TXT, "_http._tcp.local", rdata);
    }
    let mut p = env.sent(&t);
    assert_eq!(p.qdcount(), 1);
    let (mut packets, mut answers) = (1, usize::from(p.ancount()));
    while let Some(more) = p.more() {
        assert!(p.tc());
        packets += 1;
        answers += usize::from(more.ancount());
        assert_eq!(more.qdcount(), 0);
        p = more;
    }
    assert!(!p.tc());
    assert!(packets > 1);
    assert_eq!(answers, n + 2);

    // For what only one host can have there is nothing to be known.
    let t = env.pending(DNS_TYPE_A, "one.local", true);
    env.transactions[0].next_attempt_after.set(USEC_INFINITY);
    let p = env.sent(&t);
    assert_eq!((p.qdcount(), p.ancount()), (1, 0));
}

/// A probe has the records that we want to own in the authority section.
#[test]
fn mdns_probe() {
    let mut env = MdnsEnv::new();
    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "host.local");
    let address = Ipv4Addr::new(192, 0, 2, 7);
    let rr = Rc::new(DnsResourceRecord::new(key, DnsRData::A(address)));
    let scope = env.scope.clone();
    dns_zone_put(&mut env.m, &scope.zone, &scope, &rr, false).unwrap();

    let t = env.pending(DNS_TYPE_ANY, "host.local", true);
    let p = env.sent(&t);
    assert_eq!((p.qdcount(), p.ancount(), p.nscount()), (1, 0, 1));
    assert_eq!(questions(&p), [("host.local".to_owned(), DNS_TYPE_ANY)]);
    let answer = p.answer();
    let item = answer.iter().next().unwrap();
    assert_eq!(item.rr.address(), Some(address.into()));
    assert!(item.flags.contains(DnsAnswerFlags::SECTION_AUTHORITY));

    dns_zone_flush(&mut env.m, &scope.zone);
}
