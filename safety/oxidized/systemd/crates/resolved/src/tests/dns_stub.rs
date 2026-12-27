//! `src/resolve/test-dns-stub.c`, and at the end tests of our own for the sections and the way from a request to the reply.

use sd_basic::fd_util::fd_nonblock;
use sd_basic::socket_address::{getsockname, sockaddr_port};
use sd_dns::dns_packet::{
    DNS_PACKET_HEADER_SIZE, DNS_PACKET_SIZE_MAX, DNS_PACKET_UNICAST_SIZE_MAX,
};
use sd_dns::dns_rr::{
    DNSSEC_ALGORITHM_RSASHA256, DnsRData, Dnskey, dns_resource_key_new, dns_resource_record_new,
    dns_resource_record_new_full,
};
use sd_dns::dns_type::*;

use super::*;

const DNSKEY_KEY_SIZE: usize = 200;

fn make_request(key: &DnsResourceKey, max_udp_size: u16) -> DnsPacket {
    let mut p = dns_packet_new_query(DnsProtocol::Dns, 0, false).unwrap();
    p.set_id(42);

    dns_packet_append_key(&mut p, key, DnsAnswerFlags::empty()).unwrap();
    p.set_qdcount(1);

    // Without max_udp_size the client doesn't use EDNS0.
    if max_udp_size > 0 {
        dns_packet_append_opt(&mut p, max_udp_size, false, false, None, DNS_RCODE_SUCCESS).unwrap();
    }

    dns_packet_extract(&p).unwrap();
    assert_eq!(
        dns_packet_payload_size_max(&p),
        usize::from(max_udp_size).max(DNS_PACKET_UNICAST_SIZE_MAX)
    );
    p
}

fn append_dnskey(p: &mut DnsPacket, key: &Rc<DnsResourceKey>, fill: u8) {
    let rr = dns_resource_record_new(
        key,
        DnsRData::Dnskey(Dnskey {
            flags: 257,
            protocol: 3,
            algorithm: DNSSEC_ALGORITHM_RSASHA256,
            key: vec![fill; DNSKEY_KEY_SIZE],
        }),
    );
    rr.ttl.set(3600);
    dns_packet_append_rr(p, &rr, DnsAnswerFlags::empty()).unwrap();
}

/// `layout` lists the records of the answer, authority and additional sections, separated by '|'. 'O' is the OPT record, any
/// other character a DNSKEY whose key is filled with it, so that all of them are distinct. Header and question take 21 bytes,
/// each DNSKEY 216 bytes, the OPT record 11 bytes.
fn make_upstream_reply(key: &Rc<DnsResourceKey>, layout: &str) -> DnsPacket {
    let mut p = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();
    p.set_id(4711);
    p.set_flags(dns_packet_make_flags(
        true,
        0,
        false,
        false,
        true,
        true,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));

    dns_packet_append_key(&mut p, key, DnsAnswerFlags::empty()).unwrap();
    p.set_qdcount(1);

    let mut n = [0; 3];
    for (count, section) in n.iter_mut().zip(layout.split('|')) {
        for c in section.bytes() {
            if c == b'O' {
                dns_packet_append_opt(&mut p, 1232, false, false, None, DNS_RCODE_SUCCESS).unwrap();
            } else {
                append_dnskey(&mut p, key, c);
            }
            *count += 1;
        }
    }

    p.set_ancount(n[0]);
    p.set_nscount(n[1]);
    p.set_arcount(n[2]);
    p
}

