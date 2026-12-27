//! `src/resolve/test-resolved-stream.c`: streams by TCP and TLS, against servers of our own on the loopback interface. This is a program
//! of its own without the harness, since only a process with one thread can enter a user namespace.
//!
//! With TLS there are more tests than in C: names and certificates, sessions, and the end of a connection.

mod common;

use std::cell::RefCell;
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::rc::Rc;
use std::thread::{JoinHandle, sleep, spawn};
use std::time::Duration;

use common::tls::{Certificate, TlsServer};
use common::{free_address, skip};
use resolved::conf::ResolveConfigSource;
use resolved::dns_server::{
    DnsServer, DnsServerType, dns_server_new, dns_server_ref, dns_server_unlink,
};
use resolved::dns_stream::{
    DNS_STREAM_DEFAULT_TIMEOUT_USEC, DnsStream, DnsStreamType, dns_stream_disconnect_all,
    dns_stream_new, dns_stream_unref, dns_stream_write_packet,
};
use resolved::dnstls::{dnstls_manager_free, dnstls_manager_init, dnstls_stream_connect_tls};
use resolved::manager::Manager;
use sd_basic::time::{USEC_PER_SEC, Usec};
use sd_basic::{Errno, Result, log_info};
use sd_dns::dns_packet::{
    DNS_PACKET_SIZE_MAX, DnsPacket, DnsProtocol, dns_packet_append_question, dns_packet_new,
};
use sd_dns::dns_question::{DnsQuestionFlags, dns_question_add, dns_question_new};
use sd_dns::dns_rr::dns_resource_key_new;
use sd_dns::dns_type::{DNS_CLASS_IN, DNS_TYPE_A, DNS_TYPE_AAAA};
use sd_dns::resolve_util::DnsOverTlsMode;
use sd_event::HasEventLoop;

const EVENT_TIMEOUT_USEC: Usec = 5 * USEC_PER_SEC;

const EPOLLIN: u32 = libc::EPOLLIN as u32;

const TEST_DOMAIN: &str = "example.com";

// With the two bytes for the size.
const QUESTION_A: [u8; 31] = *b"\x00\x1D\x00\x00\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\
    \x07example\x03com\x00\x00\x01\x00\x01";
const QUESTION_AAAA: [u8; 31] = *b"\x00\x1D\x00\x00\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\
    \x07example\x03com\x00\x00\x1C\x00\x01";
const ANSWER_A: [u8; 47] = *b"\x00\x2D\x00\x00\x81\x80\x00\x01\x00\x01\x00\x00\x00\x00\
    \x07example\x03com\x00\x00\x01\x00\x01\
    \xC0\x0C\x00\x01\x00\x01\x00\x00\x52\x8D\x00\x04\x5D\xB8\xD8\x22";
const ANSWER_AAAA: [u8; 59] = *b"\x00\x39\x00\x00\x81\x80\x00\x01\x00\x01\x00\x00\x00\x00\
    \x07example\x03com\x00\x00\x1C\x00\x01\
    \xC0\x0C\x00\x1C\x00\x01\x00\x00\x54\x4B\x00\x10\x26\x06\x28\x00\x02\
    \x20\x00\x01\x02\x48\x18\x93\x25\xC8\x19\x46";

thread_local! {
    static RECEIVED: RefCell<Vec<Rc<DnsPacket>>> = const { RefCell::new(Vec::new()) };
    static COMPLETED: RefCell<Vec<Option<Errno>>> = const { RefCell::new(Vec::new()) };
}

fn receive_and_check_question(s: &mut impl Read, expected: &[u8]) {
    let mut actual = vec![0; expected.len()];
    s.read_exact(&mut actual).unwrap();
    assert_eq!(actual, expected);
}

/// Expects certain questions, and always replies with the same.
fn server_handle(s: &mut (impl Read + Write)) {
    receive_and_check_question(s, &QUESTION_A);
    s.write_all(&ANSWER_A).unwrap();

    receive_and_check_question(s, &QUESTION_AAAA);
    s.write_all(&ANSWER_AAAA).unwrap();

    receive_and_check_question(s, &QUESTION_A);
    receive_and_check_question(s, &QUESTION_AAAA);
    // In one write, so that they hopefully are in one packet or one record of TLS.
    s.write_all(&[&ANSWER_A[..], &ANSWER_AAAA].concat())
        .unwrap();
}

