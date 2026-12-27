//! Queries by UDP, TCP and TLS, against a DNS server of our own on the loopback interface that has all kinds of quirks. Upstream does
//! this with a real server in its integration tests only.
//!
//! This is a program without the harness, since only a process with one thread can enter a user namespace.

mod common;

use std::cell::RefCell;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4, TcpListener, UdpSocket};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{JoinHandle, sleep, spawn};
use std::time::Duration;

use common::free_address;
use common::tls::{Certificate, TlsServer};
use resolved::conf::ResolveConfigSource;
use resolved::dns_cache::DEFAULT_CACHE_MAX;
use resolved::dns_dnssec::{DnssecResult, DnssecVerdict};
use resolved::dns_query::{DnsQuery, dns_query_free, dns_query_go, dns_query_new};
use resolved::dns_scope::{DnsScopeOrigin, dns_scope_free, dns_scope_new};
use resolved::dns_server::{
    DnsServer, DnsServerFeatureLevel, DnsServerType, dns_server_new, dns_server_unlink_all,
};
use resolved::dns_transaction::DnsTransactionState;
use resolved::link::{link_address_new, link_free, link_new};
use resolved::manager::Manager;
use resolved::socket_graveyard::manager_socket_graveyard_clear;
use sd_basic::hexdecoct::unbase64mem;
use sd_basic::log::LOG_DEBUG;
use sd_basic::log_info;
use sd_basic::sha256::sha256_direct;
use sd_basic::time::{USEC_PER_SEC, Usec, now};
use sd_dns::dns_answer::{DnsAnswer, DnsAnswerFlags, dns_answer_add, dns_answer_new};
use sd_dns::dns_packet::{
    DNS_RCODE_NXDOMAIN, DNS_RCODE_REFUSED, DNS_RCODE_SERVFAIL, DNS_RCODE_SUCCESS, DnsPacket,
    DnsProtocol, dns_packet_append_key, dns_packet_append_opt, dns_packet_extract,
    dns_packet_new_query,
};
use sd_dns::dns_question::{DnsQuestion, dns_question_new_address};
use sd_dns::dns_rr::{DnsRData, DnsResourceRecord, Ds, dns_resource_key_new};
use sd_dns::dns_type::{DNS_CLASS_IN, DNS_TYPE_A, DNS_TYPE_DNSKEY, DNS_TYPE_DS, DNS_TYPE_RRSIG};
use sd_dns::resolve_util::{DnsCacheMode, DnsOverTlsMode, DnssecMode};
use sd_dns::resolved_def::{
    SD_RESOLVED_AUTHENTICATED, SD_RESOLVED_CONFIDENTIAL, SD_RESOLVED_FROM_CACHE,
    SD_RESOLVED_FROM_MASK, SD_RESOLVED_FROM_NETWORK, SD_RESOLVED_PROTOCOLS_ALL,
};
use sd_shared::crypto_util::{Pkey, digest_and_sign, dlopen_libcrypto, openssl_pubkey_to_pem};

const EVENT_TIMEOUT_USEC: Usec = 10 * USEC_PER_SEC;

const ADDRESS: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 7);

/// What the server got.
#[derive(Clone, Debug)]
struct Request {
    data: Vec<u8>,
    tcp: bool,
    /// How many there were before.
    n: usize,
}

impl Request {
    /// The class of OPT is the size, and with DO there is a flag in its TTL.
    fn has_opt(&self) -> bool {
        self.data[11] == 1
    }

    /// Name and type, as they are in packets.
    fn question(&self) -> (Vec<u8>, u16) {
        let end = 13 + self.data[12..].iter().position(|b| *b == 0).unwrap();
        let type_ = u16::from_be_bytes([self.data[end], self.data[end + 1]]);
        (self.data[12..end].to_vec(), type_)
    }

    fn reply_full(&self, rcode: i32, truncated: bool, records: &[Vec<u8>]) -> Vec<u8> {
        let mut r = self.data[..12 + self.question().0.len() + 4].to_vec();
        r[2] = 0x81 | u8::from(truncated) << 1;
        r[3] = 0x80 | rcode as u8;
        r[7] = records.len() as u8;
        r[11] = u8::from(self.has_opt());
        r.extend(records.concat());
        if self.has_opt() {
            r.extend(b"\x00\x00\x29\x04\xD0\x00\x00\x00\x00\x00\x00");
        }
        r
    }

