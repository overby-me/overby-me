//! Upstream'"'"'s test-dns-packet-append.c, mostly translated by a script. The rows of the packets are those of upstream.

use std::net::Ipv4Addr;

use super::*;
use crate::dns_question::dns_question_add;

// dns_packet_set_flags()

#[test]
fn packet_set_flags_dns_checking_enabled() {
    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();
    dns_packet_set_flags(&mut packet, false, false);

    assert!(!packet.qr());
    assert_eq!(packet.opcode(), 0);
    assert!(!packet.aa());
    assert!(!packet.tc());
    assert!(packet.rd());

    assert!(!packet.ra());
    assert!(!packet.ad());
    assert!(!packet.cd());
    assert_eq!(dns_packet_rcode(&packet), 0);
}

#[test]
fn packet_set_flags_dns_checking_disabled() {
    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();
    dns_packet_set_flags(&mut packet, true, false);

    assert!(!packet.qr());
    assert_eq!(packet.opcode(), 0);
    assert!(!packet.aa());
    assert!(!packet.tc());
    assert!(packet.rd());

    assert!(!packet.ra());
    assert!(!packet.ad());
    assert!(packet.cd());
    assert_eq!(dns_packet_rcode(&packet), 0);
}

#[test]
fn packet_set_flags_llmnr() {
    let mut packet = dns_packet_new(DnsProtocol::Llmnr, 0, DNS_PACKET_SIZE_MAX).unwrap();
    dns_packet_set_flags(&mut packet, true, false);

    assert!(!packet.qr());
    assert_eq!(packet.opcode(), 0);
    assert!(!packet.aa());
    assert!(!packet.tc());
    assert!(!packet.rd());

    assert!(!packet.ra());
    assert!(!packet.ad());
    assert!(!packet.cd());
    assert_eq!(dns_packet_rcode(&packet), 0);
}

#[test]
fn packet_set_flags_mdns_not_truncated() {
    let mut packet = dns_packet_new(DnsProtocol::Mdns, 0, DNS_PACKET_SIZE_MAX).unwrap();
    dns_packet_set_flags(&mut packet, true, false);

    assert!(!packet.qr());
    assert_eq!(packet.opcode(), 0);
    assert!(!packet.aa());
    assert!(!packet.tc());
    assert!(!packet.rd());

    assert!(!packet.ra());
    assert!(!packet.ad());
    assert!(!packet.cd());
    assert_eq!(dns_packet_rcode(&packet), 0);
}

#[test]
fn packet_set_flags_mdns_truncated() {
    let mut packet = dns_packet_new(DnsProtocol::Mdns, 0, DNS_PACKET_SIZE_MAX).unwrap();
    dns_packet_set_flags(&mut packet, true, true);

    assert!(!packet.qr());
    assert_eq!(packet.opcode(), 0);
    assert!(!packet.aa());
    assert!(packet.tc());
    assert!(!packet.rd());

    assert!(!packet.ra());
    assert!(!packet.ad());
    assert!(!packet.cd());
    assert_eq!(dns_packet_rcode(&packet), 0);
}

// dns_packet_new_query()

#[test]
fn packet_new_query_checking_enabled() {
    let packet = dns_packet_new_query(DnsProtocol::Dns, 0, false).unwrap();

    assert!(!packet.tc());
    assert!(!packet.cd());
}

#[test]
fn packet_new_query_checking_disabled() {
    let packet = dns_packet_new_query(DnsProtocol::Dns, 0, true).unwrap();

    assert!(!packet.tc());
    assert!(packet.cd());
}

// dns_packet_append_key()

#[test]
fn packet_append_key_single_a() {
    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        false,
        0,
        false,
        false,
        true,
        false,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    packet.set_qdcount(1);

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "www.example.com");
    dns_packet_append_key(&mut packet, &key, DnsAnswerFlags::empty()).unwrap();

    check_data(
        &packet,
        &[
            &[0x00, 0x2a, BIT_RD, DNS_RCODE_SUCCESS as u8],
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x03www", // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
        ],
    );
}

#[test]
fn packet_append_key_single_soa_any_class() {
    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        false,
        0,
        false,
        false,
        true,
        false,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    packet.set_qdcount(1);

    let key = dns_resource_key_new(DNS_CLASS_ANY, DNS_TYPE_SOA, "www.example.com");
    dns_packet_append_key(&mut packet, &key, DnsAnswerFlags::empty()).unwrap();

    check_data(
        &packet,
        &[
            &[0x00, 0x2a, BIT_RD, DNS_RCODE_SUCCESS as u8],
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x03www", // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x06", // SOA
            b"\x00\xff", // ANY
        ],
    );
}