fn tcp_dns_server(address: SocketAddrV4) -> JoinHandle<()> {
    let listener = TcpListener::bind(address).unwrap();
    spawn(move || server_handle(&mut listener.accept().unwrap().0))
}

fn send_simple_question(m: &mut Manager, stream: &Rc<DnsStream>, type_: u16) {
    let mut p = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();
    let key = dns_resource_key_new(DNS_CLASS_IN, type_, TEST_DOMAIN);
    let mut question = dns_question_new(1);
    dns_question_add(&mut question, &key, DnsQuestionFlags::empty()).unwrap();
    dns_packet_append_question(&mut p, &question).unwrap();
    p.set_qdcount(question.len() as u16);
    dns_stream_write_packet(m, stream, &Rc::new(p)).unwrap();
}

fn on_stream_packet(_: &mut Manager, _: &Rc<DnsStream>, p: &Rc<DnsPacket>) -> Result {
    RECEIVED.with_borrow_mut(|r| r.push(p.clone()));
    Ok(())
}

/// Keeps the stream, which would free itself otherwise.
fn on_stream_complete(_: &mut Manager, _: &Rc<DnsStream>, error: Option<Errno>) -> Result {
    COMPLETED.with_borrow_mut(|c| c.push(error));
    Ok(())
}

/// Runs the event loop until `f` is true.
fn run_until(m: &mut Manager, f: impl Fn() -> bool) {
    while !f() {
        assert!(sd_event::run(m, EVENT_TIMEOUT_USEC).unwrap(), "timed out");
    }
}

fn expect_answers(m: &mut Manager, expected: &[&[u8]]) {
    run_until(m, || RECEIVED.with_borrow(Vec::len) >= expected.len());
    let received = RECEIVED.take();
    assert_eq!(received.len(), expected.len());
    for (p, e) in received.iter().zip(expected) {
        assert_eq!(p.data(), &e[2..]);
        assert_eq!((p.ipproto, p.sender_port != 0), (libc::IPPROTO_TCP, true));
        assert_eq!(p.sender, Some(Ipv4Addr::LOCALHOST.into()));
        assert_eq!(p.destination, Some(Ipv4Addr::LOCALHOST.into()));
    }
}

/// The counterpart of `server_handle()`.
fn ask_questions(m: &mut Manager, stream: &Rc<DnsStream>) {
    log_info!("test-resolved-stream: A record");
    send_simple_question(m, stream, DNS_TYPE_A);
    expect_answers(m, &[&ANSWER_A]);

    log_info!("test-resolved-stream: AAAA record");
    send_simple_question(m, stream, DNS_TYPE_AAAA);
    expect_answers(m, &[&ANSWER_AAAA]);

    // For "Fix DoT timeout on multiple answer records", PR #22132.
    log_info!("test-resolved-stream: A + AAAA record");
    send_simple_question(m, stream, DNS_TYPE_A);
    send_simple_question(m, stream, DNS_TYPE_AAAA);
    expect_answers(m, &[&ANSWER_A, &ANSWER_AAAA]);
}

fn connect(m: &mut Manager, address: SocketAddrV4) -> Rc<DnsStream> {
    // The server may need a moment.
    let client = (0..100)
        .find_map(|_| {
            TcpStream::connect(address)
                .inspect_err(|_| sleep(Duration::from_millis(50)))
                .ok()
        })
        .expect("the server is up");
    client.set_nonblocking(true).unwrap();
    dns_stream_new(
        m,
        DnsStreamType::Lookup,
        DnsProtocol::Dns,
        client.into(),
        None,
        on_stream_packet,
        Some(on_stream_complete),
        DNS_STREAM_DEFAULT_TIMEOUT_USEC,
    )
    .unwrap()
}

fn new_server(m: &mut Manager, address: SocketAddrV4, name: Option<&str>) -> Rc<DnsServer> {
    dns_server_new(
        m,
        DnsServerType::System,
        None,
        None,
        (*address.ip()).into(),
        address.port(),
        0,
        name,
        ResolveConfigSource::Dbus,
    )
    .unwrap()
}

fn test_dns_stream_tcp() {
    log_info!("test-resolved-stream: Started TCP test");
    let mut m = Manager::new_for_test();
    let address = free_address();
    let thread = tcp_dns_server(address);

    let stream = connect(&mut m, address);
    ask_questions(&mut m, &stream);
    thread.join().unwrap();

    // The end of the connection is an error for whoever has it.
    run_until(&mut m, || !COMPLETED.with_borrow(Vec::is_empty));
    assert_eq!(COMPLETED.take(), [Some(Errno::ECONNRESET)]);
    assert!(stream.fd.borrow().is_none());

    assert_eq!((m.dns_streams.len(), stream.n_ref.get()), (1, 1));
    dns_stream_unref(&mut m, stream);
    assert!(m.dns_streams.is_empty());
    log_info!("test-resolved-stream: Finished TCP test");
}