/// What was extracted from `reply` describes the packet from before it was patched, hence this verifies a fresh copy of what is
/// actually sent to the client: every record the header announces must be present in full, and nothing may follow the last one.
/// The records are returned in the notation of [`make_upstream_reply`].
fn parse_reply(reply: &DnsPacket) -> (DnsPacket, String) {
    let p = dns_packet_dup(reply).unwrap();

    dns_packet_rewind(&p, DNS_PACKET_HEADER_SIZE);
    for _ in 0..p.qdcount() {
        dns_packet_read_key(&p).unwrap();
    }

    let sections = [p.ancount(), p.nscount(), p.arcount()].map(|count| {
        (0..count)
            .map(|_| {
                let (rr, _) = dns_packet_read_rr(&p).unwrap();
                if rr.key.type_ == DNS_TYPE_OPT {
                    return 'O';
                }
                assert_eq!(rr.key.type_, DNS_TYPE_DNSKEY);
                let key = &rr.dnskey().unwrap().key;
                assert_eq!(key.len(), DNSKEY_KEY_SIZE);
                assert!(key.iter().all(|b| *b == key[0]));
                key[0].into()
            })
            .collect::<String>()
    });
    assert_eq!(p.rindex(), p.size());

    dns_packet_extract(&p).unwrap();
    assert_eq!(
        p.rrcount() as usize,
        dns_answer_size(&p.answer()) + usize::from(p.opt().is_some())
    );

    (p, sections.join("|"))
}

fn assert_only_tc_added(reply: &DnsPacket, original: &DnsPacket) {
    assert_eq!(reply.flags(), original.flags() | DNS_PACKET_FLAG_TC);
}

fn dnskey_of_org() -> Rc<DnsResourceKey> {
    dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_DNSKEY, "org")
}

/// An oversized upstream reply (e.g. received via TCP or from the cache) is proxied back to a UDP client that advertised a
/// 512-byte EDNS0 payload size.
#[test]
fn patch_bypass_reply_packet_truncated() {
    let key = dnskey_of_org();
    let request = make_request(&key, 512);
    let original = make_upstream_reply(&key, "abcde||O");
    assert_eq!(original.size(), 1112);

    let reply = dns_stub_patch_bypass_reply_packet(&original, &request, true, false).unwrap();

    assert_eq!(reply.id(), request.id());
    assert_only_tc_added(&reply, &original);

    // Two DNSKEY records fit, with the OPT record moved behind them.
    assert_eq!(reply.size(), 464);
    let (parsed, layout) = parse_reply(&reply);
    assert_eq!(parsed.qdcount(), 1);
    assert_eq!(layout, "ab||O");
    assert_eq!(parsed.opt().unwrap().key.class, ADVERTISE_DATAGRAM_SIZE_MAX);
}

/// The upstream OPT record doesn't even fit right behind the question. The reply must still carry one with the UDP payload size,
/// extended RCODE and flags. Only the options may be dropped.
#[test]
fn patch_bypass_reply_packet_truncated_large_opt() {
    let key = dnskey_of_org();
    let request = make_request(&key, 512);

    // Replace the OPT record by one with DO, an extended RCODE and a large NSID option, making it 495 bytes, which doesn't fit
    // behind the 21 bytes of header and question.
    let mut original = make_upstream_reply(&key, "abcde||O");
    assert_eq!(dns_packet_truncate_opt(&mut original), Ok(true));
    original.set_flags(original.flags() | (DNS_RCODE_BADCOOKIE & 0xF) as u16);
    let nsid = "x".repeat(480);
    dns_packet_append_opt(
        &mut original,
        1232,
        true,
        false,
        Some(&nsid),
        DNS_RCODE_BADCOOKIE,
    )
    .unwrap();
    assert_eq!(original.size(), 1596);

    let reply = dns_stub_patch_bypass_reply_packet(&original, &request, true, false).unwrap();

    assert_only_tc_added(&reply, &original);

    // Only the 11 byte fixed part of the OPT record is retained, which leaves room for two DNSKEY records.
    assert_eq!(reply.size(), 464);
    let (parsed, layout) = parse_reply(&reply);
    assert_eq!(layout, "ab||O");
    let opt = parsed.opt().unwrap();
    assert_eq!(opt.generic(), Some(&[][..]));
    assert_eq!(opt.key.class, ADVERTISE_DATAGRAM_SIZE_MAX);
    assert!(dns_packet_do(&parsed));
    assert_eq!(dns_packet_rcode(&parsed), DNS_RCODE_BADCOOKIE);
}