    fn reply(&self, rcode: i32, truncated: bool, addresses: &[Ipv4Addr]) -> Vec<u8> {
        // The name is a pointer to the one of the question.
        let head = b"\xC0\x0C\x00\x01\x00\x01\x00\x00\x0E\x10\x00\x04";
        let records: Vec<_> = addresses
            .iter()
            .map(|a| [&head[..], &a.octets()].concat())
            .collect();
        self.reply_full(rcode, truncated, &records)
    }

    fn reply_with(&self, records: &[Vec<u8>]) -> Vec<u8> {
        self.reply_full(DNS_RCODE_SUCCESS, false, records)
    }

    fn good_reply(&self) -> Vec<u8> {
        self.reply(DNS_RCODE_SUCCESS, false, &[ADDRESS])
    }
}

/// `None` is no reply.
type Handler = Box<dyn Fn(&Request) -> Option<Vec<u8>> + Send>;

struct Server {
    address: SocketAddrV4,
    requests: Arc<Mutex<Vec<Request>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    fn start(handler: impl Fn(&Request) -> Option<Vec<u8>> + Send + 'static) -> Self {
        let handler: Handler = Box::new(handler);
        let address = free_address();
        let udp = UdpSocket::bind(address).unwrap();
        udp.set_nonblocking(true).unwrap();
        let listener = TcpListener::bind(address).unwrap();
        listener.set_nonblocking(true).unwrap();

        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (log, stopped) = (requests.clone(), stop.clone());
        let handle = move |data: &[u8], tcp| {
            let mut log = log.lock().unwrap();
            let n = log.len();
            let data = data.to_vec();
            log.push(Request { data, tcp, n });
            handler(&log[n])
        };
        let thread = spawn(move || {
            let mut connections = Vec::new();
            while !stopped.load(Ordering::Relaxed) {
                sleep(Duration::from_millis(1));
                let mut buf = [0; 4096];
                if let Ok((n, client)) = udp.recv_from(&mut buf)
                    && let Some(r) = handle(&buf[..n], false)
                {
                    udp.send_to(&r, client).unwrap();
                }
                if let Ok((c, _)) = listener.accept() {
                    c.set_nonblocking(true).unwrap();
                    connections.push((c, Vec::new()));
                }
                connections.retain_mut(|(c, data)| {
                    match c.read(&mut buf) {
                        Ok(0) => return false,
                        Ok(n) => data.extend(&buf[..n]),
                        Err(e) => return e.kind() == ErrorKind::WouldBlock,
                    }
                    // This is what a server says to a client that wants TLS.
                    if data.starts_with(b"\x16\x03") {
                        return false;
                    }
                    while data.len() >= 2 {
                        let end = 2 + usize::from(u16::from_be_bytes([data[0], data[1]]));
                        if data.len() < end {
                            break;
                        }
                        let packet: Vec<u8> = data.drain(..end).collect();
                        if let Some(r) = handle(&packet[2..], true) {
                            let size = (r.len() as u16).to_be_bytes();
                            c.write_all(&[&size[..], &r].concat()).unwrap();
                        }
                    }
                    true
                });
            }
        });
        Self {
            address,
            requests,
            stop,
            thread: Some(thread),
        }
    }

    fn requests(&self) -> Vec<Request> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let r = self.thread.take().map(JoinHandle::join);
        if !std::thread::panicking() {
            r.unwrap().unwrap();
        }
    }
}

/// How a query ended.
#[derive(Debug)]
struct Outcome {
    state: DnsTransactionState,
    rcode: i32,
    dnssec_result: Option<DnssecResult>,
    flags: u64,
    addresses: Vec<IpAddr>,
    has_packet: bool,
}

thread_local! {
    static OUTCOMES: RefCell<Vec<Outcome>> = const { RefCell::new(Vec::new()) };
}

