//! Upstream'"'"'s test-dns-packet-extract.c, translated by a script. The rows of the packets are those of upstream.

use std::net::Ipv4Addr;

use super::*;

// packet header

#[test]
fn packet_header_query_basic() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[b"\x00\x42\x00\x00", b"\x00\x01\x00\x00\x00\x00\x00\x00"],
    );

    assert_eq!(packet.id(), 66);

    assert!(!packet.qr());
    assert_eq!(packet.opcode(), 0);
    assert!(!packet.aa());
    assert!(!packet.tc());
    assert!(!packet.rd());

    assert!(!packet.ra());
    assert!(!packet.ad());
    assert!(!packet.cd());
    assert_eq!(dns_packet_rcode(&packet), 0);

    assert_eq!(packet.qdcount(), 1);
    assert_eq!(packet.ancount(), 0);
    assert_eq!(packet.nscount(), 0);
    assert_eq!(packet.arcount(), 0);
}

#[test]
fn packet_header_query_status_recursion_desired() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, (2 << 3) | BIT_RD, 0x00],
            b"\x01\x53\x00\x00\x00\x00\x00\x00",
        ],
    );

    assert_eq!(packet.id(), 66);

    assert!(!packet.qr());
    assert_eq!(packet.opcode(), 2);
    assert!(!packet.aa());
    assert!(!packet.tc());
    assert!(packet.rd());

    assert!(!packet.ra());
    assert!(!packet.ad());
    assert!(!packet.cd());
    assert_eq!(dns_packet_rcode(&packet), 0);

    assert_eq!(packet.qdcount(), 339);
    assert_eq!(packet.ancount(), 0);
    assert_eq!(packet.nscount(), 0);
    assert_eq!(packet.arcount(), 0);
}

#[test]
fn packet_header_reply_authoritative() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x03\x00\x04\x00\x00\x00\x00",
        ],
    );

    assert_eq!(packet.id(), 66);

    assert!(packet.qr());
    assert_eq!(packet.opcode(), 0);
    assert!(packet.aa());
    assert!(!packet.tc());
    assert!(!packet.rd());

    assert!(!packet.ra());
    assert!(!packet.ad());
    assert!(!packet.cd());
    assert_eq!(dns_packet_rcode(&packet), DNS_RCODE_SUCCESS);

    assert_eq!(packet.qdcount(), 3);
    assert_eq!(packet.ancount(), 4);
    assert_eq!(packet.nscount(), 0);
    assert_eq!(packet.arcount(), 0);
}

#[test]
fn packet_header_reply_nxdomain() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_NXDOMAIN as u8],
            b"\x00\x01\x00\x00\x00\x01\x00\x00",
        ],
    );

    assert_eq!(packet.id(), 66);

    assert!(packet.qr());
    assert_eq!(packet.opcode(), 0);
    assert!(packet.aa());
    assert!(!packet.tc());
    assert!(!packet.rd());

    assert!(!packet.ra());
    assert!(!packet.ad());
    assert!(!packet.cd());
    assert_eq!(dns_packet_rcode(&packet), DNS_RCODE_NXDOMAIN);

    assert_eq!(packet.qdcount(), 1);
    assert_eq!(packet.ancount(), 0);
    assert_eq!(packet.nscount(), 1);
    assert_eq!(packet.arcount(), 0);
}

#[test]
fn packet_header_reply_recursive_non_authoritative() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[
                0x00,
                0x42,
                BIT_QR | BIT_RD,
                BIT_RA | DNS_RCODE_SUCCESS as u8,
            ],
            b"\x05\x03\x0e\x04\x00\x00\x00\x00",
        ],
    );

    assert_eq!(packet.id(), 66);

    assert!(packet.qr());
    assert_eq!(packet.opcode(), 0);
    assert!(!packet.aa());
    assert!(!packet.tc());
    assert!(packet.rd());

    assert!(packet.ra());
    assert!(!packet.ad());
    assert!(!packet.cd());
    assert_eq!(dns_packet_rcode(&packet), DNS_RCODE_SUCCESS);

    assert_eq!(packet.qdcount(), 1283);
    assert_eq!(packet.ancount(), 3588);
    assert_eq!(packet.nscount(), 0);
    assert_eq!(packet.arcount(), 0);
}

#[test]
fn packet_header_reply_delegate() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR, DNS_RCODE_SUCCESS as u8],
            b"\x00\x01\x00\x00\x09\x0d\x0c\x1a",
        ],
    );

    assert_eq!(packet.id(), 66);

    assert!(packet.qr());
    assert_eq!(packet.opcode(), 0);
    assert!(!packet.aa());
    assert!(!packet.tc());
    assert!(!packet.rd());

    assert!(!packet.ra());
    assert!(!packet.ad());
    assert!(!packet.cd());
    assert_eq!(dns_packet_rcode(&packet), DNS_RCODE_SUCCESS);

    assert_eq!(packet.qdcount(), 1);
    assert_eq!(packet.ancount(), 0);
    assert_eq!(packet.nscount(), 2317);
    assert_eq!(packet.arcount(), 3098);
}

#[test]
fn packet_header_reply_dnssec_bits() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[
                0x00,
                0x42,
                BIT_QR | BIT_AA,
                BIT_AD | BIT_CD | DNS_RCODE_SUCCESS as u8,
            ],
            b"\x00\x03\x00\x04\x00\x00\x00\x00",
        ],
    );

    assert_eq!(packet.id(), 66);

    assert!(packet.qr());
    assert_eq!(packet.opcode(), 0);
    assert!(packet.aa());
    assert!(!packet.tc());
    assert!(!packet.rd());

    assert!(!packet.ra());
    assert!(packet.ad());
    assert!(packet.cd());
    assert_eq!(dns_packet_rcode(&packet), DNS_RCODE_SUCCESS);

    assert_eq!(packet.qdcount(), 3);
    assert_eq!(packet.ancount(), 4);
    assert_eq!(packet.nscount(), 0);
    assert_eq!(packet.arcount(), 0);
}

// dns_packet_validate_query()

#[test]
fn packet_validate_query_qr_bit() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR, 0x00],
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x07example",
            b"\x03com",
            b"\x00",
            &[0x00, DNS_TYPE_A as u8],
            &[0x00, DNS_CLASS_IN as u8],
        ],
    );

    assert!(!dns_packet_validate_query(&packet).unwrap());
}

#[test]
fn packet_validate_query_no_qr_bit() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x07example",
            b"\x03com",
            b"\x00",
            &[0x00, DNS_TYPE_A as u8],
            &[0x00, DNS_CLASS_IN as u8],
        ],
    );

    assert!(dns_packet_validate_query(&packet).unwrap());
}

#[test]
fn packet_validate_query_bad_opcode() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, (1 << 3), 0x00],
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x07example",
            b"\x03com",
            b"\x00",
            &[0x00, DNS_TYPE_A as u8],
            &[0x00, DNS_CLASS_IN as u8],
        ],
    );

    assert_eq!(
        dns_packet_validate_query(&packet).err(),
        Some(Errno::EBADMSG)
    );
}

#[test]
fn packet_validate_query_truncated() {
    let mut packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_TC, 0x00],
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x07example",
            b"\x03com",
            b"\x00",
            &[0x00, DNS_TYPE_A as u8],
            &[0x00, DNS_CLASS_IN as u8],
        ],
    );

    assert_eq!(
        dns_packet_validate_query(&packet).err(),
        Some(Errno::EBADMSG)
    );

    packet.protocol = DnsProtocol::Llmnr;
    assert_eq!(
        dns_packet_validate_query(&packet).err(),
        Some(Errno::EBADMSG)
    );
}

#[test]
fn packet_validate_query_no_questions() {
    let mut packet = packet_from(
        DnsProtocol::Dns,
        &[b"\x00\x42\x00\x00", b"\x00\x00\x00\x00\x00\x00\x00\x00"],
    );

    assert_eq!(
        dns_packet_validate_query(&packet).err(),
        Some(Errno::EBADMSG)
    );

    packet.protocol = DnsProtocol::Llmnr;
    assert_eq!(
        dns_packet_validate_query(&packet).err(),
        Some(Errno::EBADMSG)
    );
}

#[test]
fn packet_validate_query_too_many_questions() {
    let mut packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x02\x00\x00\x00\x00\x00\x00",
            b"\x07example",
            b"\x03com",
            b"\x00",
            &[0x00, DNS_TYPE_A as u8],
            &[0x00, DNS_CLASS_IN as u8],
            b"\xc0\x0c",
            &[0x00, DNS_TYPE_AAAA as u8],
            &[0x00, DNS_CLASS_IN as u8],
        ],
    );

    assert_eq!(
        dns_packet_validate_query(&packet).err(),
        Some(Errno::EBADMSG)
    );

    packet.protocol = DnsProtocol::Llmnr;
    assert_eq!(
        dns_packet_validate_query(&packet).err(),
        Some(Errno::EBADMSG)
    );
}