/// A client that didn't use EDNS0 might still get an upstream packet with an OPT record, e.g. one cached from an earlier lookup with
/// DO. Its truncated reply must not gain one.
#[test]
fn patch_bypass_reply_packet_truncated_no_edns() {
    let key = dnskey_of_org();
    let request = make_request(&key, 0);
    let original = make_upstream_reply(&key, "abcde||O");

    let reply = dns_stub_patch_bypass_reply_packet(&original, &request, true, false).unwrap();

    assert_only_tc_added(&reply, &original);

    assert_eq!(reply.size(), 453);
    let (parsed, layout) = parse_reply(&reply);
    assert_eq!(layout, "ab||");
    assert!(parsed.opt().is_none());
}

/// All three sections, with the OPT record in the middle of the additional section.
#[test]
fn patch_bypass_reply_packet_truncated_sections() {
    let key = dnskey_of_org();
    let original = make_upstream_reply(&key, "abc|no|xOy");
    assert_eq!(original.size(), 1544);

    for (max_udp_size, size, expected) in [
        // Cut in the answer section
        (512, 464, "ab||O"),
        // Cut in the authority section
        (900, 896, "abc|n|O"),
        // Cut in front of the first additional record, the OPT record is moved up to the cut
        (1200, 1112, "abc|no|O"),
        // Cut behind the OPT record, which stays in place
        (1400, 1328, "abc|no|xO"),
    ] {
        let request = make_request(&key, max_udp_size);

        let reply = dns_stub_patch_bypass_reply_packet(&original, &request, true, false).unwrap();

        assert_only_tc_added(&reply, &original);

        assert_eq!(reply.size(), size);
        let (parsed, layout) = parse_reply(&reply);
        assert_eq!(layout, expected);
        assert_eq!(parsed.opt().unwrap().key.class, ADVERTISE_DATAGRAM_SIZE_MAX);
    }
}

/// All records fit, but trailing garbage pushes the upstream packet over the limit. The garbage must not end up in the reply. As
/// dns_packet_extract() ignores the OPT record of such a packet, it is retained like any other record.
#[test]
fn patch_bypass_reply_packet_trailing_garbage() {
    let key = dnskey_of_org();
    let request = make_request(&key, 512);
    let mut original = make_upstream_reply(&key, "ab||O");
    dns_packet_append_blob(&mut original, &[0; 64]).unwrap();
    assert_eq!(original.size(), 528);

    let reply = dns_stub_patch_bypass_reply_packet(&original, &request, true, false).unwrap();

    assert_only_tc_added(&reply, &original);

    assert_eq!(reply.size(), 464);
    let (_, layout) = parse_reply(&reply);
    assert_eq!(layout, "ab||O");
}

/// `1` in `flags` stands for what the request and the reply have.
#[test]
fn patch_bypass_reply_packet_flags() {
    let key = dnskey_of_org();
    let request = make_request(&key, 512);
    for (cd, validated, authenticated, expected) in [
        (true, false, false, DNS_PACKET_FLAG_CD),
        (true, true, false, 0),
        (false, false, true, DNS_PACKET_FLAG_AD),
        (true, false, true, DNS_PACKET_FLAG_CD | DNS_PACKET_FLAG_AD),
    ] {
        let mut original = make_upstream_reply(&key, "a||O");
        // The bit AD of the server says nothing.
        original.set_flags(original.flags() | DNS_PACKET_FLAG_AD);
        if cd {
            original.set_flags(original.flags() | DNS_PACKET_FLAG_CD);
        }
        let reply =
            dns_stub_patch_bypass_reply_packet(&original, &request, validated, authenticated)
                .unwrap();
        assert_eq!(
            reply.flags() & (DNS_PACKET_FLAG_CD | DNS_PACKET_FLAG_AD),
            expected
        );
        assert!(!reply.tc());
    }
}