fn on_complete(m: &mut Manager, q: &Rc<DnsQuery>) {
    let outcome = Outcome {
        state: q.state.get(),
        rcode: q.answer_rcode.get(),
        dnssec_result: q.answer_dnssec_result.get(),
        flags: q.answer_query_flags.get(),
        addresses: q
            .answer
            .borrow()
            .iter()
            .filter_map(|i| i.rr.address())
            .collect(),
        has_packet: q.answer_full_packet.is_some(),
    };
    OUTCOMES.with_borrow_mut(|o| o.push(outcome));
    dns_query_free(m, q);
}

struct Env {
    m: Manager,
    servers: Vec<Rc<DnsServer>>,
}

impl Env {
    /// With a network that looks as if it was up.
    fn new(servers: &[SocketAddrV4]) -> Self {
        let mut m = Manager::new_for_test();
        m.enable_cache = DnsCacheMode::Yes;
        m.cache_from_localhost = true;
        m.cache_max[DnsProtocol::Dns as usize] = DEFAULT_CACHE_MAX;

        let l = link_new(&mut m, 4711).unwrap();
        l.flags
            .set((libc::IFF_UP | libc::IFF_RUNNING | (1 << 16)) as u32);
        link_address_new(&mut m, &l, Ipv4Addr::new(192, 0, 2, 1).into(), None).unwrap();

        let origin = DnsScopeOrigin::Global;
        let scope = dns_scope_new(
            &mut m,
            origin,
            None,
            None,
            DnsProtocol::Dns,
            libc::AF_UNSPEC,
        );
        m.unicast_scope = Some(scope.unwrap());

        let servers = servers
            .iter()
            .map(|a| {
                dns_server_new(
                    &mut m,
                    DnsServerType::System,
                    None,
                    None,
                    (*a.ip()).into(),
                    a.port(),
                    0,
                    None,
                    ResolveConfigSource::Dbus,
                )
                .unwrap()
            })
            .collect();
        Self { m, servers }
    }

    fn start(&mut self, question: &DnsQuestion, bypass: Option<&Rc<DnsPacket>>) {
        let flags = SD_RESOLVED_PROTOCOLS_ALL;
        let q = dns_query_new(&mut self.m, question, question, bypass, 0, flags).unwrap();
        q.complete.set(Some(on_complete));
        dns_query_go(&mut self.m, &q).unwrap();
    }

    fn lookup(&mut self, name: &str) {
        let question = dns_question_new_address(libc::AF_INET, name, false).unwrap();
        self.start(&question, None);
    }

    fn outcomes(&mut self, n: usize) -> Vec<Outcome> {
        while OUTCOMES.with_borrow(Vec::len) < n {
            let ran = sd_event::run(&mut self.m, EVENT_TIMEOUT_USEC).unwrap();
            assert!(ran, "timed out");
        }
        OUTCOMES.take()
    }

    fn outcome(&mut self) -> Outcome {
        self.outcomes(1).remove(0)
    }

    fn resolve(&mut self, name: &str) -> Outcome {
        self.lookup(name);
        self.outcome()
    }

    fn level(&self, i: usize) -> DnsServerFeatureLevel {
        self.servers[i].possible_feature_level.get()
    }

    fn set_level(&self, i: usize, level: DnsServerFeatureLevel) {
        self.servers[i].possible_feature_level.set(level);
        self.servers[i].verified_feature_level.set(Some(level));
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let m = &mut self.m;
        for l in m.links() {
            link_free(m, &l);
        }
        if let Some(scope) = m.unicast_scope.take() {
            dns_scope_free(m, &scope);
        }
        let servers = m.dns_servers.to_vec();
        dns_server_unlink_all(m, servers);
        manager_socket_graveyard_clear(m);

        // Nothing is left, and nobody has forgotten a reference.
        if !std::thread::panicking() {
            assert!(m.dns_transactions.is_empty() && m.dns_queries.is_empty());
            assert!(m.dns_streams.is_empty());
            assert_eq!(m.n_dns_streams, [0; 4]);
            assert!(self.servers.iter().all(|s| s.n_ref.get() == 0));
        }
    }
}

fn assert_good(o: &Outcome, from: u64) {
    assert_eq!(o.state, DnsTransactionState::Success, "{o:?}");
    assert_eq!(o.rcode, DNS_RCODE_SUCCESS);
    assert_eq!(o.addresses, [IpAddr::from(ADDRESS)]);
    assert_eq!(
        o.flags & (SD_RESOLVED_FROM_NETWORK | SD_RESOLVED_FROM_CACHE),
        from
    );
    assert_eq!(o.flags & SD_RESOLVED_CONFIDENTIAL, 0);
    assert_eq!(o.dnssec_result, None);
}