#[test]
fn packet_validate_query_with_answer() {
    let mut packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x01\x00\x01\x00\x00\x00\x00",
            b"\x07example",
            b"\x03com",
            b"\x00",
            &[0x00, DNS_TYPE_A as u8],
            &[0x00, DNS_CLASS_IN as u8],
            b"\xc0\x0c",
            &[0x00, DNS_TYPE_A as u8],
            &[0x00, DNS_CLASS_IN as u8],
            b"\x00\x00\x0e\x10",
            b"\x00\x04",
            b"\xc0\xa8\x01\x7f",
        ],
    );

    assert_eq!(
        dns_packet_validate_query(&packet).err(),
        Some(Errno::EBADMSG)
    );

    packet.protocol = DnsProtocol::Llmnr;
    assert_eq!(
        dns_packet_validate_query(&packet).err(),
        Some(Errno::EBADMSG)
    );
}

#[test]
fn packet_validate_query_llmnr_with_authority() {
    let packet = packet_from(
        DnsProtocol::Llmnr,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x01\x00\x00\x00\x01\x00\x00",
            b"\x07example",
            b"\x03com",
            b"\x00",
            &[0x00, DNS_TYPE_A as u8],
            &[0x00, DNS_CLASS_IN as u8],
            b"\xc0\x0c",
            &[0x00, DNS_TYPE_NS as u8],
            &[0x00, DNS_CLASS_IN as u8],
            b"\x00\x00\x0e\x10",
            b"\x00\x06",
            b"\x03ns1",
            b"\xc0\x0c",
        ],
    );

    assert_eq!(
        dns_packet_validate_query(&packet).err(),
        Some(Errno::EBADMSG)
    );
}

#[test]
fn packet_validate_query_mdns_valid_rcode() {
    let packet = packet_from(
        DnsProtocol::Mdns,
        &[
            &[0x00, 0x42, 0x00, DNS_RCODE_SUCCESS as u8],
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x07example",
            b"\x03com",
            b"\x00",
            &[0x00, DNS_TYPE_A as u8],
            &[0x00, DNS_CLASS_IN as u8],
        ],
    );

    assert!(dns_packet_validate_query(&packet).unwrap());
}

#[test]
fn packet_validate_query_mdns_bad_rcode() {
    let packet = packet_from(
        DnsProtocol::Mdns,
        &[
            &[0x00, 0x42, 0x00, DNS_RCODE_NXDOMAIN as u8],
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x07example",
            b"\x03com",
            b"\x00",
            &[0x00, DNS_TYPE_A as u8],
            &[0x00, DNS_CLASS_IN as u8],
        ],
    );

    assert_eq!(
        dns_packet_validate_query(&packet).err(),
        Some(Errno::EBADMSG)
    );
}

// queries

#[test]
fn packet_query_single() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x03www", // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 1);
    assert_eq!(dns_answer_size(&packet.answer()), 0);

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "www.example.com");
    assert!(dns_question_contains_key(&packet.question(), &key).unwrap());
}

#[test]
fn packet_query_multi() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x02\x00\x00\x00\x00\x00\x00",
            b"\x03www", // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
            b"\x04mail", // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x0f", // MX
            b"\x00\xff", // ANY
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 2);
    assert_eq!(dns_answer_size(&packet.answer()), 0);

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "www.example.com");
    assert!(dns_question_contains_key(&packet.question(), &key).unwrap());

    let key = dns_resource_key_new(DNS_CLASS_ANY, DNS_TYPE_MX, "mail.example.com");
    assert!(dns_question_contains_key(&packet.question(), &key).unwrap());
}

#[test]
fn packet_query_multi_compressed_domain_1() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x02\x00\x00\x00\x00\x00\x00",
            b"\x03www", // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
            b"\x04mail", // name
            b"\x07example",
            b"\xc0\x18",
            b"\x00\x0f", // MX
            b"\x00\xff", // ANY
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 2);
    assert_eq!(dns_answer_size(&packet.answer()), 0);

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "www.example.com");
    assert!(dns_question_contains_key(&packet.question(), &key).unwrap());

    let key = dns_resource_key_new(DNS_CLASS_ANY, DNS_TYPE_MX, "mail.example.com");
    assert!(dns_question_contains_key(&packet.question(), &key).unwrap());
}

#[test]
fn packet_query_multi_compressed_domain_2() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x02\x00\x00\x00\x00\x00\x00",
            b"\x03www", // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x1c", // AAAA
            b"\x00\x01", // IN
            b"\x04mail", // name
            b"\xc0\x10",
            b"\x00\x0f", // MX
            b"\x00\xff", // ANY
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 2);
    assert_eq!(dns_answer_size(&packet.answer()), 0);

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_AAAA, "www.example.com");
    assert!(dns_question_contains_key(&packet.question(), &key).unwrap());

    let key = dns_resource_key_new(DNS_CLASS_ANY, DNS_TYPE_MX, "mail.example.com");
    assert!(dns_question_contains_key(&packet.question(), &key).unwrap());
}

#[test]
fn packet_query_single_missing_bytes() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x03com", // name
            b"\x00",
            b"\x00\x01", // A
                         // missing class
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EMSGSIZE));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_query_single_unknown_class() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x03com", // name
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x20", // ???
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 1);
    assert_eq!(dns_answer_size(&packet.answer()), 0);

    let key = dns_resource_key_new(32, DNS_TYPE_A, "com");
    assert!(dns_question_contains_key(&packet.question(), &key).unwrap());
}

#[test]
fn packet_query_single_unknown_type() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x03com", // name
            b"\x00",
            b"\x00\x50", // ???
            b"\x00\x01", // IN
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 1);
    assert_eq!(dns_answer_size(&packet.answer()), 0);

    let key = dns_resource_key_new(DNS_CLASS_IN, 80, "com");
    assert!(dns_question_contains_key(&packet.question(), &key).unwrap());
}

#[test]
fn packet_query_single_bad_type() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x03com", // name
            b"\x00",
            b"\x00\x29", // OPT
            b"\x00\x01", // IN
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_query_single_long_domain() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x10absorptivenesses", // name
            b"\x10calligraphically",
            b"\x10deacidifications",
            b"\x10ecophysiological",
            b"\x10falsifiabilities",
            b"\x10heterochromatism",
            b"\x10icositetrahedron",
            b"\x10journalistically",
            b"\x10kinaesthetically",
            b"\x10lactovegetarians",
            b"\x10misinterpretable",
            b"\x10nitrosylsulfuric",
            b"\x10objectlessnesses",
            b"\x10partridgeberries",
            b"\x0freasonlessnesse",
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 1);
    assert_eq!(dns_answer_size(&packet.answer()), 0);

    let key = dns_resource_key_new(
        DNS_CLASS_IN,
        DNS_TYPE_A,
        "absorptivenesses.calligraphically.deacidifications.ecophysiological.falsifiabilities.heterochromatism.icositetrahedron.journalistically.kinaesthetically.lactovegetarians.misinterpretable.nitrosylsulfuric.objectlessnesses.partridgeberries.reasonlessnesse",
    );

    assert!(dns_question_contains_key(&packet.question(), &key).unwrap());
}

#[test]
fn packet_query_single_long_label() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x48a-domain-", // name
            b"name-label-",
            b"that-goes-",
            b"past-the-",
            b"length-limit-",
            b"of-sixty-",
            b"three-bytes",
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_query_single_invalid_label() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x039_?", // name
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 1);
    assert_eq!(dns_answer_size(&packet.answer()), 0);

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "9_?");
    assert!(dns_question_contains_key(&packet.question(), &key).unwrap());
}

#[test]
fn packet_query_single_extra_bytes() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x03com", // name
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
            b"\x04mail", // extra
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 1);
    assert_eq!(dns_answer_size(&packet.answer()), 0);

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "com");
    assert!(dns_question_contains_key(&packet.question(), &key).unwrap());
}

#[test]
fn packet_query_single_domain_overflow() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x03mail", // name
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_query_single_domain_underflow() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x04com", // name
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EMSGSIZE));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_query_single_domain_missing_root() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x03com", // name
            // missing 0x00
            b"\x00\x01", // A
            b"\x00\x01", // IN
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EMSGSIZE));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_query_missing_question() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x02\x00\x00\x00\x00\x00\x00",
            b"\x03com", // name
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EMSGSIZE));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_query_extra_question() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x03com", // name
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
            b"\x03org",  // name
            b"\x00",
            b"\x00\x1c", // AAAA
            b"\x00\x01", // IN
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 1);
    assert_eq!(dns_answer_size(&packet.answer()), 0);

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "com");
    assert!(dns_question_contains_key(&packet.question(), &key).unwrap());
}

#[test]
fn packet_query_bad_compression() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x02\x00\x00\x00\x00\x00\x00",
            b"\x03com", // name
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
            b"\xc0\x0b", // name, points 1 byte before start of "com"
            b"\x00\x1c", // AAAA
            b"\x00\x01", // IN
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_query_bad_compression_2() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x02\x00\x00\x00\x00\x00\x00",
            b"\x03com", // name
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
            b"\xc0\x0d", // name, points 1 byte after start of "com"
            b"\x00\x1c", // AAAA
            b"\x00\x01", // IN
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_query_bad_compression_3() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x02\x00\x00\x00\x00\x00\x00",
            b"\x03com", // name
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
            b"\xc0\x0c", // name
            b"\x00",     // extra null terminator
            b"\x00\x1c", // AAAA
            b"\x00\x01", // IN
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_query_bad_compression_4() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x02\x00\x00\x00\x00\x00\x00",
            b"\x03com", // name
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
            b"\xc0\x80", // name, points past end of message
            b"\x00\x1c", // AAAA
            b"\x00\x01", // IN
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_query_bad_compression_5() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x02\x00\x00\x00\x00\x00\x00",
            b"\xc0\x12", // name, points at "com" in next question
            b"\x00\x01", // A
            b"\x00\x01", // IN
            b"\x03com",  // name
            b"\x00",
            b"\x00\x1c", // AAAA
            b"\x00\x01", // IN
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_query_bad_compression_6() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x2a\x01\x00",
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x03www",  // name
            b"\xc0\x0c", // points at the current name
            b"\x00\x01", // A
            b"\x00\x01", // IN
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