#[test]
fn packet_append_key_cache_flush_mdns() {
    let mut packet = dns_packet_new(DnsProtocol::Mdns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        true,
        0,
        true,
        false,
        false,
        false,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    packet.set_ancount(1);

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "example.local");
    dns_packet_append_key(&mut packet, &key, DnsAnswerFlags::CACHE_FLUSH).unwrap();

    check_data(
        &packet,
        &[
            &[0x00, 0x2a, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x05local",
            b"\x00",
            b"\x00\x01", // A
            // IN + cache-flush
            b"\x80\x01",
        ],
    );
}

// The cache-flush bit is defined for mDNS only. RRs taken from our mDNS zone carry
// DNS_ANSWER_CACHE_FLUSH, but when they are sent out via the DNS stub the bit must not end up in the
// CLASS field, where it would be parsed as class 32769. See RFC 6762, section 10.2.
#[test]
fn packet_append_key_cache_flush_dns() {
    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        true,
        0,
        true,
        false,
        false,
        false,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    packet.set_ancount(1);

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "example.local");
    dns_packet_append_key(&mut packet, &key, DnsAnswerFlags::CACHE_FLUSH).unwrap();

    check_data(
        &packet,
        &[
            &[0x00, 0x2a, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x05local",
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
        ],
    );
}

// mDNS probes carry the proposed RRs from our mDNS zone in the Authority Section. Those items carry
// DNS_ANSWER_CACHE_FLUSH, but the cache-flush bit is only set in responses, never in queries. See RFC 6762,
// sections 8.2 and 10.2.
#[test]
fn packet_append_key_cache_flush_mdns_query() {
    let mut packet = dns_packet_new(DnsProtocol::Mdns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_flags(dns_packet_make_flags(
        false,
        0,
        false,
        false,
        false,
        false,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    packet.set_nscount(1);

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "example.local");
    dns_packet_append_key(&mut packet, &key, DnsAnswerFlags::CACHE_FLUSH).unwrap();

    check_data(
        &packet,
        &[
            &[0x00, 0x00, 0x00, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x01\x00\x00",
            b"\x07example", // name
            b"\x05local",
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
        ],
    );
}

// dns_packet_append_question()

#[test]
fn packet_append_question_compression() {
    let mut question = dns_question_new(3);

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "www.example.com");
    dns_question_add(&mut question, &key, DnsQuestionFlags::empty()).unwrap();

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_MX, "mail.example.com");
    dns_question_add(&mut question, &key, DnsQuestionFlags::empty()).unwrap();

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_SOA, "host.mail.example.com");
    dns_question_add(&mut question, &key, DnsQuestionFlags::empty()).unwrap();

    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        false,
        0,
        false,
        false,
        true,
        false,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    packet.set_qdcount(dns_question_size(&question) as u16);

    dns_packet_append_question(&mut packet, &question).unwrap();

    check_data(
        &packet,
        &[
            &[0x00, 0x2a, BIT_RD, DNS_RCODE_SUCCESS as u8],
            b"\x00\x03\x00\x00\x00\x00\x00\x00",
            b"\x03www", // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
            b"\x04mail", // name
            b"\xc0\x10",
            b"\x00\x0f", // MX
            b"\x00\x01", // IN
            b"\x04host", // name
            b"\xc0\x21",
            b"\x00\x06", // SOA
            b"\x00\x01", // IN
        ],
    );
}

// dns_packet_append_opt()

#[test]
fn packet_append_opt_basic() {
    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        false,
        0,
        false,
        false,
        true,
        false,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));

    dns_packet_append_opt(&mut packet, 512, false, false, None, 0).unwrap();

    check_data(
        &packet,
        &[
            &[0x00, 0x2a, BIT_RD, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // root
            b"\x00\x29", // OPT
            b"\x02\x00", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x00\x00", // flags
            b"\x00\x00", // rdata
        ],
    );
}

#[test]
fn packet_append_opt_change_max_udp() {
    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        false,
        0,
        false,
        false,
        true,
        false,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));

    dns_packet_append_opt(&mut packet, 4100, false, false, None, 0).unwrap();

    check_data(
        &packet,
        &[
            &[0x00, 0x2a, BIT_RD, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // root
            b"\x00\x29", // OPT
            b"\x10\x04", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x00\x00", // flags
            b"\x00\x00", // rdata
        ],
    );
}

#[test]
fn packet_append_opt_dnssec_ok() {
    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        false,
        0,
        false,
        false,
        true,
        false,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));

    dns_packet_append_opt(&mut packet, 512, true, false, None, 0).unwrap();

    check_data(
        &packet,
        &[
            &[0x00, 0x2a, BIT_RD, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // root
            b"\x00\x29", // OPT
            b"\x02\x00", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x80\x00", // flags
            b"\x00\x00", // rdata
        ],
    );
}

#[test]
fn packet_append_opt_rcode() {
    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        false,
        0,
        false,
        false,
        true,
        false,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));

    dns_packet_append_opt(&mut packet, 512, false, false, None, 0x97a).unwrap();

    check_data(
        &packet,
        &[
            &[0x00, 0x2a, BIT_RD, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // root
            b"\x00\x29", // OPT
            b"\x02\x00", // udp max
            b"\x97",     // rcode
            b"\x00",     // version
            b"\x00\x00", // flags
            b"\x00\x00", // rdata
        ],
    );
}