/// A client of ours, as the stub and LLMNR have them: there is no handler for the end, so that the stream frees itself.
fn test_incoming() {
    log_info!("test-resolved-stream: incoming connection");
    let mut m = Manager::new_for_test();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (incoming, _) = listener.accept().unwrap();
    incoming.set_nonblocking(true).unwrap();

    let stream = dns_stream_new(
        &mut m,
        DnsStreamType::LlmnrRecv,
        DnsProtocol::Llmnr,
        incoming.into(),
        None,
        // Sends back what it got.
        dns_stream_write_packet,
        None,
        DNS_STREAM_DEFAULT_TIMEOUT_USEC,
    )
    .unwrap();

    // Two packets in pieces that have nothing to do with where these end.
    let data = [&QUESTION_A[..], &QUESTION_AAAA].concat();
    for piece in [&data[..1], &data[1..20], &data[20..35], &data[35..]] {
        client.write_all(piece).unwrap();
        assert!(sd_event::run(&mut m, EVENT_TIMEOUT_USEC).unwrap());
    }
    run_until(&mut m, || {
        stream.write_queue.borrow().is_empty() && stream.requested_events.get() == EPOLLIN
    });
    receive_and_check_question(&mut client, &data);

    drop(client);
    run_until(&mut m, || stream.n_ref.get() == 0);
    assert!(m.dns_streams.is_empty() && stream.fd.borrow().is_none());
}

/// After the system was suspended.
fn test_disconnect_all() {
    log_info!("test-resolved-stream: disconnect all");
    let mut m = Manager::new_for_test();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let std::net::SocketAddr::V4(address) = listener.local_addr().unwrap() else {
        unreachable!("bound to an IPv4 address");
    };
    let streams = [(); 3].map(|()| connect(&mut m, address));

    dns_stream_disconnect_all(&mut m).unwrap();
    assert_eq!(COMPLETED.take(), [Some(Errno::ECONNRESET); 3]);
    for stream in streams {
        assert!(stream.fd.borrow().is_none());
        dns_stream_unref(&mut m, stream);
    }
    assert!(m.dns_streams.is_empty());
}

fn test_dns_stream_tls(certificate: &Certificate) {
    log_info!("test-resolved-stream: Started TLS test");
    let mut m = Manager::new_for_test();
    // Not `Yes`, since the certificate is not trusted here. Nothing falls back to plain TCP, so that all of this is encrypted.
    m.dns_over_tls_mode = Some(DnsOverTlsMode::Opportunistic);

    let address = free_address();
    let mut tls = TlsServer::start(address, certificate, 1);
    let mut plain = tls.plain.try_clone().unwrap();
    let thread = spawn(move || server_handle(&mut plain));

    let stream = connect(&mut m, address);
    let server = new_server(&mut m, address, None);
    dnstls_manager_init(&mut m).unwrap();
    dnstls_stream_connect_tls(&mut m, &stream, &server).unwrap();
    assert!(stream.encrypted.get());
    ask_questions(&mut m, &stream);

    thread.join().unwrap();
    assert!(tls.child.try_wait().unwrap().is_none());

    dns_stream_unref(&mut m, stream);
    dns_server_unlink(&mut m, &server);
    dnstls_manager_free(&mut m);
    log_info!("test-resolved-stream: Finished TLS test");
}

/// Connects in strict mode, and returns how that ended: `None` if the handshake was done and a question answered.
fn connect_strictly(certificate: &Certificate, name: Option<&str>) -> Option<Errno> {
    let mut m = Manager::new_for_test();
    m.dns_over_tls_mode = Some(DnsOverTlsMode::Yes);

    let address = free_address();
    let tls = TlsServer::start(address, certificate, 1);
    let mut plain = tls.plain.try_clone().unwrap();

    let stream = connect(&mut m, address);
    let server = new_server(&mut m, address, name);
    dnstls_stream_connect_tls(&mut m, &stream, &server).unwrap();
    send_simple_question(&mut m, &stream, DNS_TYPE_A);

    let thread = spawn(move || {
        let mut question = [0; QUESTION_A.len()];
        if plain.read_exact(&mut question).is_ok() {
            assert_eq!(question, QUESTION_A);
            let _ = plain.write_all(&ANSWER_A);
        }
    });
    run_until(&mut m, || {
        !RECEIVED.with_borrow(Vec::is_empty) || !COMPLETED.with_borrow(Vec::is_empty)
    });
    let error = COMPLETED.take().first().copied().flatten();
    assert_eq!(RECEIVED.take().is_empty(), error.is_some());

    drop(tls);
    thread.join().unwrap();
    dns_stream_unref(&mut m, stream);
    dns_server_unlink(&mut m, &server);
    error
}