// dns_packet_validate_reply()

#[test]
fn packet_validate_reply_qr_bit() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x00",
        ],
    );

    assert!(dns_packet_validate_reply(&packet).unwrap());
}

#[test]
fn packet_validate_reply_no_qr_bit() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x00",
        ],
    );

    assert!(!dns_packet_validate_reply(&packet).unwrap());
}

#[test]
fn packet_validate_reply_bad_opcode() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[
                0x00,
                0x42,
                BIT_QR | (1 << 3) | BIT_AA,
                DNS_RCODE_SUCCESS as u8,
            ],
            b"\x00\x00\x00\x00\x00\x00\x00\x00",
        ],
    );

    assert_eq!(
        dns_packet_validate_reply(&packet).err(),
        Some(Errno::EBADMSG)
    );
}

#[test]
fn packet_validate_reply_mdns_success_rcode() {
    let packet = packet_from(
        DnsProtocol::Mdns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x00",
        ],
    );

    assert!(dns_packet_validate_reply(&packet).unwrap());
}

#[test]
fn packet_validate_reply_mdns_bad_rcode() {
    let packet = packet_from(
        DnsProtocol::Mdns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_NXDOMAIN as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x00",
        ],
    );

    assert_eq!(
        dns_packet_validate_reply(&packet).err(),
        Some(Errno::EBADMSG)
    );
}

#[test]
fn packet_validate_reply_llmnr_with_questions() {
    let packet = packet_from(
        DnsProtocol::Llmnr,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x07example",
            b"\x03com",
            b"\x00",
            &[0x00, DNS_TYPE_A as u8],
            &[0x00, DNS_CLASS_IN as u8],
        ],
    );

    assert!(dns_packet_validate_reply(&packet).unwrap());
}

#[test]
fn packet_validate_reply_llmnr_no_questions() {
    let packet = packet_from(
        DnsProtocol::Llmnr,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x00",
        ],
    );

    assert_eq!(
        dns_packet_validate_reply(&packet).err(),
        Some(Errno::EBADMSG)
    );
}

// dns_packet_is_reply_for()

#[test]
fn packet_is_reply_for_no_question() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x00",
        ],
    );

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "www.example.com");
    assert!(!dns_packet_is_reply_for(&packet, &key).unwrap());
}

#[test]
fn packet_is_reply_for_too_many_questions() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x02\x00\x00\x00\x00\x00\x00",
            b"\x03www", // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
            b"\x04mail", // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x0f", // MX
            b"\x00\x01", // IN
        ],
    );

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "www.example.com");
    assert!(!dns_packet_is_reply_for(&packet, &key).unwrap());
}

#[test]
fn packet_is_reply_for_match_question() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x03www", // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x01", // A
            b"\x00\x01", // IN
        ],
    );

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "www.example.com");
    assert!(dns_packet_is_reply_for(&packet, &key).unwrap());
}

#[test]
fn packet_is_reply_for_no_match_question() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x03www", // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x1c", // AAAA
            b"\x00\x01", // IN
        ],
    );

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "www.example.com");
    assert!(!dns_packet_is_reply_for(&packet, &key).unwrap());
}

#[test]
fn packet_is_reply_for_extract_failure() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x03www", // name
            b"\x07example",
            b"\xc0\x0c",
            b"\x00\x01", // A
            b"\x00\x01", // IN
        ],
    );

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "www.example.com");
    assert_eq!(
        dns_packet_is_reply_for(&packet, &key).err(),
        Some(Errno::EBADMSG)
    );
}

// reply: bad keys

#[test]
fn packet_reply_cannot_use_class_any() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x01",         // A
            b"\x00\xff",         // ANY
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x04",         // rdata
            b"\xc0\xa8\x01\x7f", // ip
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_reply_cannot_use_type_any() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\xff",         // ANY
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x04",         // rdata
            b"\xc0\xa8\x01\x7f", // ip
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

// reply: A

#[test]
fn packet_reply_a_single() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x01",         // A
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x04",         // rdata
            b"\xc0\xa8\x01\x7f", // ip
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 1);

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_A,
            "example.com",
            3600,
            DnsRData::A(Ipv4Addr::from_bits(0xc0a8017f)),
        ),
        DnsAnswerFlags::SECTION_ANSWER | DnsAnswerFlags::CACHEABLE,
    );
}

#[test]
fn packet_reply_a_zero_ip() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x01",         // A
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x04",         // rdata
            b"\x00\x00\x00\x00", // ip
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 1);

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_A,
            "example.com",
            3600,
            DnsRData::A(Ipv4Addr::from_bits(0)),
        ),
        DnsAnswerFlags::SECTION_ANSWER | DnsAnswerFlags::CACHEABLE,
    );
}

#[test]
fn packet_reply_a_multi() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x02\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x01",         // A
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x04",         // rdata
            b"\xc0\xa8\x01\x7f", // ip
            b"\xc0\x0c",         // name
            b"\x00\x01",         // A
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x04",         // rdata
            b"\xa9\xfe\x01\x00", // ip
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 2);

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_A,
            "example.com",
            3600,
            DnsRData::A(Ipv4Addr::from_bits(0xc0a8017f)),
        ),
        DnsAnswerFlags::SECTION_ANSWER | DnsAnswerFlags::CACHEABLE,
    );

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_A,
            "example.com",
            3600,
            DnsRData::A(Ipv4Addr::from_bits(0xa9fe0100)),
        ),
        DnsAnswerFlags::SECTION_ANSWER | DnsAnswerFlags::CACHEABLE,
    );
}

#[test]
fn packet_reply_a_bad_rdata_size() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x01",             // A
            b"\x00\x01",             // IN
            b"\x00\x00\x0e\x10",     // ttl
            b"\x00\x05",             // rdata
            b"\xc0\xa8\x01\x7f\x99", // ip
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_reply_a_rdata_truncated() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x01",         // A
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x04",         // rdata
            b"\xc0\xa8\x01",     // ip, missing last byte
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

// reply: NS

#[test]
fn packet_reply_ns_single() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x01\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x02",         // NS
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x06",         // rdata
            b"\x03ns1",          // name
            b"\xc0\x0c",
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 1);

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_NS,
            "example.com",
            3600,
            DnsRData::Ptr("ns1.example.com".into()),
        ),
        DnsAnswerFlags::SECTION_AUTHORITY,
    );
}

#[test]
fn packet_reply_ns_multi() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x03\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x02",         // NS
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x06",         // rdata
            b"\x03ns1",          // name
            b"\xc0\x0c",
            b"\xc0\x0c",         // name
            b"\x00\x02",         // NS
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x06",         // rdata
            b"\x03ns2",          // name
            b"\xc0\x0c",
            b"\xc0\x0c",         // name
            b"\x00\x02",         // NS
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x06",         // rdata
            b"\x03ns3",          // name
            b"\xc0\x0c",
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 3);

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_NS,
            "example.com",
            3600,
            DnsRData::Ptr("ns1.example.com".into()),
        ),
        DnsAnswerFlags::SECTION_AUTHORITY,
    );

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_NS,
            "example.com",
            3600,
            DnsRData::Ptr("ns2.example.com".into()),
        ),
        DnsAnswerFlags::SECTION_AUTHORITY,
    );

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_NS,
            "example.com",
            3600,
            DnsRData::Ptr("ns3.example.com".into()),
        ),
        DnsAnswerFlags::SECTION_AUTHORITY,
    );
}

#[test]
fn packet_reply_ns_domain_underflows_rdata() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x01\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x02",         // NS
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x12",         // rdata
            b"\x03ns1",          // name
            b"\x07example",
            b"\x03com",
            b"\x00",
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_reply_ns_domain_overflows_rdata() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x01\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x02",         // NS
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x06",         // rdata
            b"\x03ns1",          // name
            b"\x07example",
            b"\x03com",
            b"\x00",
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_reply_ns_domain_overflows_rdata_compressed() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x01\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x02",         // NS
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x05",         // rdata
            b"\x03ns1",          // name
            b"\xc0\x0c",
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_reply_ns_domain_unterminated() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x01\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x02",         // NS
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x10",         // rdata
            b"\x03ns1",          // name
            b"\x07example",
            b"\x03com",
            // missing 0x00
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EMSGSIZE));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

// reply: CNAME with A, compression

