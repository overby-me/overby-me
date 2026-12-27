//! `src/resolve/test-dns-query.c`, and at the end tests of our own for what it leaves out.

use std::net::UdpSocket;

use sd_dns::dns_answer::{dns_answer_add, dns_answer_size};
use sd_dns::dns_packet::{
    DNS_PACKET_SIZE_MAX, dns_packet_append_opt, dns_packet_append_question, dns_packet_append_rr,
    dns_packet_extract, dns_packet_make_flags, dns_packet_new, dns_packet_new_from_data,
    dns_packet_new_query, dns_packet_validate_query,
};
use sd_dns::dns_question::DnsQuestionFlags;
use sd_dns::dns_rr::{DnsRData, dns_resource_key_new, dns_resource_record_new_full};
use sd_dns::dns_type::{DNS_CLASS_IN, DNS_TYPE_CNAME, DNS_TYPE_DNAME};

use super::*;
use crate::conf::ResolveConfigSource;
use crate::dns_scope::{DnsScopeOrigin, dns_scope_free, dns_scope_new};
use crate::dns_search_domain::{DnsSearchDomainType, dns_search_domain_new};
use crate::dns_server::{DnsServerType, dns_server_new, dns_server_unref};
use crate::link::link_new;

fn address(name: &str, convert_idna: bool) -> DnsQuestion {
    dns_question_new_address(AF_INET, name, convert_idna).unwrap()
}

/// Without it nothing is converted, and C does not compile these tests.
fn has_libidn2() -> bool {
    let r = sd_dns::idn_util::dlopen_idn(LOG_DEBUG);
    if r.is_err() {
        eprintln!("skipped: no libidn2.so.0");
    }
    r.is_ok()
}

fn none() -> DnsQuestion {
    DnsQuestion::default()
}

fn key(type_: u16, name: &str) -> Rc<DnsResourceKey> {
    dns_resource_key_new(DNS_CLASS_IN, type_, name)
}

fn two_keys(a: &str, aaaa: &str) -> DnsQuestion {
    let mut question = dns_question_new(2);
    for k in [key(DNS_TYPE_A, a), key(DNS_TYPE_AAAA, aaaa)] {
        dns_question_add(&mut question, &k, DnsQuestionFlags::empty()).unwrap();
    }
    question
}

fn query_packet(question: &DnsQuestion) -> Rc<DnsPacket> {
    let mut p = dns_packet_new_query(DnsProtocol::Dns, 0, false).unwrap();
    dns_packet_append_question(&mut p, question).unwrap();
    p.set_qdcount(dns_question_size(question) as u16);
    dns_packet_extract(&p).unwrap();
    Rc::new(p)
}

#[test]
fn dns_query_new_single_question() {
    let mut m = Manager::new_for_test();
    let q = dns_query_new(
        &mut m,
        &address("www.example.com", false),
        &none(),
        None,
        1,
        0,
    )
    .unwrap();
    dns_query_free(&mut m, &q);
    assert!(m.dns_queries.is_empty());
}

#[test]
fn dns_query_new_multi_question_same_domain() {
    let mut m = Manager::new_for_test();
    let question = two_keys("www.example.com", "www.example.com");
    let q = dns_query_new(&mut m, &question, &none(), None, 1, 0).unwrap();
    dns_query_free(&mut m, &q);
}

#[test]
fn dns_query_new_multi_question_different_domain() {
    let mut m = Manager::new_for_test();
    let question = two_keys("ns1.example.com", "ns2.example.com");
    let r = dns_query_new(&mut m, &question, &none(), None, 1, 0);
    assert_eq!(r.err(), Some(Errno::EINVAL));
}

#[test]
fn dns_query_new_same_utf8_and_idna() {
    if !has_libidn2() {
        return;
    }
    let mut m = Manager::new_for_test();
    let q_utf8 = address("www.\u{1F631}.com", false);
    let q_idna = address("www.\u{1F631}.com", true);
    let q = dns_query_new(&mut m, &q_utf8, &q_idna, None, 1, 0).unwrap();
    dns_query_free(&mut m, &q);
}