#[test]
fn packet_append_opt_nsid() {
    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        false,
        0,
        false,
        false,
        true,
        false,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));

    dns_packet_append_opt(&mut packet, 512, false, false, Some("nsid.example.com"), 0).unwrap();

    check_data(
        &packet,
        &[
            &[0x00, 0x2a, BIT_RD, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // root
            b"\x00\x29", // OPT
            b"\x02\x00", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x00\x00", // flags
            b"\x00\x14", // rdata
            b"\x00\x03",
            b"\x00\x10",
            b"nsid.exa",
            b"mple.com",
        ],
    );
}

#[test]
fn packet_append_key_and_opt() {
    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        false,
        0,
        false,
        false,
        true,
        false,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    packet.set_qdcount(1);

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "example.com");
    dns_packet_append_key(&mut packet, &key, DnsAnswerFlags::empty()).unwrap();

    dns_packet_append_opt(&mut packet, 512, false, false, None, 0).unwrap();

    check_data(
        &packet,
        &[
            &[0x00, 0x2a, BIT_RD, DNS_RCODE_SUCCESS as u8],
            b"\x00\x01\x00\x00\x00\x00\x00\x01",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
            b"\x00",     // root
            b"\x00\x29", // OPT
            b"\x02\x00", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x00\x00", // flags
            b"\x00\x00", // rdata
        ],
    );
}

#[test]
fn packet_truncate_opt() {
    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        false,
        0,
        false,
        false,
        true,
        false,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    packet.set_qdcount(1);

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "example.com");
    dns_packet_append_key(&mut packet, &key, DnsAnswerFlags::empty()).unwrap();

    dns_packet_append_opt(&mut packet, 512, false, false, None, 0).unwrap();

    assert!(dns_packet_truncate_opt(&mut packet).unwrap());

    check_data(
        &packet,
        &[
            &[0x00, 0x2a, BIT_RD, DNS_RCODE_SUCCESS as u8],
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
        ],
    );
}

// dns_packet_patch_max_udp_size()

#[test]
fn packet_patch_max_udp_size() {
    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        false,
        0,
        false,
        false,
        true,
        false,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));

    dns_packet_append_opt(&mut packet, 512, false, false, None, 0).unwrap();

    assert!(dns_packet_patch_max_udp_size(&mut packet, 4097).unwrap());

    check_data(
        &packet,
        &[
            &[0x00, 0x2a, BIT_RD, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // root
            b"\x00\x29", // OPT
            b"\x10\x01", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x00\x00", // flags
            b"\x00\x00", // rdata
        ],
    );
}

#[test]
fn packet_patch_max_udp_size_no_opt() {
    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        false,
        0,
        false,
        false,
        true,
        false,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));

    assert!(!dns_packet_patch_max_udp_size(&mut packet, 4097).unwrap());

    check_data(
        &packet,
        &[
            &[0x00, 0x2a, BIT_RD, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x00",
        ],
    );
}

// dns_packet_dup()

#[test]
fn packet_dup() {
    let mut answer = dns_answer_new(1);
    dns_answer_add(
        &mut answer,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_A,
            "example.com",
            3601,
            DnsRData::A(Ipv4Addr::from_bits(0xc0a8017f)),
        ),
        1,
        DnsAnswerFlags::empty(),
        None,
    )
    .unwrap();

    let mut p1 = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();
    p1.set_id(42);
    p1.set_flags(dns_packet_make_flags(
        true,
        0,
        true,
        false,
        true,
        true,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    p1.set_ancount(dns_answer_size(&answer) as u16);
    dns_packet_append_answer(&mut p1, &answer, &mut 0).unwrap();

    check_data(
        &dns_packet_dup(&p1).unwrap(),
        &[
            &[
                0x00,
                0x2a,
                BIT_QR | BIT_AA | BIT_RD,
                BIT_RA | DNS_RCODE_SUCCESS as u8,
            ],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x01",         // A
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x11", // ttl
            b"\x00\x04",         // rdata
            b"\xc0\xa8\x01\x7f", // ip
        ],
    );
}

// dns_packet_append_answer()

#[test]
fn packet_append_answer_single_a() {
    let mut answer = dns_answer_new(1);
    dns_answer_add(
        &mut answer,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_A,
            "example.com",
            3601,
            DnsRData::A(Ipv4Addr::from_bits(0xc0a8017f)),
        ),
        1,
        DnsAnswerFlags::empty(),
        None,
    )
    .unwrap();

    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        true,
        0,
        true,
        false,
        true,
        true,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    packet.set_ancount(dns_answer_size(&answer) as u16);

    dns_packet_append_answer(&mut packet, &answer, &mut 0).unwrap();

    check_data(
        &packet,
        &[
            &[
                0x00,
                0x2a,
                BIT_QR | BIT_AA | BIT_RD,
                BIT_RA | DNS_RCODE_SUCCESS as u8,
            ],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x01",         // A
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x11", // ttl
            b"\x00\x04",         // rdata
            b"\xc0\xa8\x01\x7f", // ip
        ],
    );
}