fn check_cname_reply_compression(data: &[&[u8]]) {
    let packet = packet_from(DnsProtocol::Dns, data);

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 1);
    assert_eq!(dns_answer_size(&packet.answer()), 2);

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "www.example.com");
    assert!(dns_question_contains_key(&packet.question(), &key).unwrap());

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_CNAME,
            "www.example.com",
            3600,
            DnsRData::Ptr("example.com".into()),
        ),
        DnsAnswerFlags::SECTION_ANSWER | DnsAnswerFlags::CACHEABLE,
    );

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_A,
            "example.com",
            3600,
            DnsRData::A(Ipv4Addr::from_bits(0xc0a8017f)),
        ),
        DnsAnswerFlags::SECTION_ANSWER | DnsAnswerFlags::CACHEABLE,
    );
}

#[test]
fn packet_reply_cname_uncompressed() {
    check_cname_reply_compression(&[
        &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
        b"\x00\x01\x00\x02\x00\x00\x00\x00",
        b"\x03www", // name
        b"\x07example",
        b"\x03com",
        b"\x00",
        b"\x00\x01", // A
        b"\x00\x01", // IN
        b"\x03www",  // name
        b"\x07example",
        b"\x03com",
        b"\x00",
        b"\x00\x05",         // CNAME
        b"\x00\x01",         // IN
        b"\x00\x00\x0e\x10", // ttl
        b"\x00\x0d",         // rdata
        b"\x07example",      // name
        b"\x03com",
        b"\x00",
        b"\x07example", // name
        b"\x03com",
        b"\x00",
        b"\x00\x01",         // A
        b"\x00\x01",         // IN
        b"\x00\x00\x0e\x10", // ttl
        b"\x00\x04",         // rdata
        b"\xc0\xa8\x01\x7f", // ip
    ]);
}

#[test]
fn packet_reply_cname_partial_compression() {
    check_cname_reply_compression(&[
        &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
        b"\x00\x01\x00\x02\x00\x00\x00\x00",
        b"\x03www", // name
        b"\x07example",
        b"\x03com",
        b"\x00",
        b"\x00\x01", // A
        b"\x00\x01", // IN
        b"\x03www",  // name
        b"\x07example",
        b"\xc0\x18",
        b"\x00\x05",         // CNAME
        b"\x00\x01",         // IN
        b"\x00\x00\x0e\x10", // ttl
        b"\x00\x02",         // rdata
        b"\xc0\x25",         // name
        b"\x07example",      // name
        b"\xc0\x2d",
        b"\x00\x01",         // A
        b"\x00\x01",         // IN
        b"\x00\x00\x0e\x10", // ttl
        b"\x00\x04",         // rdata
        b"\xc0\xa8\x01\x7f", // ip
    ]);
}

#[test]
fn packet_reply_cname_full_compression() {
    check_cname_reply_compression(&[
        &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
        b"\x00\x01\x00\x02\x00\x00\x00\x00",
        b"\x03www", // name
        b"\x07example",
        b"\x03com",
        b"\x00",
        b"\x00\x01",         // A
        b"\x00\x01",         // IN
        b"\xc0\x0c",         // name
        b"\x00\x05",         // CNAME
        b"\x00\x01",         // IN
        b"\x00\x00\x0e\x10", // ttl
        b"\x00\x02",         // rdata
        b"\xc0\x10",         // name
        b"\xc0\x10",         // name
        b"\x00\x01",         // A
        b"\x00\x01",         // IN
        b"\x00\x00\x0e\x10", // ttl
        b"\x00\x04",         // rdata
        b"\xc0\xa8\x01\x7f", // ip
    ]);
}

// reply: SOA

#[test]
fn packet_reply_soa_basic() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_NXDOMAIN as u8],
            b"\x00\x00\x00\x00\x00\x01\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x06",         // SOA
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x27",         // rdata
            b"\x03ns0",          // mname
            b"\xc0\x0c",
            b"\x0ahostmaster", // rname
            b"\xc0\x0c",
            b"\x78\x85\x75\x2e", // serial
            b"\x00\x02\xa3\x00", // refresh
            b"\x00\x00\x00\xb4", // retry
            b"\x00\x24\xea\x00", // expire
            b"\x00\x00\x00\x3c", // minimum
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 1);

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_SOA,
            "example.com",
            3600,
            DnsRData::Soa(Soa {
                mname: "ns0.example.com".into(),
                rname: "hostmaster.example.com".into(),
                serial: 2022012206,
                refresh: 172800,
                retry: 180,
                expire: 2419200,
                minimum: 60,
            }),
        ),
        DnsAnswerFlags::SECTION_AUTHORITY,
    );
}

#[test]
fn packet_reply_soa_rdata_overflow() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_NXDOMAIN as u8],
            b"\x00\x00\x00\x00\x00\x01\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x06",         // SOA
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x26",         // rdata
            b"\x03ns0",          // mname
            b"\xc0\x0c",
            b"\x0ahostmaster", // rname
            b"\xc0\x0c",
            b"\x78\x85\x75\x2e", // serial
            b"\x00\x02\xa3\x00", // refresh
            b"\x00\x00\x00\xb4", // retry
            b"\x00\x24\xea\x00", // expire
            b"\x00\x00\x00\x3c", // minimum
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_reply_soa_rdata_underminated_domain() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_NXDOMAIN as u8],
            b"\x00\x00\x00\x00\x00\x01\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x06",         // SOA
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x31",         // rdata
            b"\x03ns0",          // mname
            b"\x07example",
            b"\x03com",
            // missing 0x00
            b"\x0ahostmaster", // rname
            b"\xc0\x0c",
            b"\x78\x85\x75\x2e", // serial
            b"\x00\x02\xa3\x00", // refresh
            b"\x00\x00\x00\xb4", // retry
            b"\x00\x24\xea\x00", // expire
            b"\x00\x00\x00\x3c", // minimum
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_reply_soa_rdata_missing_field() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_NXDOMAIN as u8],
            b"\x00\x00\x00\x00\x00\x01\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x06",         // SOA
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x23",         // rdata
            b"\x03ns0",          // mname
            b"\xc0\x0c",
            b"\x0ahostmaster", // rname
            b"\xc0\x0c",
            b"\x78\x85\x75\x2e", // serial
            b"\x00\x02\xa3\x00", // refresh
            b"\x00\x00\x00\xb4", // retry
            b"\x00\x24\xea\x00", // expire
                                 // minimum (missing)
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EMSGSIZE));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_reply_soa_rdata_partial_final_field() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_NXDOMAIN as u8],
            b"\x00\x00\x00\x00\x00\x01\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x06",         // SOA
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x26",         // rdata
            b"\x03ns0",          // mname
            b"\xc0\x0c",
            b"\x0ahostmaster", // rname
            b"\xc0\x0c",
            b"\x78\x85\x75\x2e", // serial
            b"\x00\x02\xa3\x00", // refresh
            b"\x00\x00\x00\xb4", // retry
            b"\x00\x24\xea\x00", // expire
            b"\x00\x00\x00",     // minimum
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EMSGSIZE));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

// reply: HINFO

#[test]
fn packet_reply_hinfo_basic() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x0d",         // HINFO
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x14",         // rdata
            b"\x09Intel x64",    // cpu
            b"\x09GNU/Linux",    // os
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 1);

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_HINFO,
            "example.com",
            3600,
            DnsRData::Hinfo(Hinfo {
                cpu: "Intel x64".into(),
                os: "GNU/Linux".into(),
            }),
        ),
        DnsAnswerFlags::SECTION_ANSWER | DnsAnswerFlags::CACHEABLE,
    );
}

#[test]
fn packet_reply_hinfo_overflow() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x01\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x0d",         // HINFO
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x13",         // rdata
            b"\x09Intel x64",    // cpu
            b"\x09GNU/Linux",    // os
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_reply_hinfo_valid_utf8() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x0d",                     // HINFO
            b"\x00\x01",                     // IN
            b"\x00\x00\x0e\x10",             // ttl
            b"\x00\x17",                     // rdata
            b"\x09Intel x64",                // cpu
            b"\x0cGN\xf0\x9d\x95\x8c/Linux", // os
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 1);

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_HINFO,
            "example.com",
            3600,
            DnsRData::Hinfo(Hinfo {
                cpu: "Intel x64".into(),
                os: "GN𝕌/Linux".into(),
            }),
        ),
        DnsAnswerFlags::SECTION_ANSWER | DnsAnswerFlags::CACHEABLE,
    );
}

#[test]
fn packet_reply_hinfo_invalid_utf8() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x01\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x0d",                 // HINFO
            b"\x00\x01",                 // IN
            b"\x00\x00\x0e\x10",         // ttl
            b"\x00\x16",                 // rdata
            b"\x09Intel x64",            // cpu
            b"\x0bGN\xf0\x9d\x95/Linux", // os
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

// reply: TXT

#[test]
fn packet_reply_txt() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x10",         // TXT
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x09",         // rdata
            b"\x02hi",
            b"\x05world",
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 1);

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_TXT,
            "example.com",
            3600,
            DnsRData::Txt(vec![b"hi".to_vec(), b"world".to_vec()]),
        ),
        DnsAnswerFlags::SECTION_ANSWER | DnsAnswerFlags::CACHEABLE,
    );
}

#[test]
fn packet_reply_txt_empty() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x10",         // TXT
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x00",         // rdata
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 1);

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_TXT,
            "example.com",
            3600,
            DnsRData::Txt(vec![b"".to_vec()]),
        ),
        DnsAnswerFlags::SECTION_ANSWER | DnsAnswerFlags::CACHEABLE,
    );
}