fn rr(type_: u16, name: &str, rdata: DnsRData) -> Rc<DnsResourceRecord> {
    let rr = dns_resource_record_new_full(DNS_CLASS_IN, type_, name, rdata);
    rr.ttl.set(300);
    rr
}

fn a(name: &str, last: u8) -> Rc<DnsResourceRecord> {
    rr(
        DNS_TYPE_A,
        name,
        DnsRData::A(Ipv4Addr::new(192, 0, 2, last)),
    )
}

fn question(type_: u16, name: &str) -> DnsQuestion {
    let mut q = dns_question_new(1);
    let key = dns_resource_key_new(DNS_CLASS_IN, type_, name);
    dns_question_add(&mut q, &key, DnsQuestionFlags::empty()).unwrap();
    q
}

fn records(answer: &RefCell<DnsAnswer>) -> Vec<String> {
    answer.borrow().iter().map(|i| i.rr.to_string()).collect()
}

#[test]
fn records_get_the_right_section() {
    let mut m = Manager::new_for_test();
    let question = question(DNS_TYPE_A, "www.example.com");
    let q = dns_query_new(&mut m, &question, &question, None, 0, 0).unwrap();

    let ns = rr(
        DNS_TYPE_NS,
        "example.com",
        DnsRData::Ptr("ns.example.com".into()),
    );
    let cname = rr(
        DNS_TYPE_CNAME,
        "www.example.com",
        DnsRData::Ptr("example.com".into()),
    );
    let nsec = rr(
        DNS_TYPE_NSEC,
        "example.com",
        DnsRData::Nsec(Default::default()),
    );
    let rrsig = rr(
        DNS_TYPE_RRSIG,
        "www.example.com",
        DnsRData::Rrsig(Default::default()),
    );

    for (rr, flags, rrsig) in [
        // This one matches the question, wherever it is from.
        (&cname, DnsAnswerFlags::SECTION_ADDITIONAL, Some(&rrsig)),
        (&a("example.com", 1), DnsAnswerFlags::SECTION_ANSWER, None),
        (&ns, DnsAnswerFlags::SECTION_AUTHORITY, None),
        (&nsec, DnsAnswerFlags::SECTION_AUTHORITY, None),
        (
            &a("ns.example.com", 2),
            DnsAnswerFlags::SECTION_ADDITIONAL,
            None,
        ),
        (&a("other.example.com", 3), DnsAnswerFlags::empty(), None),
    ] {
        dns_answer_add(&mut q.answer.borrow_mut(), rr, 1, flags, rrsig).unwrap();
    }

    dns_stub_assign_sections(&q, &question, false).unwrap();
    assert_eq!(
        records(&q.reply_answer),
        ["www.example.com IN CNAME example.com"]
    );
    assert_eq!(
        records(&q.reply_authoritative),
        ["example.com IN NS ns.example.com"]
    );
    assert_eq!(
        records(&q.reply_additional),
        [
            "example.com IN A 192.0.2.1",
            "ns.example.com IN A 192.0.2.2",
            "other.example.com IN A 192.0.2.3"
        ]
    );
    let sections = |a: &RefCell<DnsAnswer>| {
        a.borrow()
            .iter()
            .fold(DnsAnswerFlags::empty(), |f, i| f | i.flags)
    };
    assert_eq!(sections(&q.reply_answer), DnsAnswerFlags::empty());

    // After the CNAME a record that was additional is the answer, and stays only there.
    let target = self::question(DNS_TYPE_A, "example.com");
    dns_stub_assign_sections(&q, &target, false).unwrap();
    dns_stub_suppress_duplicate_section_rrs(&q);
    assert_eq!(
        records(&q.reply_answer),
        [
            "www.example.com IN CNAME example.com",
            "example.com IN A 192.0.2.1"
        ]
    );
    assert_eq!(q.reply_additional.borrow().len(), 2);

    // With DNSSEC there are signatures and proofs, too.
    for section in [&q.reply_answer, &q.reply_authoritative, &q.reply_additional] {
        section.take();
    }
    dns_stub_assign_sections(&q, &question, true).unwrap();
    assert_eq!(q.reply_answer.borrow().len(), 2);
    assert_eq!(q.reply_authoritative.borrow().len(), 2);

    dns_query_free(&mut m, &q);
}