#[test]
fn packet_append_answer_single_ns() {
    let mut answer = dns_answer_new(1);
    dns_answer_add(
        &mut answer,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_NS,
            "example.com",
            3601,
            DnsRData::Ptr("ns1.example.com".into()),
        ),
        1,
        DnsAnswerFlags::empty(),
        None,
    )
    .unwrap();

    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        true,
        0,
        true,
        false,
        true,
        true,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    packet.set_ancount(dns_answer_size(&answer) as u16);

    dns_packet_append_answer(&mut packet, &answer, &mut 0).unwrap();

    check_data(
        &packet,
        &[
            &[
                0x00,
                0x2a,
                BIT_QR | BIT_AA | BIT_RD,
                BIT_RA | DNS_RCODE_SUCCESS as u8,
            ],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x02",         // NS
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x11", // ttl
            b"\x00\x06",         // rdata
            b"\x03ns1",          // name
            b"\xc0\x0c",
        ],
    );
}

#[test]
fn packet_append_answer_single_cname() {
    let mut answer = dns_answer_new(1);
    dns_answer_add(
        &mut answer,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_CNAME,
            "www.example.com",
            3601,
            DnsRData::Ptr("example.com".into()),
        ),
        1,
        DnsAnswerFlags::empty(),
        None,
    )
    .unwrap();

    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        true,
        0,
        true,
        false,
        true,
        true,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    packet.set_ancount(dns_answer_size(&answer) as u16);

    dns_packet_append_answer(&mut packet, &answer, &mut 0).unwrap();

    check_data(
        &packet,
        &[
            &[
                0x00,
                0x2a,
                BIT_QR | BIT_AA | BIT_RD,
                BIT_RA | DNS_RCODE_SUCCESS as u8,
            ],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x03www", // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x05",         // CNAME
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x11", // ttl
            b"\x00\x02",         // rdata
            b"\xc0\x10",         // name
        ],
    );
}

#[test]
fn packet_append_answer_single_hinfo() {
    let mut answer = dns_answer_new(1);
    dns_answer_add(
        &mut answer,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_HINFO,
            "example.com",
            3601,
            DnsRData::Hinfo(Hinfo {
                cpu: "x64".into(),
                os: "GNU/Linux".into(),
            }),
        ),
        1,
        DnsAnswerFlags::empty(),
        None,
    )
    .unwrap();

    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        true,
        0,
        true,
        false,
        true,
        true,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    packet.set_ancount(dns_answer_size(&answer) as u16);

    dns_packet_append_answer(&mut packet, &answer, &mut 0).unwrap();

    check_data(
        &packet,
        &[
            &[
                0x00,
                0x2a,
                BIT_QR | BIT_AA | BIT_RD,
                BIT_RA | DNS_RCODE_SUCCESS as u8,
            ],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x0d",         // HINFO
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x11", // ttl
            b"\x00\x0e",         // rdata
            b"\x03x64",          // cpu
            b"\x09GNU/Linux",    // os
        ],
    );
}

#[test]
fn packet_append_answer_single_ptr() {
    let mut answer = dns_answer_new(1);
    dns_answer_add(
        &mut answer,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_PTR,
            "127.1.168.192.in-addr.arpa",
            3601,
            DnsRData::Ptr("example.com".into()),
        ),
        1,
        DnsAnswerFlags::empty(),
        None,
    )
    .unwrap();

    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        true,
        0,
        true,
        false,
        true,
        true,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    packet.set_ancount(dns_answer_size(&answer) as u16);

    dns_packet_append_answer(&mut packet, &answer, &mut 0).unwrap();

    check_data(
        &packet,
        &[
            &[
                0x00,
                0x2a,
                BIT_QR | BIT_AA | BIT_RD,
                BIT_RA | DNS_RCODE_SUCCESS as u8,
            ],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x03127", // name
            b"\x011",
            b"\x03168",
            b"\x03192",
            b"\x07in-addr",
            b"\x04arpa",
            b"\x00",
            b"\x00\x0c",         // PTR
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x11", // ttl
            b"\x00\x0d",         // rdata
            b"\x07example",      // name
            b"\x03com",
            b"\x00",
        ],
    );
}

// Reverse lookups for link-local addresses are answered from resolved's own mDNS zone, whose answer
// items carry DNS_ANSWER_CACHE_FLUSH. When such an RR is handed to a client of the DNS stub the
// cache-flush bit must be dropped, otherwise the client sees CLASS32769 instead of IN.
#[test]
fn packet_append_answer_single_ptr_ip6_cache_flush() {
    let mut answer = dns_answer_new(1);
    dns_answer_add(
        &mut answer,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_PTR,
            "1.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.8.e.f.ip6.arpa",
            120,
            DnsRData::Ptr("example.local".into()),
        ),
        1,
        DnsAnswerFlags::CACHE_FLUSH,
        None,
    )
    .unwrap();

    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        true,
        0,
        true,
        false,
        true,
        true,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    packet.set_ancount(dns_answer_size(&answer) as u16);

    dns_packet_append_answer(&mut packet, &answer, &mut 0).unwrap();

    check_data(
        &packet,
        &[
            &[
                0x00,
                0x2a,
                BIT_QR | BIT_AA | BIT_RD,
                BIT_RA | DNS_RCODE_SUCCESS as u8,
            ],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x011\x010\x010\x010\x010\x010\x010\x010", // name
            b"\x010\x010\x010\x010\x010\x010\x010\x010",
            b"\x010\x010\x010\x010\x010\x010\x010\x010",
            b"\x010\x010\x010\x010\x010\x018\x01e\x01f",
            b"\x03ip6",
            b"\x04arpa",
            b"\x00",
            b"\x00\x0c",         // PTR
            b"\x00\x01",         // IN
            b"\x00\x00\x00\x78", // ttl
            b"\x00\x0f",         // rdata
            b"\x07example",      // name
            b"\x05local",
            b"\x00",
        ],
    );
}