#[test]
fn dns_query_new_different_utf8_and_idna() {
    if !has_libidn2() {
        return;
    }
    let mut m = Manager::new_for_test();
    let q_utf8 = address("www.\u{1F631}.com", false);
    let q_idna = address("www.\u{1F3BC}.com", true);
    let q = dns_query_new(&mut m, &q_utf8, &q_idna, None, 1, 0).unwrap();
    dns_query_free(&mut m, &q);
}

#[test]
fn dns_query_new_bypass_ok() {
    let mut m = Manager::new_for_test();
    let packet = query_packet(&address("www.example.com", false));
    let q = dns_query_new(&mut m, &none(), &none(), Some(&packet), 1, 0).unwrap();
    dns_query_free(&mut m, &q);
}

#[test]
fn dns_query_new_bypass_conflict() {
    let mut m = Manager::new_for_test();
    let packet = query_packet(&address("www.example.com", false));
    let extra_q = address("www.example.com", false);
    let r = dns_query_new(&mut m, &extra_q, &none(), Some(&packet), 1, 0);
    assert_eq!(r.err(), Some(Errno::EINVAL));
}

#[test]
fn dns_query_new_too_many_questions() {
    let mut m = Manager::new_for_test();
    let question = address("www.example.com", false);
    let queries: Vec<_> = (0..2048)
        .map(|_| dns_query_new(&mut m, &question, &none(), None, 1, 0).unwrap())
        .collect();

    let r = dns_query_new(&mut m, &question, &none(), None, 1, 0);
    assert_eq!(r.err(), Some(Errno::EBUSY));

    for q in queries {
        dns_query_free(&mut m, &q);
    }
    assert!(m.dns_queries.is_empty());
}

#[test]
fn dns_query_make_auxiliary() {
    let mut m = Manager::new_for_test();
    let [q1, q2, q3] = ["www.example.com", "www.example.net", "www.example.org"]
        .map(|name| dns_query_new(&mut m, &address(name, false), &none(), None, 1, 0).unwrap());

    super::dns_query_make_auxiliary(&q2, &q1).unwrap();
    super::dns_query_make_auxiliary(&q3, &q1).unwrap();

    let auxiliary = q1.auxiliary_queries.to_vec();
    assert_eq!(auxiliary.len(), 2);
    assert!(Rc::ptr_eq(&auxiliary[0], &q3));
    assert!(Rc::ptr_eq(&auxiliary[1], &q2));

    assert!(q2.auxiliary_for.is(&q1));
    assert!(q3.auxiliary_for.is(&q1));

    // The others are freed with the one that they are for.
    dns_query_free(&mut m, &q3);
    assert_eq!(q1.auxiliary_queries.len(), 1);
    dns_query_free(&mut m, &q1);
    assert!(m.dns_queries.is_empty());
}

/// A query that succeeded with these records.
fn answered(
    m: &mut Manager,
    question_utf8: &DnsQuestion,
    question_idna: &DnsQuestion,
    flags: u64,
    records: &[(u16, &str, DnsRData)],
) -> Rc<DnsQuery> {
    let q = dns_query_new(m, question_utf8, question_idna, None, 1, 0).unwrap();
    q.state.set(DnsTransactionState::Success);
    q.answer_protocol.set(Some(DnsProtocol::Dns));
    q.answer_family.set(AF_INET);
    q.answer_query_flags.set(flags);
    for (type_, name, rdata) in records {
        let rr = dns_resource_record_new_full(DNS_CLASS_IN, *type_, *name, rdata.clone());
        rr.ttl.set(3600);
        dns_answer_add(&mut q.answer.borrow_mut(), &rr, 1, Default::default(), None).unwrap();
    }
    q
}

fn a() -> DnsRData {
    DnsRData::A(Ipv4Addr::new(192, 168, 1, 127))
}

fn name(target: &str) -> DnsRData {
    DnsRData::Ptr(target.into())
}

fn assert_contains(question: &RefCell<DnsQuestion>, name: &str) {
    assert_eq!(
        dns_question_contains_key(&question.borrow(), &key(DNS_TYPE_A, name)),
        Ok(true)
    );
}