/// The stub on ports of our own, and a client.
struct Stub {
    m: Manager,
    udp: std::net::UdpSocket,
    tcp: std::net::TcpStream,
}

impl Stub {
    fn new() -> Self {
        let _ = crate::hook::USE_HOOKS.set(false);
        let mut m = Manager::new_for_test();

        let udp = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let tcp = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        // The one that dns_stub_listen() makes cannot tell its port, but this one can.
        let listener = OwnedFd::from(std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap());
        set_dns_stub_common_socket_options(listener.as_fd(), AF_INET).unwrap();
        fd_nonblock(listener.as_fd(), true).unwrap();
        let address = getsockname(listener.as_fd()).unwrap();
        let port = sockaddr_port(&address).unwrap() as u16;
        udp.connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        udp.set_nonblocking(true).unwrap();
        let source = dns_stub_watch(&mut m, listener, StubType::Udp, None).unwrap();
        m.dns_stub_udp_event_source = Some(source);

        let client = std::net::TcpStream::connect(tcp.local_addr().unwrap()).unwrap();
        on_dns_stub_stream(&mut m, tcp.as_fd(), None).unwrap();
        client.set_nonblocking(true).unwrap();
        Self {
            m,
            udp,
            tcp: client,
        }
    }

    fn receive(&mut self, buffer: &mut [u8], tcp: bool) -> usize {
        use std::io::Read;
        for _ in 0..1000 {
            let r = if tcp {
                self.tcp.read(buffer)
            } else {
                self.udp.recv(buffer)
            };
            match r {
                Ok(n) => return n,
                Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock),
            }
            sd_event::run(&mut self.m, 10 * USEC_PER_MSEC).unwrap();
        }
        panic!("no reply");
    }

    fn call_udp(&mut self, request: &DnsPacket) -> DnsPacket {
        self.udp.send(request.data()).unwrap();
        let mut buffer = [0; 1500];
        let n = self.receive(&mut buffer, false);
        self.check(request, &buffer[..n])
    }

    fn call_tcp(&mut self, request: &DnsPacket) -> DnsPacket {
        use std::io::Write;
        let size = (request.size() as u16).to_be_bytes();
        self.tcp.write_all(&size).unwrap();
        self.tcp.write_all(request.data()).unwrap();

        let mut data = Vec::new();
        while data.len() < 2 || data.len() < 2 + usize::from(u16::from_be_bytes([data[0], data[1]]))
        {
            let mut buffer = [0; 1500];
            let n = self.receive(&mut buffer, true);
            assert!(n > 0, "the connection was closed");
            data.extend(&buffer[..n]);
        }
        self.check(request, &data[2..])
    }

    fn check(&self, request: &DnsPacket, reply: &[u8]) -> DnsPacket {
        let p = dns_packet_new_from_data(DnsProtocol::Dns, reply.to_vec()).unwrap();
        assert_eq!(dns_packet_validate_reply(&p), Ok(true));
        dns_packet_extract(&p).unwrap();
        assert_eq!(p.id(), request.id());
        assert_eq!(
            dns_question_is_equal(&p.question(), &request.question()),
            Ok(true)
        );
        assert!(p.ra() && !p.tc());
        assert!(self.m.dns_queries.is_empty() && self.m.stub_queries_by_packet.is_empty());
        p
    }
}

fn request(type_: u16, name: &str, id: u16) -> DnsPacket {
    let mut p = dns_packet_new_query(DnsProtocol::Dns, 0, false).unwrap();
    p.set_id(id);
    dns_packet_append_question(&mut p, &question(type_, name)).unwrap();
    p.set_qdcount(1);
    dns_packet_extract(&p).unwrap();
    p
}