#[test]
fn packet_append_answer_single_mx() {
    let mut answer = dns_answer_new(1);
    dns_answer_add(
        &mut answer,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_MX,
            "example.com",
            3601,
            DnsRData::Mx(Mx {
                priority: 9,
                exchange: "mail.example.com".into(),
            }),
        ),
        1,
        DnsAnswerFlags::empty(),
        None,
    )
    .unwrap();

    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        true,
        0,
        true,
        false,
        true,
        true,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    packet.set_ancount(dns_answer_size(&answer) as u16);

    dns_packet_append_answer(&mut packet, &answer, &mut 0).unwrap();

    check_data(
        &packet,
        &[
            &[
                0x00,
                0x2a,
                BIT_QR | BIT_AA | BIT_RD,
                BIT_RA | DNS_RCODE_SUCCESS as u8,
            ],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x0f",         // MX
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x11", // ttl
            b"\x00\x09",         // rdata
            b"\x00\x09",         // priority
            b"\x04mail",         // name
            b"\xc0\x0c",
        ],
    );
}

#[test]
fn packet_append_answer_single_txt() {
    let mut answer = dns_answer_new(1);
    dns_answer_add(
        &mut answer,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_TXT,
            "example.com",
            3601,
            DnsRData::Txt(vec![b"hi".to_vec(), b"world".to_vec()]),
        ),
        1,
        DnsAnswerFlags::empty(),
        None,
    )
    .unwrap();

    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        true,
        0,
        true,
        false,
        true,
        true,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    packet.set_ancount(dns_answer_size(&answer) as u16);

    dns_packet_append_answer(&mut packet, &answer, &mut 0).unwrap();

    check_data(
        &packet,
        &[
            &[
                0x00,
                0x2a,
                BIT_QR | BIT_AA | BIT_RD,
                BIT_RA | DNS_RCODE_SUCCESS as u8,
            ],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x10",         // TXT
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x11", // ttl
            b"\x00\x09",         // rdata
            b"\x02hi",
            b"\x05world",
        ],
    );
}

#[test]
fn packet_append_answer_single_loc() {
    let mut answer = dns_answer_new(1);
    dns_answer_add(
        &mut answer,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_LOC,
            "example.com",
            3601,
            DnsRData::Loc(Loc {
                version: 0,
                size: 0x29,
                horiz_pre: 0x34,
                vert_pre: 0x53,
                latitude: 2332887285,
                longitude: 2146974024,
                altitude: 10000000,
            }),
        ),
        1,
        DnsAnswerFlags::empty(),
        None,
    )
    .unwrap();

    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        true,
        0,
        true,
        false,
        true,
        true,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    packet.set_ancount(dns_answer_size(&answer) as u16);

    dns_packet_append_answer(&mut packet, &answer, &mut 0).unwrap();

    check_data(
        &packet,
        &[
            &[
                0x00,
                0x2a,
                BIT_QR | BIT_AA | BIT_RD,
                BIT_RA | DNS_RCODE_SUCCESS as u8,
            ],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x1d",         // LOC
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x11", // ttl
            b"\x00\x10",         // rdata
            b"\x00",             // version
            b"\x29",             // size
            b"\x34",             // horiz pre
            b"\x53",             // vert pre
            b"\x8b\x0d\x08\xf5", // latitude
            b"\x7f\xf8\x39\x48", // longitude
            b"\x00\x98\x96\x80", // altitude
        ],
    );
}

#[test]
fn packet_append_answer_single_srv() {
    let mut answer = dns_answer_new(1);
    dns_answer_add(
        &mut answer,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_SRV,
            "_ldap._tcp.example.com",
            3601,
            DnsRData::Srv(Srv {
                priority: 17185,
                weight: 25976,
                port: 389,
                name: "cloud.example.com".into(),
            }),
        ),
        1,
        DnsAnswerFlags::empty(),
        None,
    )
    .unwrap();

    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        true,
        0,
        true,
        false,
        true,
        true,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    packet.set_ancount(dns_answer_size(&answer) as u16);

    dns_packet_append_answer(&mut packet, &answer, &mut 0).unwrap();

    check_data(
        &packet,
        &[
            &[
                0x00,
                0x2a,
                BIT_QR | BIT_AA | BIT_RD,
                BIT_RA | DNS_RCODE_SUCCESS as u8,
            ],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x05_ldap", // name
            b"\x04_tcp",
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x21",         // SRV
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x11", // ttl
            b"\x00\x19",         // rdata
            b"\x43\x21",         // priority
            b"\x65\x78",         // weight
            b"\x01\x85",         // port
            b"\x05cloud",        // name
            b"\x07example",
            b"\x03com",
            b"\x00",
        ],
    );
}