/// How many keys each of the questions has: those collected, UTF-8, IDNA.
fn sizes(q: &DnsQuery) -> [usize; 3] {
    [&q.collected_questions, &q.question_utf8, &q.question_idna]
        .map(|question| dns_question_size(&question.borrow()))
}

#[test]
fn dns_query_process_cname_one_null() {
    let mut m = Manager::new_for_test();
    let question = address("www.example.com", false);
    let q = dns_query_new(&mut m, &none(), &question, None, 1, 0).unwrap();
    assert_eq!(
        dns_query_process_cname_one(&mut m, &q),
        Ok(DnsQueryCname::Match)
    );
    dns_query_free(&mut m, &q);
}

#[test]
fn dns_query_process_cname_one_success_exact_match() {
    let mut m = Manager::new_for_test();
    let question = address("www.example.com", false);
    let q = answered(
        &mut m,
        &none(),
        &question,
        0,
        &[(DNS_TYPE_A, "www.example.com", a())],
    );
    assert_eq!(
        dns_query_process_cname_one(&mut m, &q),
        Ok(DnsQueryCname::Match)
    );
    assert_eq!(q.n_cname_redirects.get(), 0);
    dns_query_free(&mut m, &q);
}

#[test]
fn dns_query_process_cname_one_success_no_match() {
    let mut m = Manager::new_for_test();
    let question = address("www.example.com", false);
    let q = answered(
        &mut m,
        &none(),
        &question,
        0,
        &[(DNS_TYPE_A, "tmp.example.com", a())],
    );
    assert_eq!(
        dns_query_process_cname_one(&mut m, &q),
        Ok(DnsQueryCname::NoMatch)
    );
    assert_eq!(q.n_cname_redirects.get(), 0);
    dns_query_free(&mut m, &q);
}

#[test]
fn dns_query_process_cname_one_success_match_cname() {
    let mut m = Manager::new_for_test();
    let question = address("www.example.com", false);
    let q = answered(
        &mut m,
        &none(),
        &question,
        SD_RESOLVED_FROM_NETWORK,
        &[(DNS_TYPE_CNAME, "www.example.com", name("example.com"))],
    );
    assert_eq!(
        dns_query_process_cname_one(&mut m, &q),
        Ok(DnsQueryCname::Cname)
    );

    assert!(!dns_query_fully_authenticated(&q));
    assert!(!dns_query_fully_confidential(&q));
    assert!(!dns_query_fully_authoritative(&q));

    assert_ne!(q.flags.get() & SD_RESOLVED_NO_SEARCH, 0);
    assert_eq!(q.n_cname_redirects.get(), 1);

    assert_eq!(sizes(&q), [1, 0, 1]);
    assert_contains(&q.collected_questions, "www.example.com");
    assert_contains(&q.question_idna, "example.com");
    dns_query_free(&mut m, &q);
}

#[test]
fn dns_query_process_cname_one_success_flags() {
    let mut m = Manager::new_for_test();
    let question = address("www.example.com", false);
    let q = answered(
        &mut m,
        &none(),
        &question,
        SD_RESOLVED_FROM_NETWORK
            | SD_RESOLVED_AUTHENTICATED
            | SD_RESOLVED_CONFIDENTIAL
            | SD_RESOLVED_SYNTHETIC,
        &[(DNS_TYPE_CNAME, "www.example.com", name("example.com"))],
    );
    assert_eq!(
        dns_query_process_cname_one(&mut m, &q),
        Ok(DnsQueryCname::Cname)
    );

    assert!(dns_query_fully_authenticated(&q));
    assert!(dns_query_fully_confidential(&q));
    assert!(dns_query_fully_authoritative(&q));
    dns_query_free(&mut m, &q);
}