fn test_udp_and_cache() {
    log_info!("test-resolved-transaction: UDP and the cache");
    let server = Server::start(|r| Some(r.good_reply()));
    let mut env = Env::new(&[server.address]);

    assert_good(&env.resolve("www.example.com"), SD_RESOLVED_FROM_NETWORK);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    // With EDNS(0), but without DO, since there is no DNSSEC.
    assert!(!requests[0].tcp && requests[0].has_opt());
    assert_eq!(
        env.servers[0].verified_feature_level.get(),
        Some(DnsServerFeatureLevel::Edns0)
    );

    assert_good(&env.resolve("WWW.example.com"), SD_RESOLVED_FROM_CACHE);
    assert!(server.requests().is_empty());
    assert_eq!(env.m.n_transactions_total, 2);
}

fn test_nxdomain() {
    log_info!("test-resolved-transaction: NXDOMAIN");
    let server = Server::start(|r| Some(r.reply(DNS_RCODE_NXDOMAIN, false, &[])));
    let mut env = Env::new(&[server.address]);
    let o = env.resolve("no.example.com");
    assert_eq!(o.state, DnsTransactionState::RcodeFailure);
    assert_eq!(o.rcode, DNS_RCODE_NXDOMAIN);
    assert_eq!(server.requests().len(), 1);
}

fn test_truncated() {
    log_info!("test-resolved-transaction: truncated");
    let server = Server::start(|r| {
        Some(if r.tcp {
            r.good_reply()
        } else {
            r.reply(DNS_RCODE_SUCCESS, true, &[])
        })
    });
    let mut env = Env::new(&[server.address]);
    assert_good(&env.resolve("www.example.com"), SD_RESOLVED_FROM_NETWORK);
    let by_tcp: Vec<bool> = server.requests().iter().map(|r| r.tcp).collect();
    assert_eq!(by_tcp, [false, true]);

    // The connection stays, for others to use.
    assert!(env.servers[0].stream.is_some());
    assert_eq!(env.m.dns_streams.len(), 1);
}

/// Several lookups share a connection, and get their own replies.
fn test_shared_stream() {
    log_info!("test-resolved-transaction: shared stream");
    let server = Server::start(|r| Some(r.good_reply()));
    let mut env = Env::new(&[server.address]);
    env.set_level(0, DnsServerFeatureLevel::Tcp);

    for i in 0..10 {
        env.lookup(&format!("www{i}.example.com"));
    }
    assert_eq!(env.m.dns_streams.len(), 1);
    for o in env.outcomes(10) {
        assert_good(&o, SD_RESOLVED_FROM_NETWORK);
    }
    let requests = server.requests();
    assert_eq!(requests.len(), 10);
    assert!(requests.iter().all(|r| r.tcp && !r.has_opt()));
}

/// SERVFAIL is not taken seriously at first, then we go without EDNS(0).
fn test_servfail_downgrade() {
    log_info!("test-resolved-transaction: SERVFAIL");
    let server = Server::start(|r| {
        Some(if r.has_opt() {
            r.reply(DNS_RCODE_SERVFAIL, false, &[])
        } else {
            r.good_reply()
        })
    });
    let mut env = Env::new(&[server.address]);
    assert_good(&env.resolve("www.example.com"), SD_RESOLVED_FROM_NETWORK);
    let had_opt: Vec<bool> = server.requests().iter().map(Request::has_opt).collect();
    assert_eq!(had_opt, [true, true, false]);
    assert_eq!(env.m.n_failure_responses_total, 1);

    // The server is known now.
    assert_eq!(env.level(0), DnsServerFeatureLevel::Udp);
    assert_good(&env.resolve("www2.example.com"), SD_RESOLVED_FROM_NETWORK);
    assert_eq!(server.requests().len(), 1);
}

