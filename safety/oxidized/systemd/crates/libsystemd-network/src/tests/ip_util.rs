use std::net::Ipv4Addr;

use sd_basic::Errno;
use sd_basic::random_util::{random_bytes_allocate_iovec, random_u64_range};

use crate::ip_util::{ip_checksum, udp_packet_build, udp_packet_verify};

#[test]
fn checksum() {
    let buf = [
        0x45, 0x00, 0x02, 0x40, 0x00, 0x00, 0x00, 0x00, 0x40, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0xff, 0xff, 0xff, 0xff,
    ];
    assert_eq!(ip_checksum(&buf), 0x78ae);
}

#[test]
fn udp_packet_build_and_verify() {
    let n = random_u64_range(20) as usize + 20;
    let payload: Vec<Vec<u8>> = [
        1,
        0,
        1,
        1,
        3,
        1,
        2,
        1,
        n,
        n,
        n + 1,
        n + 1,
        n + 2,
        n + 3,
        n + 4,
        n + 5,
        n + 6,
    ]
    .into_iter()
    .map(random_bytes_allocate_iovec)
    .collect();
    let build = |payload: &[&[u8]]| {
        udp_packet_build(
            Ipv4Addr::new(192, 2, 0, 1),
            42,
            Ipv4Addr::new(192, 2, 0, 2),
            43,
            7,
            payload,
        )
        .unwrap()
    };
    let headers = build(&payload.iter().map(Vec::as_slice).collect::<Vec<_>>());
    let joined = payload.concat();
    assert_eq!(headers, build(&[&joined]));

    let packet = [&headers[..], &joined].concat();
    assert_eq!(udp_packet_verify(&packet, 43, false), Ok(&joined[..]));
    assert_eq!(udp_packet_verify(&packet, 43, true), Ok(&joined[..]));

    let bad = Err(Errno::EBADMSG);
    assert_eq!(
        udp_packet_verify(&packet, 42, false),
        bad,
        "UDP port mismatch"
    );
    assert_eq!(
        udp_packet_verify(&packet[..packet.len() - 1], 43, false),
        bad,
        "truncated packet"
    );

    let with = |offset: usize, bytes: &[u8]| {
        let mut packet = packet.clone();
        packet[offset..offset + bytes.len()].copy_from_slice(bytes);
        packet
    };
    let be16 = |offset: usize| u16::from_be_bytes([packet[offset], packet[offset + 1]]);

    let total = be16(2);
    for (offset, bytes, what) in [
        (0, vec![6 << 4 | 5], "bad IP version"),
        (0, vec![4 << 4 | 1], "bad IP header size"),
        (
            2,
            1u16.to_be_bytes().to_vec(),
            "packet size in IP header is smaller than IP header size",
        ),
        (
            2,
            (total + 1).to_be_bytes().to_vec(),
            "packet size in IP header is larger than the packet size",
        ),
        (9, vec![libc::IPPROTO_TCP as u8], "IP protocol mismatch"),
        (
            10,
            (!be16(10)).to_be_bytes().to_vec(),
            "bad IP header checksum",
        ),
        (
            24,
            1u16.to_be_bytes().to_vec(),
            "UDP length is smaller than the UDP header size",
        ),
        (
            24,
            (be16(24) - 1).to_be_bytes().to_vec(),
            "UDP length is smaller than the packet size",
        ),
        (
            24,
            (be16(24) + 1).to_be_bytes().to_vec(),
            "UDP length is larger than the packet size",
        ),
    ] {
        assert_eq!(
            udp_packet_verify(&with(offset, &bytes), 43, false),
            bad,
            "{what}"
        );
    }

    let check = if be16(26) != u16::MAX {
        !be16(26)
    } else {
        0xdead
    };
    let packet = with(26, &check.to_be_bytes());
    assert_eq!(udp_packet_verify(&packet, 43, false), Ok(&joined[..]));
    assert_eq!(
        udp_packet_verify(&packet, 43, true),
        bad,
        "bad UDP checksum"
    );

    let packet = with(26, &[0, 0]);
    assert_eq!(udp_packet_verify(&packet, 43, false), Ok(&joined[..]));
    assert_eq!(
        udp_packet_verify(&packet, 43, true),
        Ok(&joined[..]),
        "missing UDP checksum"
    );
}