#[test]
fn dns_query_process_cname_one_success_match_dname() {
    let mut m = Manager::new_for_test();
    let question = address("www.example.com", false);
    let q = answered(
        &mut m,
        &none(),
        &question,
        0,
        &[(DNS_TYPE_DNAME, "example.com", name("v2.example.com"))],
    );
    assert_eq!(
        dns_query_process_cname_one(&mut m, &q),
        Ok(DnsQueryCname::Cname)
    );
    assert_eq!(q.n_cname_redirects.get(), 1);

    assert_eq!(sizes(&q), [1, 0, 1]);
    assert_contains(&q.collected_questions, "www.example.com");
    assert_contains(&q.question_idna, "www.v2.example.com");
    dns_query_free(&mut m, &q);
}

#[test]
fn dns_query_process_cname_one_success_match_dname_utf8_same() {
    if !has_libidn2() {
        return;
    }
    let mut m = Manager::new_for_test();
    let q_utf8 = address("www.xn--tl8h.com", false);
    let q_idna = address("www.\u{1F3BC}.com", true);
    let q = answered(
        &mut m,
        &q_utf8,
        &q_idna,
        0,
        &[(DNS_TYPE_DNAME, "xn--tl8h.com", name("v2.xn--tl8h.com"))],
    );
    assert_eq!(
        dns_query_process_cname_one(&mut m, &q),
        Ok(DnsQueryCname::Cname)
    );
    assert_eq!(q.n_cname_redirects.get(), 1);

    assert_eq!(sizes(&q), [1, 1, 1]);
    assert_contains(&q.collected_questions, "www.xn--tl8h.com");
    assert_contains(&q.question_utf8, "www.v2.xn--tl8h.com");
    assert_contains(&q.question_idna, "www.v2.xn--tl8h.com");
    dns_query_free(&mut m, &q);
}

#[test]
fn dns_query_process_cname_one_success_match_dname_utf8_different() {
    if !has_libidn2() {
        return;
    }
    let mut m = Manager::new_for_test();
    let q_utf8 = address("www.\u{1F631}.com", false);
    let q_idna = address("www.\u{1F3BC}.com", true);
    let q = answered(
        &mut m,
        &q_utf8,
        &q_idna,
        0,
        &[(DNS_TYPE_DNAME, "xn--tl8h.com", name("v2.xn--tl8h.com"))],
    );
    assert_eq!(
        dns_query_process_cname_one(&mut m, &q),
        Ok(DnsQueryCname::Cname)
    );
    assert_eq!(q.n_cname_redirects.get(), 1);

    assert_eq!(sizes(&q), [2, 1, 1]);
    assert_contains(&q.collected_questions, "www.\u{1F631}.com");
    assert_contains(&q.collected_questions, "www.xn--tl8h.com");
    assert_contains(&q.question_utf8, "www.\u{1F631}.com");
    assert_contains(&q.question_idna, "www.v2.xn--tl8h.com");
    dns_query_free(&mut m, &q);
}

#[test]
fn dns_query_process_cname_many_success_match_multiple_cname() {
    let mut m = Manager::new_for_test();
    let question = address("www.example.com", false);
    let q = answered(
        &mut m,
        &none(),
        &question,
        SD_RESOLVED_FROM_NETWORK,
        &[
            (DNS_TYPE_A, "example.com", a()),
            (DNS_TYPE_CNAME, "www.example.com", name("tmp1.example.com")),
            (DNS_TYPE_CNAME, "tmp2.example.com", name("example.com")),
            (DNS_TYPE_CNAME, "tmp1.example.com", name("tmp2.example.com")),
        ],
    );
    assert_eq!(
        dns_query_process_cname_many(&mut m, &q),
        Ok(DnsQueryCname::Match)
    );

    assert!(!dns_query_fully_authenticated(&q));
    assert!(!dns_query_fully_confidential(&q));
    assert!(!dns_query_fully_authoritative(&q));

    assert_ne!(q.flags.get() & SD_RESOLVED_NO_SEARCH, 0);
    assert_eq!(q.n_cname_redirects.get(), 3);

    assert_eq!(sizes(&q), [3, 0, 1]);
    assert_contains(&q.collected_questions, "www.example.com");
    assert_contains(&q.collected_questions, "tmp1.example.com");
    assert_contains(&q.collected_questions, "tmp2.example.com");
    assert_contains(&q.question_idna, "example.com");
    dns_query_free(&mut m, &q);
}