/// Without an OPT record in the reply the server does not know EDNS(0). The lookup starts again without it.
fn test_missing_opt() {
    log_info!("test-resolved-transaction: missing OPT");
    let server = Server::start(|r| {
        let mut plain = r.clone();
        plain.data[11] = 0;
        Some(plain.good_reply())
    });
    let mut env = Env::new(&[server.address]);
    assert_good(&env.resolve("www.example.com"), SD_RESOLVED_FROM_NETWORK);
    let requests = server.requests();
    let had_opt: Vec<bool> = requests.iter().map(Request::has_opt).collect();
    assert_eq!(had_opt, [true, false]);
    // With a new ID.
    assert_ne!(requests[0].data[..2], requests[1].data[..2]);
}

fn test_switch_servers() {
    log_info!("test-resolved-transaction: switching servers");
    let refusing = Server::start(|r| Some(r.reply(DNS_RCODE_REFUSED, false, &[])));
    let good = Server::start(|r| Some(r.good_reply()));

    let mut env = Env::new(&[refusing.address, good.address]);
    assert_good(&env.resolve("www.example.com"), SD_RESOLVED_FROM_NETWORK);
    assert_eq!((refusing.requests().len(), good.requests().len()), (1, 1));
    assert!(resolved::list::same(
        env.m.current_dns_server.as_ref(),
        Some(&env.servers[1])
    ));
    drop(env);

    // With nobody else to ask the refusal is the answer.
    let mut env = Env::new(&[refusing.address]);
    let o = env.resolve("www.example.com");
    assert_eq!(
        (o.state, o.rcode),
        (DnsTransactionState::RcodeFailure, DNS_RCODE_REFUSED)
    );
    drop(env);

    // Nobody is there, which the kernel says by ICMP.
    let mut env = Env::new(&[free_address(), good.address]);
    assert_good(&env.resolve("www.example.com"), SD_RESOLVED_FROM_NETWORK);
    assert_eq!(env.servers[0].n_failed_udp.get(), 1);
}

/// Replies with another ID, and queries, are ignored.
fn test_bogus_packets() {
    log_info!("test-resolved-transaction: bogus packets");
    let server = Server::start(|r| {
        let mut reply = r.good_reply();
        if r.n == 0 {
            reply[0] ^= 1;
        }
        Some(reply)
    });
    let mut env = Env::new(&[server.address]);
    env.lookup("www.example.com");
    while server.requests.lock().unwrap().is_empty() {
        sleep(Duration::from_millis(1));
    }
    sleep(Duration::from_millis(20));
    assert!(sd_event::run(&mut env.m, EVENT_TIMEOUT_USEC).unwrap());
    assert!(OUTCOMES.with_borrow(Vec::is_empty));

    // Do not wait for the timeout of the transaction.
    let t = env.m.dns_transactions.values().next().unwrap().clone();
    assert_eq!(t.state.get(), DnsTransactionState::Pending);
    let source = t.timeout_event_source.get().unwrap();
    env.m.daemon.event.set_time_relative(source, 0).unwrap();
    drop(t);
    assert_good(&env.outcome(), SD_RESOLVED_FROM_NETWORK);
    assert_eq!(env.m.n_timeouts_total, 1);
    assert_eq!(server.requests().len(), 2);
}

/// Opportunistic DNS-over-TLS falls back to plain DNS, strict one does not.
fn test_no_tls() {
    log_info!("test-resolved-transaction: a server without TLS");
    let server = Server::start(|r| Some(r.good_reply()));
    let mut env = Env::new(&[server.address]);
    env.m.dns_over_tls_mode = Some(DnsOverTlsMode::Opportunistic);
    assert_good(&env.resolve("www.example.com"), SD_RESOLVED_FROM_NETWORK);
    assert!(server.requests().iter().all(|r| !r.tcp));
    assert_eq!(env.level(0), DnsServerFeatureLevel::Edns0);
    drop(env);

    let mut env = Env::new(&[server.address]);
    env.m.dns_over_tls_mode = Some(DnsOverTlsMode::Yes);
    let o = env.resolve("www.example.com");
    assert_ne!(o.state, DnsTransactionState::Success);
    assert!(server.requests().is_empty());
}

