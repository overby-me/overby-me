use super::*;
use std::net::{Ipv4Addr, Ipv6Addr};

#[test]
fn test_nfproto() {
    for name in ["arp", "bridge", "inet", "ip", "ip6", "netdev"] {
        assert_eq!(
            nfproto_from_string(name).and_then(nfproto_to_string),
            Some(name)
        );
    }
    assert_eq!(
        (
            nfproto_from_string("ip4"),
            nfproto_to_string(0),
            nfproto_is_valid(0)
        ),
        (None, None, true)
    );
    assert!(!nfproto_is_valid(4));
}

#[cfg(target_endian = "little")]
#[test]
fn the_batch_is_what_the_kernel_expects() {
    let batch = setelem_batch(
        7,
        true,
        1,
        "t",
        "set",
        &[(&[1, 2, 3, 4, 5, 6, 7, 8], false)],
    );
    #[rustfmt::skip]
    let expected = [
        // NFNL_MSG_BATCH_BEGIN for subsystem 10, request and acknowledgement
        20, 0, 0, 0, 16, 0, 5, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 10,
        // NFT_MSG_NEWSETELEM of nftables, also with NLM_F_CREATE
        60, 0, 0, 0, 12, 10, 5, 4, 8, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 7,
        6, 0, 1, 0, b"t"[0], 0, 0, 0,
        8, 0, 2, 0, b"s"[0], b"e"[0], b"t"[0], 0,
        // list, element, key, value
        24, 0, 3, 0x80, 20, 0, 0, 0x80, 16, 0, 1, 0x80, 12, 0, 1, 0, 1, 2, 3, 4, 5, 6, 7, 8,
        // NFNL_MSG_BATCH_END
        20, 0, 0, 0, 17, 0, 5, 0, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 10,
    ];
    assert_eq!(batch, expected);
}

#[test]
fn ranges_end_after_the_last_address() {
    let v4 = |a: [u8; 4]| Ipv4Addr::from(a).octets().to_vec();
    assert_eq!(
        ip_range(Ipv4Addr::new(10, 1, 2, 3).into(), 8),
        Ok((v4([10, 0, 0, 0]), v4([11, 0, 0, 0])))
    );
    assert_eq!(
        ip_range(Ipv4Addr::new(255, 1, 2, 3).into(), 24),
        Ok((v4([255, 1, 2, 0]), v4([255, 1, 3, 0])))
    );
    assert_eq!(
        ip_range(Ipv4Addr::new(255, 255, 255, 3).into(), 24),
        Ok((v4([255, 255, 255, 0]), v4([0; 4])))
    );
    let (start, end) = ip_range("fe80::1:2:3:4".parse::<Ipv6Addr>().unwrap().into(), 64).unwrap();
    assert_eq!(start, "fe80::".parse::<Ipv6Addr>().unwrap().octets());
    assert_eq!(end, "fe80:0:0:1::".parse::<Ipv6Addr>().unwrap().octets());
}

#[test]
fn errors_are_found_among_the_replies() {
    let reply = |serial: u32, error: i32| {
        let mut m = Vec::new();
        m.extend(36u32.to_ne_bytes());
        m.extend((libc::NLMSG_ERROR as u16).to_ne_bytes());
        m.extend(0u16.to_ne_bytes());
        m.extend(serial.to_ne_bytes());
        m.extend(0u32.to_ne_bytes());
        m.extend((-error).to_ne_bytes());
        m.extend([0; 16]);
        m
    };
    let both = [reply(1, 0), reply(2, libc::ENOENT)].concat();
    assert_eq!(
        acknowledgements(&both),
        [(1, Ok(())), (2, Err(Errno::ENOENT))]
    );
    assert_eq!(acknowledgements(&both[..40]), [(1, Ok(()))]);
    assert_eq!(acknowledgements(&[]), []);
}