fn test_certificates(certificate: &Certificate) {
    log_info!("test-resolved-stream: certificates");

    // Nobody vouches for it.
    let refused = Some(Errno::ECONNREFUSED);
    assert_eq!(connect_strictly(certificate, None), refused);

    // SAFETY: the threads of the other tests are gone.
    unsafe { std::env::set_var("SSL_CERT_FILE", &certificate.cert) };
    assert_eq!(connect_strictly(certificate, None), None);
    let name = "dns.example.com";
    assert_eq!(connect_strictly(certificate, Some(name)), None);
    // The address is right, but there is a name, so that it does not matter.
    let name = "dns.example.org";
    assert_eq!(connect_strictly(certificate, Some(name)), refused);
    // SAFETY: as above.
    unsafe { std::env::remove_var("SSL_CERT_FILE") };
}

/// Nothing happens for too long: we say goodbye, and the stream stays until the other side does so too. The next connection resumes the
/// session.
fn test_shutdown_and_session(certificate: &Certificate) {
    log_info!("test-resolved-stream: shutdown and session");
    let mut m = Manager::new_for_test();
    m.dns_over_tls_mode = Some(DnsOverTlsMode::Opportunistic);

    let address = free_address();
    let server = new_server(&mut m, address, Some("dns.example.com"));
    let tls = TlsServer::start(address, certificate, 2);

    for round in 0..2 {
        let stream = connect(&mut m, address);
        dnstls_stream_connect_tls(&mut m, &stream, &server).unwrap();
        stream.server.set(Some(dns_server_ref(&server)));

        send_simple_question(&mut m, &stream, DNS_TYPE_A);
        let mut plain = tls.plain.try_clone().unwrap();
        let thread = spawn(move || {
            receive_and_check_question(&mut plain, &QUESTION_A);
            plain.write_all(&ANSWER_A).unwrap();
        });
        expect_answers(&mut m, &[&ANSWER_A]);
        thread.join().unwrap();

        assert_eq!(server.dnstls_data.has_session(), round > 0);

        let source = stream.timeout_event_source.get().unwrap();
        m.event_loop().set_time_relative(source, 0).unwrap();
        run_until(&mut m, || !COMPLETED.with_borrow(Vec::is_empty));
        assert_eq!(COMPLETED.take(), [Some(Errno::ETIMEDOUT)]);
        assert!(server.dnstls_data.has_session());

        // The one that the shutdown has, and ours.
        assert_eq!(stream.n_ref.get(), 2);
        assert!(stream.fd.borrow().is_some());
        run_until(&mut m, || stream.n_ref.get() == 1);
        dns_stream_unref(&mut m, stream.clone());
        assert!(stream.fd.borrow().is_none() && m.dns_streams.is_empty());
    }

    // When a session is resumed there is no need for the certificate.
    drop(tls);
    let messages = fs::read_to_string(certificate.messages()).unwrap();
    let count = |s| messages.lines().filter(|l| l.ends_with(s)).count();
    assert_eq!((count(", ClientHello"), count(", Certificate")), (2, 1));

    dns_server_unlink(&mut m, &server);
    assert_eq!(server.n_ref.get(), 0);
    assert!(!server.dnstls_data.has_session());
}

fn main() {
    if !common::set_up() {
        return;
    }

    test_dns_stream_tcp();
    test_incoming();
    test_disconnect_all();

    let Some(certificate) = Certificate::new() else {
        skip("TLS, since the 'openssl' command does not seem to be available");
    };
    if dnstls_manager_init(&mut Manager::new_for_test()) == Err(Errno::EOPNOTSUPP) {
        skip("TLS, since there is no libssl");
    }
    test_dns_stream_tls(&certificate);
    test_certificates(&certificate);
    test_shutdown_and_session(&certificate);
    println!("test-resolved-stream: all passed, with TLS");
}