#[test]
fn packet_reply_txt_overflow_rdata() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x10",         // TXT
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x08",         // rdata
            b"\x02hi",
            b"\x05world",
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

// reply: LOC

#[test]
fn packet_reply_loc_basic() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x1d",         // LOC
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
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

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 1);

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_LOC,
            "example.com",
            3600,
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
        DnsAnswerFlags::SECTION_ANSWER | DnsAnswerFlags::CACHEABLE,
    );
}

#[test]
fn packet_reply_loc_bad_version() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x07example", // name
            b"\x03com",
            b"\x00",
            b"\x00\x1d",         // LOC
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x10",         // rdata
            b"\x01",             // version
            b"\x29",             // size
            b"\x34",             // horiz pre
            b"\x53",             // vert pre
            b"\x8b\x0d\x08\xf5", // latitude
            b"\x7f\xf8\x39\x48", // longitude
            b"\x00\x98\x96\x80", // altitude
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 1);

    let mut loc = DnsResourceRecord::new(
        dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_LOC, "example.com"),
        DnsRData::Generic(packet.data()[35..][..16].to_vec()),
    );
    loc.unparsable = true;
    check_answer_contains(
        &packet,
        &Rc::new(loc),
        DnsAnswerFlags::SECTION_ANSWER | DnsAnswerFlags::CACHEABLE,
    );
}

// reply: SRV

#[test]
fn packet_reply_srv_with_a() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x01\x00\x00\x00\x01",
            b"\x05_ldap", // name
            b"\x04_tcp",
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x21",         // SRV
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x19",         // rdata
            b"\x43\x21",         // priority
            b"\x65\x78",         // weight
            b"\x01\x85",         // port
            b"\x05cloud",        // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\xc0\x34",         // name
            b"\x00\x01",         // A
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x04",         // rdata
            b"\xc0\xa8\x01\x7f", // ip
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 2);

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_SRV,
            "_ldap._tcp.example.com",
            3600,
            DnsRData::Srv(Srv {
                priority: 17185,
                weight: 25976,
                port: 389,
                name: "cloud.example.com".into(),
            }),
        ),
        DnsAnswerFlags::SECTION_ANSWER | DnsAnswerFlags::CACHEABLE,
    );

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_A,
            "cloud.example.com",
            3600,
            DnsRData::A(Ipv4Addr::from_bits(0xc0a8017f)),
        ),
        DnsAnswerFlags::SECTION_ADDITIONAL,
    );
}

// we allow compression of the SRV target field even though RFC 2782 advises against it

#[test]
fn packet_reply_srv_compression() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x01\x00\x00\x00\x01",
            b"\x05_ldap", // name
            b"\x04_tcp",
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x21",         // SRV
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x0e",         // rdata
            b"\x00\x0a",         // priority
            b"\x00\x05",         // weight
            b"\x01\x85",         // port
            b"\x05cloud",        // name
            b"\xc0\x17",
            b"\xc0\x34",         // name
            b"\x00\x01",         // A
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x04",         // rdata
            b"\xc0\xa8\x01\x7f", // ip
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 2);

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_SRV,
            "_ldap._tcp.example.com",
            3600,
            DnsRData::Srv(Srv {
                priority: 10,
                weight: 5,
                port: 389,
                name: "cloud.example.com".into(),
            }),
        ),
        DnsAnswerFlags::SECTION_ANSWER | DnsAnswerFlags::CACHEABLE,
    );

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_A,
            "cloud.example.com",
            3600,
            DnsRData::A(Ipv4Addr::from_bits(0xc0a8017f)),
        ),
        DnsAnswerFlags::SECTION_ADDITIONAL,
    );
}

#[test]
fn packet_reply_srv_allow_non_srv_names() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x03www", // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x21",         // SRV
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x0e",         // rdata
            b"\x00\x0a",         // priority
            b"\x00\x05",         // weight
            b"\x01\x85",         // port
            b"\x05cloud",        // name
            b"\xc0\x10",
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 1);

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_SRV,
            "www.example.com",
            3600,
            DnsRData::Srv(Srv {
                priority: 10,
                weight: 5,
                port: 389,
                name: "cloud.example.com".into(),
            }),
        ),
        DnsAnswerFlags::SECTION_ANSWER | DnsAnswerFlags::CACHEABLE,
    );
}

// reply: NAPTR

#[test]
fn packet_reply_naptr_basic() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x014\x013\x012\x011", // name
            b"\x015\x015\x015",
            b"\x010\x010\x018\x011",
            b"\x04e164",
            b"\x04arpa",
            b"\x00",
            b"\x00\x23",         // NAPTR
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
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

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 1);

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_NAPTR,
            "4.3.2.1.5.5.5.0.0.8.1.e164.arpa",
            3600,
            DnsRData::Naptr(Naptr {
                order: 102,
                preference: 10,
                flags: "U".into(),
                services: "E2U+sip".into(),
                regexp: "!^.*$!sip:customer-service@example.com!".into(),
                replacement: "_sip._udp.example.com".into(),
            }),
        ),
        DnsAnswerFlags::SECTION_ANSWER | DnsAnswerFlags::CACHEABLE,
    );
}

#[test]
fn packet_reply_naptr_compressed_replace() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x01\x00\x00\x00\x00",
            b"\x014\x013\x012\x011", // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x23",         // NAPTR
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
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
            b"\xc0\x14",
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

// reply: OPT

#[test]
fn packet_reply_opt_no_do_empty() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_NXDOMAIN as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // name
            b"\x00\x29", // OPT
            b"\x02\x01", // udp max
            b"\x9a",     // rcode
            b"\x00",     // version
            b"\x00\x00", // flags
            b"\x00\x00", // rdata
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);

    assert!(
        packet.opt().unwrap()
            == rr(
                513,
                DNS_TYPE_OPT,
                "",
                2046820352,
                DnsRData::Generic(Vec::new())
            )
    );

    assert_eq!(dns_packet_payload_size_max(&packet), 513);
    assert_eq!(dns_packet_rcode(&packet), 2467);
    assert!(!dns_packet_do(&packet));
}

#[test]
fn packet_reply_opt_multiple() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x02",
            b"\x00",     // name
            b"\x00\x29", // OPT
            b"\x02\x01", // udp max
            b"\x7a",     // rcode
            b"\x00",     // version
            b"\x00\x00", // flags
            b"\x00\x00", // rdata
            b"\x00",     // name
            b"\x00\x29", // OPT
            b"\x02\x01", // udp max
            b"\x7a",     // rcode
            b"\x00",     // version
            b"\x00\x00", // flags
            b"\x00\x00", // rdata
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
    assert!(packet.opt().is_none());
}

#[test]
fn packet_reply_opt_not_root() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x03com", // name
            b"\x00",
            b"\x00\x29", // OPT
            b"\x02\x01", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x00\x00", // flags
            b"\x00\x00", // rdata
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
    assert!(packet.opt().is_none());
}

#[test]
fn packet_reply_opt_wrong_section() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x01\x00\x00",
            b"\x00",     // name
            b"\x00\x29", // OPT
            b"\x02\x01", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x00\x00", // flags
            b"\x00\x00", // rdata
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
    assert!(packet.opt().is_none());
}

#[test]
fn packet_query_opt_version_ok() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // name
            b"\x00\x29", // OPT
            b"\x02\x01", // udp max
            b"\x00",     // rcode
            b"\x01",     // version
            b"\x00\x00", // flags
            b"\x00\x00", // rdata
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);

    assert!(
        packet.opt().unwrap() == rr(513, DNS_TYPE_OPT, "", 65536, DnsRData::Generic(Vec::new()))
    );

    assert_eq!(dns_packet_payload_size_max(&packet), 513);
    assert!(!dns_packet_do(&packet));
}

#[test]
fn packet_reply_opt_version_bad() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // name
            b"\x00\x29", // OPT
            b"\x02\x01", // udp max
            b"\x00",     // rcode
            b"\x01",     // version
            b"\x00\x00", // flags
            b"\x00\x00", // rdata
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
    assert!(packet.opt().is_none());
}

#[test]
fn packet_reply_opt_with_do() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // name
            b"\x00\x29", // OPT
            b"\x10\x01", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x80\x00", // flags
            b"\x00\x00", // rdata
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);

    assert!(
        packet.opt().unwrap() == rr(4097, DNS_TYPE_OPT, "", 32768, DnsRData::Generic(Vec::new()))
    );

    assert_eq!(dns_packet_payload_size_max(&packet), 4097);
    assert!(dns_packet_do(&packet));
}

#[test]
fn packet_reply_opt_with_data() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // name
            b"\x00\x29", // OPT
            b"\x02\x01", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x00\x00", // flags
            b"\x00\x12", // rdata
            b"\x00\x01",
            b"\x00\x05",
            b"hello",
            b"\x00\x02",
            b"\x00\x05",
            b"world",
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);

    assert!(
        packet.opt().unwrap()
            == rr(
                513,
                DNS_TYPE_OPT,
                "",
                0,
                DnsRData::Generic(b"\x00\x01\x00\x05hello\x00\x02\x00\x05world".to_vec())
            )
    );
}