#[test]
fn from_request_to_reply() {
    let mut stub = Stub::new();

    // Known without asking anybody.
    let localhost = request(DNS_TYPE_A, "localhost", 1);
    let replies = [stub.call_udp(&localhost), stub.call_tcp(&localhost)];
    for reply in replies {
        assert_eq!(dns_packet_rcode(&reply), DNS_RCODE_SUCCESS);
        let records: Vec<_> = reply.answer().iter().map(|i| i.rr.to_string()).collect();
        assert_eq!(records, ["localhost IN A 127.0.0.1"]);
        assert!(reply.aa() && reply.rd() && !reply.ad());
        assert!(reply.opt().is_none());
    }

    let reply = stub.call_udp(&request(DNS_TYPE_A, "foo.onion", 2));
    assert_eq!(dns_packet_rcode(&reply), DNS_RCODE_NXDOMAIN);

    // There is no scope to look for anything else.
    let reply = stub.call_tcp(&request(DNS_TYPE_A, "example.com", 3));
    assert_eq!(dns_packet_rcode(&reply), DNS_RCODE_REFUSED);

    for type_ in [DNS_TYPE_AXFR, DNS_TYPE_IXFR, DNS_TYPE_WKS] {
        let reply = stub.call_udp(&request(type_, "localhost", type_));
        assert_eq!(dns_packet_rcode(&reply), DNS_RCODE_REFUSED);
    }

    let mut p = request(DNS_TYPE_A, "localhost", 4);
    p.set_flags(p.flags() & !(1 << 8));
    let reply = stub.call_udp(&p);
    assert_eq!(dns_packet_rcode(&reply), DNS_RCODE_REFUSED);
    assert!(!reply.rd());

    // A client that knows EDNS learns how large packets may be, and who we are.
    let mut p = request(DNS_TYPE_A, "localhost", 5);
    dns_packet_append_opt(&mut p, 1232, true, false, Some(""), 0).unwrap();
    let p = {
        let p = dns_packet_dup(&p).unwrap();
        dns_packet_extract(&p).unwrap();
        p
    };
    let reply = stub.call_udp(&p);
    assert_eq!(dns_packet_rcode(&reply), DNS_RCODE_SUCCESS);
    assert!(dns_packet_do(&reply) && reply.ad());
    let opt = reply.opt().unwrap();
    assert_eq!(opt.key.class, ADVERTISE_DATAGRAM_SIZE_MAX);
    if nsid_string().is_some() {
        let nsid = String::from_utf8_lossy(opt.generic().unwrap());
        assert!(nsid.ends_with(".resolved.systemd.io"), "{nsid}");
    }

    // The connection goes away with the client.
    drop(stub.tcp);
    while !stub.m.dns_streams.is_empty() {
        sd_event::run(&mut stub.m, USEC_PER_SEC).unwrap();
    }
    manager_dns_stub_stop(&mut stub.m);
    assert!(stub.m.dns_stub_udp_event_source.is_none());
}

/// Waits for a query to the server, and sends these records back.
fn serve(
    stub: &mut Stub,
    server: &std::net::UdpSocket,
    records: &[Rc<DnsResourceRecord>],
) -> DnsPacket {
    let mut buffer = [0; 1500];
    for _ in 0..1000 {
        if let Ok((n, sender)) = server.recv_from(&mut buffer) {
            let request = dns_packet_new_from_data(DnsProtocol::Dns, buffer[..n].to_vec()).unwrap();
            dns_packet_extract(&request).unwrap();

            let mut reply = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();
            dns_packet_append_question(&mut reply, &request.question()).unwrap();
            for rr in records {
                dns_packet_append_rr(&mut reply, rr, DnsAnswerFlags::empty()).unwrap();
            }
            dns_packet_append_opt(&mut reply, 1232, dns_packet_do(&request), false, None, 0)
                .unwrap();
            reply.set_id(request.id());
            reply.set_flags(dns_packet_make_flags(
                true, 0, false, false, true, true, true, false, 0,
            ));
            reply.set_qdcount(1);
            reply.set_ancount(records.len() as u16);
            reply.set_arcount(1);
            server.send_to(reply.data(), sender).unwrap();
            return request;
        }
        sd_event::run(&mut stub.m, 10 * USEC_PER_MSEC).unwrap();
    }
    panic!("nobody asked");
}