/// The answer is confidential, and the connection stays for the next lookup.
fn test_tls(certificate: &Certificate) {
    log_info!("test-resolved-transaction: DNS-over-TLS");
    let address = free_address();
    let tls = TlsServer::start(address, certificate, 2);
    let mut plain = tls.plain.try_clone().unwrap();
    let thread = spawn(move || {
        for n in 0..2 {
            let mut size = [0; 2];
            plain.read_exact(&mut size).unwrap();
            let mut data = vec![0; u16::from_be_bytes(size).into()];
            plain.read_exact(&mut data).unwrap();
            let r = Request { data, tcp: true, n }.good_reply();
            let size = (r.len() as u16).to_be_bytes();
            plain.write_all(&[&size[..], &r].concat()).unwrap();
        }
    });
    // Wait for it with a connection of its own, or else the server counts as one without TLS.
    while std::net::TcpStream::connect(address).is_err() {
        sleep(Duration::from_millis(10));
    }

    let mut env = Env::new(&[address]);
    env.m.dns_over_tls_mode = Some(DnsOverTlsMode::Opportunistic);
    for name in ["www.example.com", "www2.example.com"] {
        let o = env.resolve(name);
        assert_eq!(o.state, DnsTransactionState::Success, "{o:?}");
        assert_eq!(o.addresses, [IpAddr::from(ADDRESS)]);
        let flags = SD_RESOLVED_CONFIDENTIAL | SD_RESOLVED_FROM_NETWORK;
        assert_eq!(
            o.flags & (SD_RESOLVED_CONFIDENTIAL | SD_RESOLVED_FROM_MASK),
            flags
        );
    }
    assert_eq!(env.level(0), DnsServerFeatureLevel::TlsPlain);
    assert_eq!(env.m.dns_streams.len(), 1);
    drop(env);
    drop(tls);
    thread.join().unwrap();
}

/// The query of a client is passed on as it is, with our ID, and all of the reply is there for it.
fn test_bypass() {
    log_info!("test-resolved-transaction: bypass");
    let server = Server::start(|r| Some(r.good_reply()));
    let mut env = Env::new(&[server.address]);

    let mut p = dns_packet_new_query(DnsProtocol::Dns, 0, false).unwrap();
    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "www.example.com");
    dns_packet_append_key(&mut p, &key, Default::default()).unwrap();
    p.set_qdcount(1);
    dns_packet_append_opt(&mut p, 1111, false, false, None, 0).unwrap();
    p.set_id(0x1234);
    dns_packet_extract(&p).unwrap();
    let p = Rc::new(p);

    env.start(&DnsQuestion::default(), Some(&p));
    let o = env.outcome();
    assert_good(&o, SD_RESOLVED_FROM_NETWORK);
    assert!(o.has_packet);
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].data[2..], p.data()[2..]);
}

/// We refuse to ask ourselves.
fn test_stub_loop() {
    log_info!("test-resolved-transaction: stub loop");
    let address = SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 53), 53);
    let mut env = Env::new(&[address]);
    let o = env.resolve("www.example.com");
    assert!(
        matches!(
            o.state,
            DnsTransactionState::StubLoop | DnsTransactionState::NoServers
        ),
        "{o:?}"
    );
}

/// The mode is copied when a scope is made.
fn set_dnssec_mode(env: &mut Env, mode: DnssecMode) {
    env.m.dnssec_mode = Some(mode);
    let old = env.m.unicast_scope.take().unwrap();
    dns_scope_free(&mut env.m, &old);
    let (origin, protocol) = (DnsScopeOrigin::Global, DnsProtocol::Dns);
    let scope = dns_scope_new(&mut env.m, origin, None, None, protocol, libc::AF_UNSPEC);
    env.m.unicast_scope = Some(scope.unwrap());
}