#[test]
fn packet_reply_opt_bad_data_size() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // name
            b"\x00\x29", // OPT
            b"\x02\x01", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x00\x00", // flags
            b"\x00\x13", // rdata
            b"\x00\x01",
            b"\x00\x05",
            b"hello",
            b"\x00\x02",
            b"\x00\x05",
            b"world",
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
    assert!(packet.opt().is_none());
}

#[test]
fn packet_query_opt_with_rfc6975_data() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // name
            b"\x00\x29", // OPT
            b"\x02\x01", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x00\x00", // flags
            b"\x00\x05", // rdata
            b"\x00\x05", // RFC 6975 defines codes 5, 6, 7
            b"\x00\x01",
            b"\xff",
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);

    assert!(
        packet.opt().unwrap()
            == rr(
                513,
                DNS_TYPE_OPT,
                "",
                0,
                DnsRData::Generic(b"\x00\x05\x00\x01\xff".to_vec())
            )
    );
}

#[test]
fn packet_reply_opt_with_rfc6975_data() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // name
            b"\x00\x29", // OPT
            b"\x02\x01", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x00\x00", // flags
            b"\x00\x05", // rdata
            b"\x00\x05", // RFC 6975 defines codes 5, 6, 7
            b"\x00\x01",
            b"\xff",
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
    assert!(packet.opt().is_none());
}

// dns_packet_ede_rcode()

#[test]
fn packet_ede_rcode_empty() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // name
            b"\x00\x29", // OPT
            b"\x02\x01", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x80\x00", // flags
            b"\x00\x00", // rdata
        ],
    );

    dns_packet_extract(&packet).unwrap();

    assert_eq!(dns_packet_ede_rcode(&packet), Err(Errno::ENOENT));
}

#[test]
fn packet_ede_rcode_ede_option_code() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // name
            b"\x00\x29", // OPT
            b"\x02\x01", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x80\x00", // flags
            b"\x00\x12", // rdata
            b"\x00\x0f", // extended DNS error
            b"\x00\x0e", // length
            b"\x00\x06", // DNSSEC bogus
            b"DNSSEC bogus",
        ],
    );

    dns_packet_extract(&packet).unwrap();

    let (ret_ede_rcode, ret_ede_msg) = dns_packet_ede_rcode(&packet).unwrap();
    assert_eq!(ret_ede_rcode, DNS_EDE_RCODE_DNSSEC_BOGUS);
    assert_eq!(ret_ede_msg, "DNSSEC bogus");
}

#[test]
fn packet_ede_rcode_ede_valid_utf8() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // name
            b"\x00\x29", // OPT
            b"\x02\x01", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x80\x00", // flags
            b"\x00\x0d", // rdata
            b"\x00\x0f", // extended DNS error
            b"\x00\x09", // length
            b"\x00\x06", // DNSSEC bogus
            b"b\xc3\xb8g\xc3\xbcs",
        ],
    );

    dns_packet_extract(&packet).unwrap();

    let (ret_ede_rcode, ret_ede_msg) = dns_packet_ede_rcode(&packet).unwrap();
    assert_eq!(ret_ede_rcode, DNS_EDE_RCODE_DNSSEC_BOGUS);
    assert_eq!(ret_ede_msg, "bøgüs");
}

#[test]
fn packet_ede_rcode_ede_invalid_utf8() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // name
            b"\x00\x29", // OPT
            b"\x02\x01", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x80\x00", // flags
            b"\x00\x0d", // rdata
            b"\x00\x0f", // extended DNS error
            b"\x00\x09", // length
            b"\x00\x06", // DNSSEC bogus
            b"b\xc3\xb8g\xc3\xbc\xff",
        ],
    );

    dns_packet_extract(&packet).unwrap();

    let (ret_ede_rcode, ret_ede_msg) = dns_packet_ede_rcode(&packet).unwrap();
    assert_eq!(ret_ede_rcode, DNS_EDE_RCODE_DNSSEC_BOGUS);
    assert_eq!(ret_ede_msg, "b\\303\\270g\\303\\274\\377");
}

#[test]
fn packet_ede_rcode_non_ede_code() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // name
            b"\x00\x29", // OPT
            b"\x02\x01", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x80\x00", // flags
            b"\x00\x12", // rdata
            b"\x00\x01", // not EDE option code
            b"\x00\x0e", // length
            b"\x00\x06", // DNSSEC bogus
            b"DNSSEC bogus",
        ],
    );

    dns_packet_extract(&packet).unwrap();

    assert_eq!(dns_packet_ede_rcode(&packet), Err(Errno::ENOENT));
}

#[test]
fn packet_ede_rcode_malformed_ede_payload() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // name
            b"\x00\x29", // OPT
            b"\x02\x01", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x80\x00", // flags
            b"\x00\x12", // rdata
            b"\x00\x0f", // extended DNS error
            b"\x00\x0d", // length
            b"\x00\x06", // DNSSEC bogus
            b"DNSSEC bogus",
        ],
    );

    dns_packet_extract(&packet).unwrap();

    assert_eq!(dns_packet_ede_rcode(&packet), Err(Errno::ENOENT));
}

// dns_packet_has_nsid_request()

#[test]
fn packet_has_nsid_request_no_match() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // name
            b"\x00\x29", // OPT
            b"\x02\x01", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x80\x00", // flags
            b"\x00\x00", // rdata
        ],
    );

    dns_packet_extract(&packet).unwrap();

    assert!(!dns_packet_has_nsid_request(&packet).unwrap());
}

#[test]
fn packet_has_nsid_request_match_empty_option() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // name
            b"\x00\x29", // OPT
            b"\x02\x01", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x80\x00", // flags
            b"\x00\x04", // rdata
            b"\x00\x03", // NSID option code
            b"\x00\x00",
        ],
    );

    dns_packet_extract(&packet).unwrap();

    assert!(dns_packet_has_nsid_request(&packet).unwrap());
}

#[test]
fn packet_has_nsid_request_match_multiple() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // name
            b"\x00\x29", // OPT
            b"\x02\x01", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x80\x00", // flags
            b"\x00\x08", // rdata
            b"\x00\x03", // NSID option code
            b"\x00\x00",
            b"\x00\x03", // NSID option code
            b"\x00\x00",
        ],
    );

    dns_packet_extract(&packet).unwrap();

    assert_eq!(
        dns_packet_has_nsid_request(&packet).err(),
        Some(Errno::EBADMSG)
    );
}

#[test]
fn packet_has_nsid_request_match_not_empty() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x00",     // name
            b"\x00\x29", // OPT
            b"\x02\x01", // udp max
            b"\x00",     // rcode
            b"\x00",     // version
            b"\x80\x00", // flags
            b"\x00\x05", // rdata
            b"\x00\x03", // NSID option code
            b"\x00\x01",
            b"\xff",
        ],
    );

    dns_packet_extract(&packet).unwrap();

    assert_eq!(
        dns_packet_has_nsid_request(&packet).err(),
        Some(Errno::EBADMSG)
    );
}

// reply: RRSIG

#[test]
fn packet_reply_rrsig_for_a() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x02\x00\x00\x00\x00",
            b"\x03www", // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x01",         // A
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x04",         // rdata
            b"\xc0\xa8\x01\x7f", // ip
            b"\xc0\x0c",         // name
            b"\x00\x2e",         // RRSIG
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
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

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 2);

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_A,
            "www.example.com",
            3600,
            DnsRData::A(Ipv4Addr::from_bits(0xc0a8017f)),
        ),
        DnsAnswerFlags::SECTION_ANSWER | DnsAnswerFlags::CACHEABLE,
    );

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_RRSIG,
            "www.example.com",
            3600,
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
        DnsAnswerFlags::SECTION_ANSWER | DnsAnswerFlags::CACHEABLE,
    );
}

#[test]
fn packet_reply_rrsig_no_compression() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x02\x00\x00\x00\x00",
            b"\x03www", // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x01",                         // A
            b"\x00\x01",                         // IN
            b"\x00\x00\x0e\x10",                 // ttl
            b"\x00\x04",                         // rdata
            b"\xc0\xa8\x01\x7f",                 // ip
            b"\xc0\x0c",                         // name
            b"\x00\x2e",                         // RRSIG
            b"\x00\x01",                         // IN
            b"\x00\x00\x0e\x10",                 // ttl
            b"\x00\x1c",                         // rdata
            b"\x00\x01",                         // type
            b"\x04",                             // algo
            b"\x03",                             // labels
            b"\x00\x00\x0e\x10",                 // orig ttl
            b"\x66\x8a\xa1\x57",                 // expiry
            b"\x66\x63\x14\x57",                 // inception
            b"\x12\x34",                         // key tag
            b"\xc0\x10",                         // signer
            b"\xfe\xdc\xba\x98\x76\x54\x32\x10", // signature
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_reply_rrsig_signature_underflow() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x02\x00\x00\x00\x00",
            b"\x03www", // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x01",         // A
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x04",         // rdata
            b"\xc0\xa8\x01\x7f", // ip
            b"\xc0\x0c",         // name
            b"\x00\x2e",         // RRSIG
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x28",         // rdata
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

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_reply_rrsig_signer_overflow() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x02\x00\x00\x00\x00",
            b"\x03www", // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x01",         // A
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x04",         // rdata
            b"\xc0\xa8\x01\x7f", // ip
            b"\xc0\x0c",         // name
            b"\x00\x2e",         // RRSIG
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x1e",         // rdata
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

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