#[test]
fn from_a_server_to_the_client() {
    use crate::dns_server::{DnsServerType, dns_server_new};

    let mut stub = Stub::new();
    let server = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    server.set_nonblocking(true).unwrap();
    let link = crate::link::link_new(&mut stub.m, 1).unwrap();
    link.mtu.set(1500);
    let scope = crate::dns_scope::dns_scope_new(
        &mut stub.m,
        crate::dns_scope::DnsScopeOrigin::Link,
        Some(&link),
        None,
        DnsProtocol::Dns,
        AF_UNSPEC,
    )
    .unwrap();
    dns_server_new(
        &mut stub.m,
        DnsServerType::Link,
        Some(&link),
        None,
        Ipv4Addr::LOCALHOST.into(),
        server.local_addr().unwrap().port(),
        1,
        None,
        crate::conf::ResolveConfigSource::Dbus,
    )
    .unwrap();

    let cname = rr(
        DNS_TYPE_CNAME,
        "www.example.com",
        DnsRData::Ptr("example.com".into()),
    );

    // The first packet has the CNAME only, so that we have to ask for the rest. The client gets all of it at once.
    let p = request(DNS_TYPE_A, "www.example.com", 77);
    stub.udp.send(p.data()).unwrap();
    serve(&mut stub, &server, std::slice::from_ref(&cname));
    // The client is impatient and asks again, which gets it no second reply.
    stub.udp.send(p.data()).unwrap();
    let second = serve(&mut stub, &server, &[a("example.com", 1)]);
    assert_eq!(
        dns_question_first_name(&second.question()),
        Some("example.com")
    );

    let mut buffer = [0; 1500];
    let n = stub.receive(&mut buffer, false);
    let reply = stub.check(&p, &buffer[..n]);
    let records: Vec<_> = reply.answer().iter().map(|i| i.rr.to_string()).collect();
    assert_eq!(
        records,
        [
            "www.example.com IN CNAME example.com",
            "example.com IN A 192.0.2.1"
        ]
    );
    assert!(!reply.aa() && !reply.ad());
    assert_eq!((reply.ancount(), reply.arcount()), (2, 0));

    let r = stub.udp.recv(&mut buffer);
    assert_eq!(r.unwrap_err().kind(), std::io::ErrorKind::WouldBlock);

    // With DO the client gets the packet of the server, but not its claim that all is authentic.
    let mut p = request(DNS_TYPE_A, "www.example.net", 78);
    dns_packet_append_opt(&mut p, 1232, true, false, None, 0).unwrap();
    let p = dns_packet_dup(&p).unwrap();
    dns_packet_extract(&p).unwrap();
    stub.udp.send(p.data()).unwrap();
    let asked = serve(&mut stub, &server, &[a("www.example.net", 2), cname]);
    assert_eq!(
        dns_question_first_name(&asked.question()),
        Some("www.example.net")
    );
    let n = stub.receive(&mut buffer, false);
    let reply = stub.check(&p, &buffer[..n]);
    assert_eq!(reply.ancount(), 2);
    assert!(!reply.ad() && !reply.aa());
    assert_eq!(reply.opt().unwrap().key.class, ADVERTISE_DATAGRAM_SIZE_MAX);

    assert!(scope.query_candidates.is_empty());
    crate::link::link_free(&mut stub.m, &link);
    manager_dns_stub_stop(&mut stub.m);
}