/// Without a trust anchor nothing can be validated. If downgrades are allowed that is as if the root zone was not signed.
fn test_dnssec_without_trust_anchor() {
    log_info!("test-resolved-transaction: DNSSEC without a trust anchor");
    let server = Server::start(|r| {
        Some(
            if r.question() == (wire_name("www.example.com"), DNS_TYPE_A) {
                r.good_reply()
            } else {
                r.reply(DNS_RCODE_SUCCESS, false, &[])
            },
        )
    });

    let mut env = Env::new(&[server.address]);
    set_dnssec_mode(&mut env, DnssecMode::AllowDowngrade);
    let o = env.resolve("www.example.com");
    assert_eq!(o.state, DnsTransactionState::Success, "{o:?}");
    assert_eq!(o.addresses, [IpAddr::from(ADDRESS)]);
    assert_eq!(o.dnssec_result, Some(DnssecResult::Unsigned));
    assert_eq!(o.flags & SD_RESOLVED_AUTHENTICATED, 0);
    // The address, and the DS of the name and all its parents. We never ask for the one of the root.
    let ds = server.requests();
    let ds: Vec<_> = ds.iter().map(Request::question).skip(1).collect();
    let expected = ["www.example.com", "example.com", "com"].map(|n| (wire_name(n), DNS_TYPE_DS));
    assert_eq!(ds, expected);
    drop(env);

    let mut env = Env::new(&[server.address]);
    set_dnssec_mode(&mut env, DnssecMode::Yes);
    let o = env.resolve("www.example.com");
    assert_eq!(o.state, DnsTransactionState::DnssecFailed, "{o:?}");
    assert_eq!(o.dnssec_result, Some(DnssecResult::FailedAuxiliary));
}

fn wire_name(name: &str) -> Vec<u8> {
    let labels = name
        .split('.')
        .flat_map(|l| [&[l.len() as u8], l.as_bytes()].concat());
    labels.chain([0]).collect()
}

fn wire_rr(name: &str, type_: u16, rdata: &[u8]) -> Vec<u8> {
    let mut rr = wire_name(name);
    rr.extend(type_.to_be_bytes());
    rr.extend(DNS_CLASS_IN.to_be_bytes());
    rr.extend(TTL.to_be_bytes());
    rr.extend((rdata.len() as u16).to_be_bytes());
    rr.extend(rdata);
    rr
}

const TTL: u32 = 3600;
const ALGORITHM_ED25519: u8 = 15;
const DIGEST_SHA256: u8 = 2;

/// A zone with one key.
struct Zone {
    name: &'static str,
    key: Pkey,
    dnskey: Vec<u8>,
    key_tag: u16,
}

impl Zone {
    fn new(name: &'static str) -> Self {
        let key = Pkey::generate_ed25519().unwrap();
        // The raw key is at the end.
        let pem = openssl_pubkey_to_pem(&key).unwrap();
        let base64: String = pem.lines().filter(|l| !l.starts_with('-')).collect();
        let der = unbase64mem(&base64).unwrap();
        let dnskey = [&[1, 1, 3, ALGORITHM_ED25519], &der[der.len() - 32..]].concat();

        // RFC 4034, Appendix B
        let sum: u32 = dnskey
            .chunks(2)
            .map(|b| u32::from(b[0]) << 8 | u32::from(b.get(1).copied().unwrap_or(0)))
            .sum();
        let key_tag = (sum + (sum >> 16)) as u16;
        Self {
            name,
            key,
            dnskey,
            key_tag,
        }
    }

    /// What the parent, or in our case the trust anchor, has.
    fn ds(&self) -> DnsAnswer {
        let digest = sha256_direct([&wire_name(self.name)[..], &self.dnskey].concat());
        let ds = Ds {
            key_tag: self.key_tag,
            algorithm: ALGORITHM_ED25519,
            digest_type: DIGEST_SHA256,
            digest: digest.to_vec(),
        };
        let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_DS, self.name);
        let rr = Rc::new(DnsResourceRecord::new(key, DnsRData::Ds(ds)));
        let mut answer = dns_answer_new(1);
        dns_answer_add(&mut answer, &rr, 0, DnsAnswerFlags::AUTHENTICATED, None).unwrap();
        answer
    }

    /// A record and its signature.
    fn signed(&self, name: &str, type_: u16, rdata: &[u8]) -> Vec<Vec<u8>> {
        let now = (now(libc::CLOCK_REALTIME) / USEC_PER_SEC) as u32;
        let rr = wire_rr(name, type_, rdata);
        let mut rrsig = type_.to_be_bytes().to_vec();
        rrsig.extend([ALGORITHM_ED25519, name.split('.').count() as u8]);
        rrsig.extend(TTL.to_be_bytes());
        rrsig.extend((now + 3600).to_be_bytes());
        rrsig.extend((now - 3600).to_be_bytes());
        rrsig.extend(self.key_tag.to_be_bytes());
        rrsig.extend(wire_name(self.name));
        let signature = digest_and_sign(None, &self.key, &[&rrsig[..], &rr].concat()).unwrap();
        rrsig.extend(signature);
        vec![rr, wire_rr(name, DNS_TYPE_RRSIG, &rrsig)]
    }
}