#[test]
fn packet_append_answer_single_naptr() {
    let mut answer = dns_answer_new(1);
    dns_answer_add(
        &mut answer,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_NAPTR,
            "4.3.2.1.5.5.5.0.0.8.1.e164.arpa",
            3601,
            DnsRData::Naptr(Naptr {
                order: 102,
                preference: 10,
                flags: "U".into(),
                services: "E2U+sip".into(),
                regexp: "!^.*$!sip:customer-service@example.com!".into(),
                replacement: "_sip._udp.example.com".into(),
            }),
        ),
        1,
        DnsAnswerFlags::empty(),
        None,
    )
    .unwrap();

    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        true,
        0,
        true,
        false,
        true,
        true,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    packet.set_ancount(dns_answer_size(&answer) as u16);

    dns_packet_append_answer(&mut packet, &answer, &mut 0).unwrap();

    check_data(
        &packet,
        &[
            &[
                0x00,
                0x2a,
                BIT_QR | BIT_AA | BIT_RD,
                BIT_RA | DNS_RCODE_SUCCESS as u8,
            ],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x014\x013\x012\x011", // name
            b"\x015\x015\x015",
            b"\x010\x010\x018\x011",
            b"\x04e164",
            b"\x04arpa",
            b"\x00",
            b"\x00\x23",         // NAPTR
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x11", // ttl
            b"\x00\x4d",         // rdata
            b"\x00\x66",         // order
            b"\x00\x0a",         // pref
            b"\x01U",            // flags
            b"\x07E2U+sip",      // services
            b"\x27",             // regexp
            b"!^.*$!si",
            b"p:custom",
            b"er-servi",
            b"ce@examp",
            b"le.com!",
            b"\x04_sip", // replace
            b"\x04_udp",
            b"\x07example",
            b"\x03com",
            b"\x00",
        ],
    );
}

#[test]
fn packet_append_answer_rrsig_with_a() {
    let mut answer = dns_answer_new(2);

    dns_answer_add(
        &mut answer,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_A,
            "www.example.com",
            3601,
            DnsRData::A(Ipv4Addr::from_bits(0xc0a8017f)),
        ),
        1,
        DnsAnswerFlags::empty(),
        None,
    )
    .unwrap();

    dns_answer_add(
        &mut answer,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_RRSIG,
            "www.example.com",
            3601,
            DnsRData::Rrsig(Rrsig {
                type_covered: DNS_TYPE_A,
                algorithm: DNSSEC_ALGORITHM_ECC,
                labels: 3,
                original_ttl: 3600,
                expiration: 1720361303,
                inception: 1717769303,
                key_tag: 0x1234,
                signer: "example.com".into(),
                signature: b"\xfe\xdc\xba\x98\x76\x54\x32\x10".to_vec(),
            }),
        ),
        1,
        DnsAnswerFlags::empty(),
        None,
    )
    .unwrap();

    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        true,
        0,
        true,
        false,
        true,
        true,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    packet.set_ancount(dns_answer_size(&answer) as u16);

    dns_packet_append_answer(&mut packet, &answer, &mut 0).unwrap();

    check_data(
        &packet,
        &[
            &[
                0x00,
                0x2a,
                BIT_QR | BIT_AA | BIT_RD,
                BIT_RA | DNS_RCODE_SUCCESS as u8,
            ],
            b"\x00\x00\x00\x02\x00\x00\x00\x00",
            b"\x03www", // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x01",         // A
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x11", // ttl
            b"\x00\x04",         // rdata
            b"\xc0\xa8\x01\x7f", // ip
            b"\xc0\x0c",         // name
            b"\x00\x2e",         // RRSIG
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x11", // ttl
            b"\x00\x27",         // rdata
            b"\x00\x01",         // type
            b"\x04",             // algo
            b"\x03",             // labels
            b"\x00\x00\x0e\x10", // orig ttl
            b"\x66\x8a\xa1\x57", // expiry
            b"\x66\x63\x14\x57", // inception
            b"\x12\x34",         // key tag
            b"\x07example",      // signer
            b"\x03com",
            b"\x00",
            b"\xfe\xdc\xba\x98\x76\x54\x32\x10", // signature
        ],
    );
}