#[test]
fn dns_query_string_question_utf8() {
    let mut m = Manager::new_for_test();
    let question = address("utf8.example.com", false);
    let q = dns_query_new(&mut m, &question, &none(), None, 1, 0).unwrap();
    assert_eq!(dns_query_string(&q).as_deref(), Some("utf8.example.com"));
    dns_query_free(&mut m, &q);
}

#[test]
fn dns_query_string_question_idna() {
    let mut m = Manager::new_for_test();
    let question = address("idna.example.com", false);
    let q = dns_query_new(&mut m, &none(), &question, None, 1, 0).unwrap();
    assert_eq!(dns_query_string(&q).as_deref(), Some("idna.example.com"));
    dns_query_free(&mut m, &q);
}

#[test]
fn dns_query_string_question_bypass() {
    let mut m = Manager::new_for_test();
    let packet = query_packet(&address("bypass.example.com", false));
    let q = dns_query_new(&mut m, &none(), &none(), Some(&packet), 1, 0).unwrap();
    assert_eq!(dns_query_string(&q).as_deref(), Some("bypass.example.com"));
    dns_query_free(&mut m, &q);
}

#[test]
fn dns_query_string_request_address() {
    let mut m = Manager::new_for_test();
    let question = address("www.example.com", false);
    let q = dns_query_new(&mut m, &question, &none(), None, 1, 0).unwrap();

    q.request_family.set(AF_INET);
    q.request_address.set(Some(Ipv4Addr::LOCALHOST.into()));
    q.request_address_valid.set(true);

    assert_eq!(dns_query_string(&q).as_deref(), Some("127.0.0.1"));
    dns_query_free(&mut m, &q);
}

#[derive(Clone, Copy)]
struct GoConfig {
    has_scope: bool,
    use_link: bool,
    use_bypass: bool,
    n_search_domains: usize,
}

const GO_CONFIG: GoConfig = GoConfig {
    has_scope: true,
    use_link: false,
    use_bypass: false,
    n_search_domains: 0,
};

const SEARCH_DOMAINS: [&str; 4] = ["local", "example.com", "org", "edu"];

/// The DNS server of a query. C has the queries sent to port 53 of the host, where we are not to send anything. This is a port of
/// our own, so that we can look at what arrives.
struct Server {
    socket: UdpSocket,
}

impl Server {
    fn new() -> Self {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket.set_nonblocking(true).unwrap();
        Self { socket }
    }

    fn receive(&self) -> Option<(DnsPacket, std::net::SocketAddr)> {
        let mut buffer = [0; 512];
        let (n, sender) = self.socket.recv_from(&mut buffer).ok()?;
        let p = dns_packet_new_from_data(DnsProtocol::Dns, buffer[..n].to_vec()).unwrap();
        assert_eq!(dns_packet_validate_query(&p), Ok(true));
        dns_packet_extract(&p).unwrap();
        Some((p, sender))
    }

    /// Returns the name that was asked for.
    fn receive_name(&self) -> Option<String> {
        let (p, _) = self.receive()?;
        dns_question_first_name(&p.question()).map(str::to_owned)
    }
}

struct GoEnvironment {
    m: Manager,
    q: Rc<DnsQuery>,
    scope: Option<Rc<DnsScope>>,
    server: Server,
    dns_server: Option<Rc<DnsServer>>,
}