/// The trust anchor has the DS of a zone, which signs its key and an address. One address has a signature that is wrong, and one has
/// none.
fn test_dnssec() {
    log_info!("test-resolved-transaction: DNSSEC");
    let zone = Zone::new("example.com");
    let address = ADDRESS.octets();
    let mut bad = zone.signed("bad.example.com", DNS_TYPE_A, &address);
    *bad[1].last_mut().unwrap() ^= 1;
    let records = [
        (
            "example.com",
            DNS_TYPE_DNSKEY,
            zone.signed("example.com", DNS_TYPE_DNSKEY, &zone.dnskey),
        ),
        (
            "www.example.com",
            DNS_TYPE_A,
            zone.signed("www.example.com", DNS_TYPE_A, &address),
        ),
        ("bad.example.com", DNS_TYPE_A, bad),
        (
            "plain.example.com",
            DNS_TYPE_A,
            vec![wire_rr("plain.example.com", DNS_TYPE_A, &address)],
        ),
    ]
    .map(|(name, type_, records)| ((wire_name(name), type_), records));
    let server = Server::start(move |r| {
        let found = records
            .iter()
            .find(|(question, _)| *question == r.question());
        Some(r.reply_with(found.map_or(&[], |(_, records)| records)))
    });

    let mut env = Env::new(&[server.address]);
    set_dnssec_mode(&mut env, DnssecMode::Yes);
    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_DS, zone.name);
    env.m.trust_anchor.positive_by_key.insert(key, zone.ds());

    for from in [SD_RESOLVED_FROM_NETWORK, SD_RESOLVED_FROM_CACHE] {
        let o = env.resolve("www.example.com");
        assert_eq!(o.state, DnsTransactionState::Success, "{o:?}");
        assert_eq!(o.addresses, [IpAddr::from(ADDRESS)]);
        assert_eq!(o.dnssec_result, Some(DnssecResult::Validated));
        assert_eq!(
            o.flags & (SD_RESOLVED_AUTHENTICATED | SD_RESOLVED_FROM_MASK),
            SD_RESOLVED_AUTHENTICATED | from
        );
    }
    let types: Vec<u16> = server.requests().iter().map(|r| r.question().1).collect();
    assert_eq!(types, [DNS_TYPE_A, DNS_TYPE_DNSKEY]);
    assert!(env.m.n_dnssec_verdict[DnssecVerdict::Secure as usize] >= 2);

    let o = env.resolve("bad.example.com");
    assert_eq!(o.state, DnsTransactionState::DnssecFailed, "{o:?}");
    assert_eq!(o.dnssec_result, Some(DnssecResult::Invalid));
    // The key is in the cache.
    assert_eq!(server.requests().len(), 1);
    assert_eq!(env.m.n_dnssec_verdict[DnssecVerdict::Bogus as usize], 1);

    // There is nothing that proves that it does not have to be signed.
    let o = env.resolve("plain.example.com");
    assert_eq!(o.state, DnsTransactionState::DnssecFailed, "{o:?}");
    assert_eq!(o.dnssec_result, Some(DnssecResult::NoSignature));
}

fn main() {
    if !common::set_up() {
        return;
    }
    // SAFETY: there is one thread only. Hooks would be those of the host.
    unsafe { std::env::set_var("SYSTEMD_RESOLVED_HOOK", "0") };

    test_udp_and_cache();
    test_nxdomain();
    test_truncated();
    test_shared_stream();
    test_servfail_downgrade();
    test_missing_opt();
    test_switch_servers();
    test_bogus_packets();
    test_no_tls();
    test_bypass();
    test_stub_loop();
    test_dnssec_without_trust_anchor();
    if dlopen_libcrypto(LOG_DEBUG).is_err() {
        common::skip("DNSSEC, since there is no libcrypto");
    }
    test_dnssec();
    let Some(certificate) = Certificate::new() else {
        common::skip("TLS, since the 'openssl' command does not seem to be available");
    };
    test_tls(&certificate);
    println!("test-resolved-transaction: all passed");
}