#[test]
fn packet_append_answer_single_svcb() {
    let mut answer = dns_answer_new(1);
    dns_answer_add(
        &mut answer,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_SVCB,
            "_443._wss.example.com",
            3601,
            DnsRData::Svcb(Svcb {
                priority: 9,
                target_name: "sock.example.com".into(),
                params: vec![
                    svcb_param(DNS_SVC_PARAM_KEY_MANDATORY, b"\x00\x01\x00\x03"),
                    svcb_param(DNS_SVC_PARAM_KEY_ALPN, b"\x09websocket"),
                    svcb_param(DNS_SVC_PARAM_KEY_NO_DEFAULT_ALPN, b""),
                    svcb_param(DNS_SVC_PARAM_KEY_PORT, b"\x01\xbb"),
                    svcb_param(
                        DNS_SVC_PARAM_KEY_IPV4HINT,
                        b"\x72\x84\xfd\x3a\x48\xbc\xc7\xc0",
                    ),
                    svcb_param(
                        DNS_SVC_PARAM_KEY_IPV6HINT,
                        b"\xf2\x34\x32\x2e\xb8\x25\x38\x35\x2f\xd7\xdb\x7b\x28\x7e\x60\xbb",
                    ),
                ],
            }),
        ),
        1,
        DnsAnswerFlags::empty(),
        None,
    )
    .unwrap();

    let mut packet = dns_packet_new(DnsProtocol::Dns, 0, DNS_PACKET_SIZE_MAX).unwrap();

    packet.set_id(42);
    packet.set_flags(dns_packet_make_flags(
        true,
        0,
        true,
        false,
        true,
        true,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    packet.set_ancount(dns_answer_size(&answer) as u16);

    dns_packet_append_answer(&mut packet, &answer, &mut 0).unwrap();

    check_data(
        &packet,
        &[
            &[
                0x00,
                0x2a,
                BIT_QR | BIT_AA | BIT_RD,
                BIT_RA | DNS_RCODE_SUCCESS as u8,
            ],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x04_443", // name
            b"\x04_wss",
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x40",         // SVCB
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x11", // ttl
            b"\x00\x54",         // rdata
            b"\x00\x09",         // priority
            b"\x04sock",         // target
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x00", // mandatory
            b"\x00\x04",
            b"\x00\x01\x00\x03",
            b"\x00\x01", // alpn
            b"\x00\x0a",
            b"\x09websocket",
            b"\x00\x02", // no-deflt
            b"\x00\x00",
            b"\x00\x03", // port
            b"\x00\x02",
            b"\x01\xbb",
            b"\x00\x04", // ipv4hint
            b"\x00\x08",
            b"\x72\x84\xfd\x3a",
            b"\x48\xbc\xc7\xc0",
            b"\x00\x06", // ipv6hint
            b"\x00\x10",
            b"\xf2\x34\x32\x2e\xb8\x25\x38\x35",
            b"\x2f\xd7\xdb\x7b\x28\x7e\x60\xbb",
        ],
    );
}
#[test]
fn packet_append_key_name_too_long() {
    let mut packet = new(DNS_PACKET_SIZE_MAX);
    let name = format!("www.{}.com", "a".repeat(64));
    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, name);
    assert_eq!(
        dns_packet_append_key(&mut packet, &key, DnsAnswerFlags::empty()),
        Err(Errno::EINVAL)
    );
    assert_eq!(packet.size(), DNS_PACKET_HEADER_SIZE);
}

/// RFC 1035, section 4.1.4: a pointer has both high bits set, and one of them alone is reserved. Here the byte with it points
/// to a real name, which must not be read.
#[test]
fn packet_read_name_rejects_reserved_label_types() {
    for first in [0x40, 0x80] {
        let mut packet = new(DNS_PACKET_SIZE_MAX);
        dns_packet_append_name(&mut packet, "example.org", false, false).unwrap();
        let reserved = [first, DNS_PACKET_HEADER_SIZE as u8];
        let at = dns_packet_append_blob(&mut packet, &reserved).unwrap();
        assert_eq!(read_name(&packet, at), Err(Errno::EBADMSG));
    }
}

fn new(max_size: usize) -> DnsPacket {
    dns_packet_new(DnsProtocol::Dns, 0, max_size).unwrap()
}

fn append_name(packet: &mut DnsPacket, name: &str) -> Result<usize> {
    dns_packet_append_name(packet, name, true, false)
}

fn read_name(packet: &DnsPacket, at: usize) -> Result<String> {
    dns_packet_rewind(packet, at);
    dns_packet_read_name(packet, true)
}

/// Where `name` can be pointed to.
fn mapped(packet: &DnsPacket, name: &str) -> Option<usize> {
    let key = &split_name(name).unwrap()[0].1;
    packet.names.get(key).copied()
}

const OFFSET_MAX: usize = DNS_COMPRESSION_OFFSET_MAX as usize;