impl GoEnvironment {
    fn new(cfg: GoConfig) -> Self {
        // Hooks of the host are none of our business. C sets $SYSTEMD_RESOLVED_HOOK, but we have other threads.
        let _ = crate::hook::USE_HOOKS.set(false);

        let mut m = Manager::new_for_test();
        let (protocol, family) = (DnsProtocol::Dns, AF_INET);
        let server = Server::new();

        let link = cfg.use_link.then(|| {
            let link = link_new(&mut m, 1).unwrap();
            // C has 0, for which no packet is small enough, and tries TCP.
            link.mtu.set(1500);
            link
        });
        let link = link.as_ref();
        let ifindex = i32::from(cfg.use_link);

        let scope = cfg.has_scope.then(|| {
            let origin = match link {
                Some(_) => DnsScopeOrigin::Link,
                None => DnsScopeOrigin::Global,
            };
            dns_scope_new(&mut m, origin, link, None, protocol, family).unwrap()
        });
        let dns_server = cfg.has_scope.then(|| {
            dns_server_new(
                &mut m,
                match link {
                    Some(_) => DnsServerType::Link,
                    None => DnsServerType::Fallback,
                },
                link,
                None,
                Ipv4Addr::LOCALHOST.into(),
                server.socket.local_addr().unwrap().port(),
                ifindex,
                Some("localhost"),
                ResolveConfigSource::Dbus,
            )
            .unwrap()
        });

        for domain in &SEARCH_DOMAINS[..cfg.n_search_domains] {
            let type_ = match link {
                Some(_) => DnsSearchDomainType::Link,
                None => DnsSearchDomainType::System,
            };
            dns_search_domain_new(&mut m, type_, link, None, domain).unwrap();
        }

        let mut flags = sd_resolved_flags_make(Some(protocol), family, false, false);
        let question = if cfg.n_search_domains > 0 {
            // Search domains trigger on single-label domains.
            flags &= !SD_RESOLVED_NO_SEARCH;
            address("berlin", false)
        } else {
            address("www.example.com", false)
        };

        let q = if cfg.use_bypass {
            let packet = query_packet(&question);
            flags |= SD_RESOLVED_NO_SEARCH;
            dns_query_new(&mut m, &none(), &none(), Some(&packet), ifindex, flags).unwrap()
        } else {
            dns_query_new(&mut m, &question, &question, None, ifindex, flags).unwrap()
        };

        Self {
            m,
            q,
            scope,
            server,
            dns_server,
        }
    }

    fn free(mut self) {
        let m = &mut self.m;
        dns_query_free(m, &self.q);
        assert!(m.dns_queries.is_empty());

        if let Some(scope) = &self.scope {
            assert!(scope.query_candidates.is_empty());
        }
        if let Some(server) = self.dns_server {
            dns_server_unref(m, server);
        }
        if let Some(scope) = &self.scope {
            dns_scope_free(m, scope);
        }
    }
}

fn exercise_dns_query_go(cfg: GoConfig, check_query: impl Fn(&DnsQuery, &Server)) {
    let mut env = GoEnvironment::new(cfg);
    assert_eq!(super::dns_query_go(&mut env.m, &env.q), Ok(true));
    // It is started once only.
    assert_eq!(super::dns_query_go(&mut env.m, &env.q), Ok(false));
    check_query(&env.q, &env.server);
    env.free();
}

fn check_query_no_servers(q: &DnsQuery, _: &Server) {
    assert_eq!(dns_answer_size(&q.answer.borrow()), 0);
    assert_eq!(q.answer_rcode.get(), DNS_RCODE_SUCCESS);
    assert_eq!(q.state.get(), DnsTransactionState::NoServers);
}

/// The manager has no link with an address, so that the scope for all links is not used at all.
fn check_query_network_down(q: &DnsQuery, server: &Server) {
    assert_eq!(q.state.get(), DnsTransactionState::NetworkDown);
    assert_eq!(q.answer_protocol.get(), Some(DnsProtocol::Dns));
    assert!(server.receive().is_none());
}

fn check_query_sent(q: &DnsQuery, server: &Server) {
    assert_eq!(q.state.get(), DnsTransactionState::Pending);
    assert_eq!(q.candidates.len(), 1);
    assert_eq!(q.candidates.first().unwrap().transactions.len(), 1);
    assert_eq!(server.receive_name().as_deref(), Some("www.example.com"));
}