// reply: SVCB/HTTPS

#[test]
fn packet_reply_svcb_alias_mode() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x04_443", // name
            b"\x04_wss",
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x40",         // SVCB
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x14",         // rdata
            b"\x00\x00",         // priority
            b"\x04sock",         // target
            b"\x07example",
            b"\x03com",
            b"\x00",
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 1);

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_SVCB,
            "_443._wss.example.com",
            3600,
            DnsRData::Svcb(Svcb {
                priority: 0,
                target_name: "sock.example.com".into(),
                params: vec![],
            }),
        ),
        DnsAnswerFlags::SECTION_ADDITIONAL,
    );
}

#[test]
fn packet_reply_svcb_compressed_target() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x04_443", // name
            b"\x04_wss",
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x40",         // SVCB
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x09",         // rdata
            b"\x00\x00",         // priority
            b"\x04sock",         // target
            b"\xc0\x16",
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

// RFC 9460 says that alias-mode RRs SHOULD NOT have the same owner and target.
// We accept this when parsing messages.

#[test]
fn packet_reply_svcb_alias_mode_same_owner_and_target() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x04sock", // name
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x40",         // SVCB
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x14",         // rdata
            b"\x00\x00",         // priority
            b"\x04sock",         // target
            b"\x07example",
            b"\x03com",
            b"\x00",
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 1);

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_SVCB,
            "sock.example.com",
            3600,
            DnsRData::Svcb(Svcb {
                priority: 0,
                target_name: "sock.example.com".into(),
                params: vec![],
            }),
        ),
        DnsAnswerFlags::SECTION_ADDITIONAL,
    );
}

// RFC 9460 says that recipients MUST ignore any params presented in alias mode RRs. We parse them out of the
// message and their handling is down to further business logic, rather than rejecting such RRs in the
// parser.

#[test]
fn packet_reply_svcb_alias_mode_with_param() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x04_443", // name
            b"\x04_wss",
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x40",         // SVCB
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x18",         // rdata
            b"\x00\x00",         // priority
            b"\x04sock",         // target
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x02", // no-deflt
            b"\x00\x00",
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 1);

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_SVCB,
            "_443._wss.example.com",
            3600,
            DnsRData::Svcb(Svcb {
                priority: 0,
                target_name: "sock.example.com".into(),
                params: vec![svcb_param(DNS_SVC_PARAM_KEY_NO_DEFAULT_ALPN, b"")],
            }),
        ),
        DnsAnswerFlags::SECTION_ADDITIONAL,
    );
}

#[test]
fn packet_reply_svcb_service_mode() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x04_443", // name
            b"\x04_wss",
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x40",         // SVCB
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x54",         // rdata
            b"\x00\x02",         // priority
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

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 1);

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_SVCB,
            "_443._wss.example.com",
            3600,
            DnsRData::Svcb(Svcb {
                priority: 2,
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
        DnsAnswerFlags::SECTION_ADDITIONAL,
    );
}

// RFC 9460 says that clients MUST ignore any param keys that they do not recognise. We allow such keys to be
// parsed; handling of them is down to later business logic.

#[test]
fn packet_reply_svcb_service_mode_unknown_param() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x04_443", // name
            b"\x04_wss",
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x41",         // HTTPS
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x18",         // rdata
            b"\x00\x02",         // priority
            b"\x04sock",         // target
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x99", // unknown
            b"\x00\x00",
        ],
    );

    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 1);

    check_answer_contains(
        &packet,
        &rr(
            DNS_CLASS_IN,
            DNS_TYPE_HTTPS,
            "_443._wss.example.com",
            3600,
            DnsRData::Svcb(Svcb {
                priority: 2,
                target_name: "sock.example.com".into(),
                params: vec![svcb_param(153, b"")],
            }),
        ),
        DnsAnswerFlags::SECTION_ADDITIONAL,
    );
}

#[test]
fn packet_reply_svcb_service_mode_duplicate_key() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x04_443", // name
            b"\x04_wss",
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x40",         // SVCB
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x20",         // rdata
            b"\x00\x02",         // priority
            b"\x04sock",         // target
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x03", // port
            b"\x00\x02",
            b"\x01\xbb",
            b"\x00\x03", // port
            b"\x00\x02",
            b"\x01\xbc",
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_reply_svcb_service_mode_key_bad_order() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x04_443", // name
            b"\x04_wss",
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x40",         // SVCB
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x1e",         // rdata
            b"\x00\x02",         // priority
            b"\x04sock",         // target
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x03", // port
            b"\x00\x02",
            b"\x01\xbb",
            b"\x00\x02", // no-deflt
            b"\x00\x00",
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_reply_svcb_service_mode_alpn_too_long() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x04_443", // name
            b"\x04_wss",
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x40",         // SVCB
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x20",         // rdata
            b"\x00\x02",         // priority
            b"\x04sock",         // target
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x01", // alpn
            b"\x00\x07",
            b"\x04http",
            b"\x02ws",
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_reply_svcb_service_mode_alpn_too_short() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x04_443", // name
            b"\x04_wss",
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x40",         // SVCB
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x20",         // rdata
            b"\x00\x02",         // priority
            b"\x04sock",         // target
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x01", // alpn
            b"\x00\x09",
            b"\x04http",
            b"\x02ws",
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EMSGSIZE));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_reply_svcb_service_mode_valid_alpn_overflows_rdata() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x04_443", // name
            b"\x04_wss",
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x40",         // SVCB
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x1f",         // rdata
            b"\x00\x02",         // priority
            b"\x04sock",         // target
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x01", // alpn
            b"\x00\x08",
            b"\x04http",
            b"\x02ws",
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_reply_svcb_service_mode_valid_alpn_and_port_overflows_rdata() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x04_443", // name
            b"\x04_wss",
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x40",         // SVCB
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x25",         // rdata
            b"\x00\x02",         // priority
            b"\x04sock",         // target
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x01", // alpn
            b"\x00\x08",
            b"\x04http",
            b"\x02ws",
            b"\x00\x03", // port
            b"\x00\x02",
            b"\x01\xbb",
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_reply_svcb_service_mode_bad_no_default_alpn() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x04_443", // name
            b"\x04_wss",
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x40",         // SVCB
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x19",         // rdata
            b"\x00\x02",         // priority
            b"\x04sock",         // target
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x02", // no-deflt
            b"\x00\x01",
            b"\x0a",
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_reply_svcb_service_mode_port_too_long() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x04_443", // name
            b"\x04_wss",
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x40",         // SVCB
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x1b",         // rdata
            b"\x00\x02",         // priority
            b"\x04sock",         // target
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x03", // port
            b"\x00\x03",
            b"\x01\xbb\xff",
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_reply_svcb_service_mode_port_too_short() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x04_443", // name
            b"\x04_wss",
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x40",         // SVCB
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x19",         // rdata
            b"\x00\x02",         // priority
            b"\x04sock",         // target
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x03", // port
            b"\x00\x01",
            b"\xbb",
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_reply_svcb_service_mode_bad_ipv4hint() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x04_443", // name
            b"\x04_wss",
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x40",         // SVCB
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x1b",         // rdata
            b"\x00\x02",         // priority
            b"\x04sock",         // target
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x04", // ipv4hint
            b"\x00\x03",
            b"\x2f\x47\x34",
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

#[test]
fn packet_reply_svcb_service_mode_bad_ipv6hint() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            &[0x00, 0x42, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8],
            b"\x00\x00\x00\x00\x00\x00\x00\x01",
            b"\x04_443", // name
            b"\x04_wss",
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x40",         // SVCB
            b"\x00\x01",         // IN
            b"\x00\x00\x0e\x10", // ttl
            b"\x00\x27",         // rdata
            b"\x00\x02",         // priority
            b"\x04sock",         // target
            b"\x07example",
            b"\x03com",
            b"\x00",
            b"\x00\x06", // ipv6hint
            b"\x00\x0f",
            b"\x09\x36\xba\x5d\x17\x42\x47\xa2",
            b"\x14\xcc\x77\x67\x51\x68\xef",
        ],
    );

    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
    assert_eq!(dns_question_size(&packet.question()), 0);
    assert_eq!(dns_answer_size(&packet.answer()), 0);
}

// dns_packet_equal()

const HEADER: &[u8] = &[0x00, 0x2a, BIT_QR | BIT_AA, DNS_RCODE_SUCCESS as u8];

#[test]
fn packet_equal_match() {
    let rows: &[&[u8]] = &[HEADER, b"\x00\x00\x00\x02\x00\x00\x00\x00"];
    let p1 = packet_from(DnsProtocol::Dns, rows);
    let p2 = packet_from(DnsProtocol::Dns, rows);
    assert!(p1 == p2);
}

#[test]
fn packet_equal_no_match() {
    let p1 = packet_from(
        DnsProtocol::Dns,
        &[HEADER, b"\x00\x00\x00\x02\x00\x00\x00\x00"],
    );
    let p2 = packet_from(
        DnsProtocol::Dns,
        &[HEADER, b"\x00\x00\x00\x02\x00\x00\x00\x01"],
    );
    assert!(p1 != p2);
}

// dns_ede_rcode_is_dnssec()