#[test]
fn packet_append_name_beyond_compression_pointer_range() {
    let in_range = |packet: &DnsPacket| packet.names.values().all(|n| *n <= OFFSET_MAX);
    let mut packet = new(DNS_PACKET_SIZE_MAX);
    for i in 0.. {
        append_name(&mut packet, &format!("filler{i}.example.com")).unwrap();
        if packet.size() > OFFSET_MAX {
            break;
        }
    }

    // Nothing can point to its first occurrence, so that the others have to be labels again.
    let n_mapped = packet.names.len();
    assert!(append_name(&mut packet, "far.example.org").unwrap() > OFFSET_MAX);
    assert_eq!(packet.names.len(), n_mapped);
    let second = append_name(&mut packet, "far.example.org").unwrap();
    append_name(&mut packet, "far.example.org").unwrap();
    assert_eq!(packet.names.len(), n_mapped);
    assert!(in_range(&packet));

    let before = append_name(&mut packet, "filler0.example.com").unwrap();
    assert_eq!(packet.size(), before + 2);

    assert_eq!(read_name(&packet, second).as_deref(), Ok("far.example.org"));
    assert_eq!(
        read_name(&packet, before).as_deref(),
        Ok("filler0.example.com")
    );

    // Out of range, but with a suffix that is not, as all names of DNS-SD have it with ".local".
    for _ in 0..2 {
        let at = append_name(&mut packet, "far.example.com").unwrap();
        let pointer_at = at + 1 + "far".len();
        assert!(at > OFFSET_MAX);
        assert_eq!(packet.size(), pointer_at + 2);
        assert_eq!(packet.names.len(), n_mapped);
        assert!(in_range(&packet));

        let suffix = mapped(&packet, "example.com").unwrap();
        assert!((1..at).contains(&suffix));
        assert_eq!(
            packet.data()[pointer_at..],
            (DNS_COMPRESSION_POINTER_FLAG | suffix as u16).to_be_bytes()
        );
        assert_eq!(read_name(&packet, at).as_deref(), Ok("far.example.com"));
    }
}

/// An empty packet of `size` bytes.
fn padded(size: usize) -> DnsPacket {
    let mut packet = new(DNS_PACKET_SIZE_MAX);
    dns_packet_append_blob(&mut packet, &vec![0; size - DNS_PACKET_HEADER_SIZE]).unwrap();
    assert_eq!((packet.size(), packet.names.len()), (size, 0));
    packet
}

#[test]
fn packet_append_name_at_compression_offset_max() {
    let mut packet = padded(OFFSET_MAX);
    assert_eq!(append_name(&mut packet, "edge.example.org"), Ok(OFFSET_MAX));
    // Its suffixes are out of reach already.
    assert_eq!(packet.names.len(), 1);

    let before = append_name(&mut packet, "edge.example.org").unwrap();
    assert_eq!(packet.data()[before..], [0xFF, 0xFF]);
    assert_eq!(
        read_name(&packet, before).as_deref(),
        Ok("edge.example.org")
    );

    dns_packet_rewind(&packet, before);
    assert_eq!(dns_packet_read_name(&packet, false), Err(Errno::EBADMSG));
}

#[test]
fn packet_append_name_past_compression_offset_max() {
    let mut packet = padded(OFFSET_MAX + 1);
    assert_eq!(
        append_name(&mut packet, "past.example.org"),
        Ok(OFFSET_MAX + 1)
    );
    assert_eq!(packet.names.len(), 0);

    let before = append_name(&mut packet, "past.example.org").unwrap();
    assert_eq!(packet.size(), before + "past.example.org".len() + 2);
    assert_eq!(
        read_name(&packet, before).as_deref(),
        Ok("past.example.org")
    );
}

/// The same through `dns_packet_append_rr()`, which has to put in the length of the data afterwards.
#[test]
fn packet_append_rr_beyond_compression_pointer_range() {
    const TARGET: &str = "shared.target.example.org";
    let name = |i| format!("{i}.instance.example.com");
    let mut packet = padded(OFFSET_MAX + 1);

    for i in 0..8 {
        let ptr = rr(
            DNS_CLASS_IN,
            DNS_TYPE_PTR,
            &name(i),
            120,
            DnsRData::Ptr(TARGET.into()),
        );
        dns_packet_append_rr(&mut packet, &ptr, DnsAnswerFlags::empty()).unwrap();
    }
    assert_eq!(packet.names.len(), 0);

    dns_packet_rewind(&packet, OFFSET_MAX + 1);
    for i in 0..8 {
        let (parsed, _) = dns_packet_read_rr(&packet).unwrap();
        assert_eq!(parsed.key.type_, DNS_TYPE_PTR);
        assert_eq!(parsed.key.name(), name(i));
        assert_eq!(parsed.ptr(), Some(TARGET));
    }
}

#[test]
fn packet_append_name_rolls_back_on_failure() {
    let fail = |packet: &mut DnsPacket, name| {
        let before = (packet.data().to_vec(), packet.names.clone());
        assert_eq!(append_name(packet, name), Err(Errno::EMSGSIZE));
        assert!((packet.data(), &packet.names) == (&before.0[..], &before.1));
    };

    // Room for the label, but not for the root after it.
    let mut packet = new(DNS_PACKET_HEADER_SIZE + 4);
    fail(&mut packet, "abc");
    append_name(&mut new(DNS_PACKET_HEADER_SIZE + 5), "abc").unwrap();
    fail(&mut packet, "a.b");
    assert_eq!(packet.names.len(), 0);

    // What other calls have added stays.
    let mut packet = new(DNS_PACKET_HEADER_SIZE + 7);
    append_name(&mut packet, "ab").unwrap();
    fail(&mut packet, "cd");
    assert_eq!(packet.names.len(), 1);
    assert_eq!(mapped(&packet, "ab"), Some(DNS_PACKET_HEADER_SIZE));
}