#[test]
fn dns_query_go() {
    exercise_dns_query_go(GO_CONFIG, check_query_network_down);

    let mut cfg = GO_CONFIG;
    cfg.use_link = true;
    exercise_dns_query_go(cfg, check_query_sent);

    let mut cfg = GO_CONFIG;
    cfg.use_bypass = true;
    exercise_dns_query_go(cfg, check_query_network_down);

    let mut cfg = GO_CONFIG;
    cfg.has_scope = false;
    exercise_dns_query_go(cfg, check_query_no_servers);

    let mut cfg = GO_CONFIG;
    cfg.n_search_domains = 2;
    exercise_dns_query_go(cfg, |q, server| {
        check_query_network_down(q, server);
        // Both were tried.
        assert_eq!(q.answer_search_domain.get().unwrap().name, "example.com");
    });

    // Not in C.
    let mut cfg = GO_CONFIG;
    (cfg.use_link, cfg.use_bypass) = (true, true);
    exercise_dns_query_go(cfg, check_query_sent);
}

impl GoEnvironment {
    fn run_until(&mut self, condition: impl Fn(&Self) -> bool) {
        for _ in 0..1000 {
            if condition(self) {
                return;
            }
            sd_event::run(&mut self.m, 10 * USEC_PER_MSEC).unwrap();
        }
        panic!("nothing happened");
    }

    /// Waits for a query and answers it. Returns the name that was asked for.
    fn serve(&mut self, rcode: i32, records: &[(u16, &str, DnsRData)]) -> String {
        let received = RefCell::new(None);
        self.run_until(|e| {
            if let Some(r) = e.server.receive() {
                received.replace(Some(r));
            }
            received.borrow().is_some()
        });
        let (request, sender) = received.take().unwrap();

        let mut reply = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();
        dns_packet_append_question(&mut reply, &request.question()).unwrap();
        for (type_, name, rdata) in records {
            let rr = dns_resource_record_new_full(DNS_CLASS_IN, *type_, *name, rdata.clone());
            rr.ttl.set(3600);
            dns_packet_append_rr(&mut reply, &rr, Default::default()).unwrap();
        }
        if request.opt().is_some() {
            // Or else we are asked again without EDNS.
            dns_packet_append_opt(&mut reply, 1232, false, false, None, rcode).unwrap();
            reply.set_arcount(1);
        }
        reply.set_id(request.id());
        reply.set_flags(dns_packet_make_flags(
            true, 0, false, false, true, true, false, false, rcode,
        ));
        reply.set_qdcount(1);
        reply.set_ancount(records.len() as u16);
        self.server.socket.send_to(reply.data(), sender).unwrap();

        dns_question_first_name(&request.question())
            .unwrap()
            .to_owned()
    }
}

/// The next step after a query is complete is up to its owner.
fn on_complete(_: &mut Manager, q: &Rc<DnsQuery>) {
    q.request_family.set(q.request_family.get() + 1);
}

#[test]
fn search_domains_are_tried_in_turn() {
    let mut env = GoEnvironment::new(GoConfig {
        use_link: true,
        n_search_domains: 2,
        ..GO_CONFIG
    });
    let q = env.q.clone();
    q.complete.set(Some(on_complete));
    assert_eq!(super::dns_query_go(&mut env.m, &q), Ok(true));

    assert_eq!(env.serve(DNS_RCODE_NXDOMAIN, &[]), "berlin.local");
    let records = [
        (
            DNS_TYPE_CNAME,
            "berlin.example.com",
            name("www.example.org"),
        ),
        (DNS_TYPE_A, "www.example.org", a()),
    ];
    assert_eq!(env.serve(DNS_RCODE_SUCCESS, &records), "berlin.example.com");

    env.run_until(|e| !e.q.state.get().is_live());
    assert_eq!(q.request_family.get(), 1, "it is complete once");
    assert_eq!(q.state.get(), DnsTransactionState::Success);
    assert_eq!(q.answer_rcode.get(), DNS_RCODE_SUCCESS);
    assert_eq!(q.answer.borrow().len(), 2);
    assert_eq!(q.answer_search_domain.get().unwrap().name, "example.com");
    assert_eq!(
        dns_query_reply_flags_make(&q),
        SD_RESOLVED_DNS | SD_RESOLVED_FROM_NETWORK
    );
    // Nobody waits for the transactions any more.
    assert!(q.candidates.first().unwrap().transactions.is_empty());

    assert_eq!(
        dns_query_process_cname_many(&mut env.m, &q),
        Ok(DnsQueryCname::Match)
    );
    assert_contains(&q.question_idna, "www.example.org");
    drop(q);
    env.free();
}