#[test]
fn dns_ede_rcode_is_dnssec() {
    assert!(super::super::dns_ede_rcode_is_dnssec(
        DNS_EDE_RCODE_UNSUPPORTED_DNSKEY_ALG
    ));
    assert!(super::super::dns_ede_rcode_is_dnssec(
        DNS_EDE_RCODE_UNSUPPORTED_DS_DIGEST
    ));
    assert!(super::super::dns_ede_rcode_is_dnssec(
        DNS_EDE_RCODE_DNSSEC_INDETERMINATE
    ));
    assert!(super::super::dns_ede_rcode_is_dnssec(
        DNS_EDE_RCODE_DNSSEC_BOGUS
    ));
    assert!(super::super::dns_ede_rcode_is_dnssec(
        DNS_EDE_RCODE_SIG_EXPIRED
    ));
    assert!(super::super::dns_ede_rcode_is_dnssec(
        DNS_EDE_RCODE_SIG_NOT_YET_VALID
    ));
    assert!(super::super::dns_ede_rcode_is_dnssec(
        DNS_EDE_RCODE_DNSKEY_MISSING
    ));
    assert!(super::super::dns_ede_rcode_is_dnssec(
        DNS_EDE_RCODE_RRSIG_MISSING
    ));
    assert!(super::super::dns_ede_rcode_is_dnssec(
        DNS_EDE_RCODE_NO_ZONE_KEY_BIT
    ));
    assert!(super::super::dns_ede_rcode_is_dnssec(
        DNS_EDE_RCODE_NSEC_MISSING
    ));

    assert!(!super::super::dns_ede_rcode_is_dnssec(
        DNS_EDE_RCODE_BLOCKED
    ));
    assert!(!super::super::dns_ede_rcode_is_dnssec(
        DNS_EDE_RCODE_CENSORED
    ));
    assert!(!super::super::dns_ede_rcode_is_dnssec(DNS_EDE_RCODE_OTHER));
}

// format_dns_rcode()

#[test]
fn format_dns_rcode() {
    let str = super::super::format_dns_rcode(DNS_RCODE_SUCCESS);
    assert_eq!(str, "SUCCESS");

    let str = super::super::format_dns_rcode(DNS_RCODE_NXDOMAIN);
    assert_eq!(str, "NXDOMAIN");

    let str = super::super::format_dns_rcode(DNS_RCODE_SERVFAIL);
    assert_eq!(str, "SERVFAIL");

    let str = super::super::format_dns_rcode(DNS_RCODE_REFUSED);
    assert_eq!(str, "REFUSED");

    let str = super::super::format_dns_rcode(DNS_RCODE_BADTIME);
    assert_eq!(str, "BADTIME");
}

// format_dns_ede_rcode()

#[test]
fn format_dns_ede_rcode() {
    let str = super::super::format_dns_ede_rcode(DNS_EDE_RCODE_DNSSEC_BOGUS);
    assert_eq!(str, "DNSSEC Bogus");

    let str = super::super::format_dns_ede_rcode(DNS_EDE_RCODE_SIG_EXPIRED);
    assert_eq!(str, "Signature Expired");

    let str = super::super::format_dns_ede_rcode(DNS_EDE_RCODE_CENSORED);
    assert_eq!(str, "Censored");

    let str = super::super::format_dns_ede_rcode(DNS_EDE_RCODE_OTHER);
    assert_eq!(str, "Other");

    let str = super::super::format_dns_ede_rcode(DNS_EDE_RCODE_STALE_NXDOMAIN_ANSWER);
    assert_eq!(str, "Stale NXDOMAIN Answer");
}

// format_dns_svc_param_key()

#[test]
fn format_dns_svc_param_key() {
    let str = super::super::format_dns_svc_param_key(DNS_SVC_PARAM_KEY_ALPN);
    assert_eq!(str, "alpn");

    let str = super::super::format_dns_svc_param_key(DNS_SVC_PARAM_KEY_NO_DEFAULT_ALPN);
    assert_eq!(str, "no-default-alpn");

    let str = super::super::format_dns_svc_param_key(DNS_SVC_PARAM_KEY_PORT);
    assert_eq!(str, "port");

    let str = super::super::format_dns_svc_param_key(DNS_SVC_PARAM_KEY_IPV4HINT);
    assert_eq!(str, "ipv4hint");

    let str = super::super::format_dns_svc_param_key(DNS_SVC_PARAM_KEY_OHTTP);
    assert_eq!(str, "ohttp");
}

#[test]
fn overlong_domain() {
    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x3f012345678901234567890123456789012345678901234567890123456789012",
            b"\x3f012345678901234567890123456789012345678901234567890123456789012",
            b"\x3f012345678901234567890123456789012345678901234567890123456789012",
            b"\x3f012345678901234567890123456789012345678901234567890123456789012",
            b"\x00",
            &[0x00, DNS_TYPE_A as u8],
            &[0x00, DNS_CLASS_IN as u8],
        ],
    );
    dns_packet_validate_query(&packet).unwrap();
    assert_eq!(dns_packet_read_key(&packet).err(), Some(Errno::EBADMSG));

    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x3f012345678901234567890123456789012345678901234567890123456789012",
            b"\x3f012345678901234567890123456789012345678901234567890123456789012",
            b"\x3f012345678901234567890123456789012345678901234567890123456789012",
            b"\x3e01234567890123456789012345678901234567890123456789012345678901",
            b"\x00",
            &[0x00, DNS_TYPE_A as u8],
            &[0x00, DNS_CLASS_IN as u8],
        ],
    );
    dns_packet_validate_query(&packet).unwrap();
    assert_eq!(dns_packet_read_key(&packet).err(), Some(Errno::EBADMSG));

    let packet = packet_from(
        DnsProtocol::Dns,
        &[
            b"\x00\x42\x00\x00",
            b"\x00\x01\x00\x00\x00\x00\x00\x00",
            b"\x3f012345678901234567890123456789012345678901234567890123456789012",
            b"\x3f012345678901234567890123456789012345678901234567890123456789012",
            b"\x3f012345678901234567890123456789012345678901234567890123456789012",
            b"\x3d0123456789012345678901234567890123456789012345678901234567890",
            b"\x00",
            &[0x00, DNS_TYPE_A as u8],
            &[0x00, DNS_CLASS_IN as u8],
        ],
    );
    dns_packet_validate_query(&packet).unwrap();
    let (key, _) = dns_packet_read_key(&packet).unwrap();

    assert_eq!(
        key.name(),
        ("0123456789".repeat(6) + "012.").repeat(3) + &"0123456789".repeat(6) + "0"
    );
}

// Limits of following pointers

/// A reply whose first record has a staircase of pointers as data, each to the one before it, and whose other records have a
/// name that points to the last of them.
fn pointer_staircase(staircase_pointers: usize, names: usize) -> DnsPacket {
    const HEADER: [u8; 6] = [
        0,
        0,
        BIT_QR | BIT_RD,
        BIT_RA | DNS_RCODE_SUCCESS as u8,
        0,
        0,
    ];
    // Of type 65280, which is for private use, and class IN, with a TTL of 0.
    const FIXED: [u8; 8] = [0xff, 0x00, 0x00, 0x01, 0, 0, 0, 0];
    let pointer = |target: usize| (DNS_COMPRESSION_POINTER_FLAG | target as u16).to_be_bytes();

    let rdata_base = DNS_PACKET_HEADER_SIZE + 1 + 10;
    assert!(rdata_base + 2 * staircase_pointers <= DNS_COMPRESSION_OFFSET_MAX.into());
    let rdlength = 2 + 2 * staircase_pointers;

    let mut buf = HEADER.to_vec();
    buf.extend((1 + names as u16).to_be_bytes());
    buf.extend([0; 4]);
    buf.push(0);
    buf.extend(FIXED);
    buf.extend((rdlength as u16).to_be_bytes());

    // The staircase leads to the root, which is filled up to two bytes.
    assert_eq!(buf.len(), rdata_base);
    buf.extend([0; 2]);
    for i in 0..staircase_pointers {
        buf.extend(pointer(rdata_base + 2 * i));
    }
    for _ in 0..names {
        buf.extend(pointer(rdata_base + 2 * staircase_pointers));
        buf.extend(FIXED);
        buf.extend([0; 2]);
    }
    assert_eq!(buf.len(), rdata_base + rdlength + names * (2 + 10));

    packet_from(DnsProtocol::Dns, &[&buf])
}

#[test]
fn compression_pointer_chain_exceeds_per_name_cap() {
    let packet = pointer_staircase(DNS_COMPRESSION_JUMPS_MAX as usize + 50, 1);
    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
}

#[test]
fn compression_pointer_chain_per_name_cap_boundary() {
    let mut packet = pointer_staircase(DNS_COMPRESSION_JUMPS_MAX as usize - 1, 1);
    dns_packet_extract(&packet).unwrap();
    assert_eq!(dns_answer_size(&packet.answer()), 2);
    dns_packet_patch_ttls(&mut packet, now(libc::CLOCK_BOOTTIME)).unwrap();

    let packet = pointer_staircase(DNS_COMPRESSION_JUMPS_MAX as usize, 1);
    assert_eq!(dns_packet_extract(&packet).err(), Some(Errno::EBADMSG));
}