#[test]
fn a_cname_without_its_target_is_followed() {
    let mut env = GoEnvironment::new(GoConfig {
        use_link: true,
        ..GO_CONFIG
    });
    let q = env.q.clone();
    assert_eq!(super::dns_query_go(&mut env.m, &q), Ok(true));

    let records = [(DNS_TYPE_CNAME, "www.example.com", name("example.org"))];
    env.serve(DNS_RCODE_SUCCESS, &records);
    env.run_until(|e| !e.q.state.get().is_live());
    assert_eq!(
        dns_query_process_cname_many(&mut env.m, &q),
        Ok(DnsQueryCname::Cname)
    );

    assert_eq!(q.state.get(), DnsTransactionState::Pending);
    let records = [(DNS_TYPE_A, "example.org", a())];
    assert_eq!(env.serve(DNS_RCODE_SUCCESS, &records), "example.org");
    env.run_until(|e| !e.q.state.get().is_live());
    assert_eq!(
        dns_query_process_cname_many(&mut env.m, &q),
        Ok(DnsQueryCname::Match)
    );
    assert_eq!(q.answer.borrow().len(), 1);
    drop(q);
    env.free();
}

#[test]
fn refused_types() {
    let mut m = Manager::new_for_test();
    m.refuse_record_types.insert(DNS_TYPE_AAAA);

    let both = two_keys("www.example.com", "www.example.com");
    let q = dns_query_new(&mut m, &both, &both, None, 0, 0).unwrap();
    assert_eq!(sizes(&q), [0, 1, 1]);
    assert_contains(&q.question_utf8, "www.example.com");
    dns_query_free(&mut m, &q);

    let mut aaaa = dns_question_new(1);
    let k = key(DNS_TYPE_AAAA, "www.example.com");
    dns_question_add(&mut aaaa, &k, DnsQuestionFlags::empty()).unwrap();
    let r = dns_query_new(&mut m, &aaaa, &none(), None, 0, 0);
    assert_eq!(r.err(), Some(Errno::ENOANO));
    let r = dns_query_new(&mut m, &none(), &none(), Some(&query_packet(&aaaa)), 0, 0);
    assert_eq!(r.err(), Some(Errno::ENOANO));
}

#[test]
fn query_flags() {
    let mut m = Manager::new_for_test();
    let mangle = |m: &Manager, flags, name, ok| validate_and_mangle_query_flags(m, flags, name, ok);
    assert_eq!(
        mangle(&m, SD_RESOLVED_NO_SEARCH, None, 0),
        Err(Errno::EINVAL)
    );
    assert_eq!(mangle(&m, 0, None, 0), Ok(SD_RESOLVED_PROTOCOLS_ALL));
    assert_eq!(
        mangle(&m, SD_RESOLVED_DNS, Some("foo."), SD_RESOLVED_NO_SEARCH),
        Ok(SD_RESOLVED_DNS | SD_RESOLVED_NO_SEARCH)
    );
    assert_eq!(
        mangle(&m, SD_RESOLVED_DNS, Some("foo."), 0),
        Ok(SD_RESOLVED_DNS)
    );

    let ok = SD_RESOLVED_NO_ADDRESS | SD_RESOLVED_NO_TXT;
    m.refuse_record_types.extend([DNS_TYPE_A, DNS_TYPE_TXT]);
    assert_eq!(
        mangle(&m, SD_RESOLVED_DNS, None, ok),
        Ok(SD_RESOLVED_DNS | SD_RESOLVED_NO_TXT)
    );
    m.refuse_record_types.insert(DNS_TYPE_AAAA);
    assert_eq!(
        mangle(&m, SD_RESOLVED_DNS, None, ok),
        Ok(SD_RESOLVED_DNS | ok)
    );
}
