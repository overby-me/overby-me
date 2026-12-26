use super::*;
use libc::{AF_INET, AF_INET6};

fn a(s: &str) -> IpAddr {
    in_addr_from_string_auto(s).unwrap_or_else(|_| panic!("{s}"))
}

#[test]
fn prefixes_parse() {
    let one = |p: &str, family, expected: Result<(&str, u8)>, refuse: Result<u8>| {
        let expected = expected.map(|(s, l)| InAddrPrefix::new(a(s), l));
        assert_eq!(in_addr_prefix_from_string(p, family), expected, "{p}");
        if let Ok(expected) = expected {
            assert_eq!(expected.family(), family);
            assert_eq!(in_addr_prefix_from_string_auto(p), Ok(expected), "{p}");
            let r = in_addr_prefix_from_string_auto_full(p, InAddrPrefixLenMode::Refuse);
            assert_eq!(r.map(|p| p.prefixlen), refuse, "{p}");
        }
    };
    for family in [AF_INET, AF_INET6] {
        for p in ["", "/", "/8"] {
            one(p, family, Err(Errno::EINVAL), Err(Errno::EINVAL));
        }
    }
    one("1.2.3.4", AF_INET, Ok(("1.2.3.4", 32)), Err(Errno::ENOANO));
    one("::1", AF_INET6, Ok(("::1", 128)), Err(Errno::ENOANO));
    for l in [0, 1, 2, 32] {
        one(&format!("1.2.3.4/{l}"), AF_INET, Ok(("1.2.3.4", l)), Ok(l));
    }
    for l in [0, 1, 2, 32, 33, 64, 128] {
        one(&format!("::1/{l}"), AF_INET6, Ok(("::1", l)), Ok(l));
    }
    one(
        "1.2.3.4/33",
        AF_INET,
        Err(Errno::ERANGE),
        Err(Errno::ERANGE),
    );
    one(
        "1.2.3.4/-1",
        AF_INET,
        Err(Errno::ERANGE),
        Err(Errno::ERANGE),
    );
    one("::1", AF_INET, Err(Errno::EINVAL), Err(Errno::EINVAL));
    one("::1/129", AF_INET6, Err(Errno::ERANGE), Err(Errno::ERANGE));
    one("::1/-1", AF_INET6, Err(Errno::ERANGE), Err(Errno::ERANGE));
    one(
        "::1",
        libc::AF_UNIX,
        Err(Errno::EAFNOSUPPORT),
        Err(Errno::EAFNOSUPPORT),
    );
}

#[test]
fn prefixes_print() {
    for p in [
        "0.0.0.0/32",
        "1.2.3.4/0",
        "1.2.3.4/24",
        "1.2.3.4/32",
        "255.255.255.255/32",
        "::1/128",
        "fd00:abcd::1/64",
        "fd00:abcd::1234:1/64",
        "1111:2222:3333:4444:5555:6666:7777:8888/128",
    ] {
        assert_eq!(in_addr_prefix_from_string_auto(p).unwrap().to_string(), p);
    }
    for p in [
        "0.0.0.0",
        "fd00:0000:0000:0000:0000:0000:0000:0001/64",
        "fd00:1111::0000:2222:3333:4444:0001/64",
    ] {
        let x = in_addr_prefix_from_string_auto(p).unwrap();
        assert_eq!(in_addr_prefix_from_string_auto(&x.to_string()), Ok(x));
    }
}

/// inet_ntop() differs from the standard library for IPv4-compatible addresses.
#[test]
fn addresses_print() {
    for s in [
        "192.168.0.1",
        "10.11.12.13",
        "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        "::1",
        "::",
        "fe80::",
        "::ffff:1.2.3.4",
        "::1.2.3.4",
        "::0.1.0.0",
        "1:0:0:2::3",
        "0:0:1::",
    ] {
        assert_eq!(in_addr_to_string(a(s)), s);
    }
    let long =
        |s, port, ifindex, name| in_addr_port_ifindex_name_to_string(a(s), port, ifindex, name);
    assert_eq!(long("fe80::1", 53, 2, Some("x")), "[fe80::1]:53%2#x");
    assert_eq!(long("fe80::1", 0, 2, None), "fe80::1%2");
    assert_eq!(long("fd80::1", 53, 2, None), "[fd80::1]:53");
    assert_eq!(long("1.2.3.4", 53, 2, Some("")), "1.2.3.4:53");
    assert_eq!(long("1.2.3.4", 0, 0, Some("x")), "1.2.3.4#x");
}

#[test]
fn classification() {
    assert!(
        in_addr_is_null(a("0.0.0.0")) && in_addr_is_null(a("::")) && !in_addr_is_null(a("0.0.0.1"))
    );
    for (s, multicast) in [
        ("192.168.3.11", false),
        ("224.0.0.1", true),
        ("FF01::1", true),
        ("2001:db8::c:69b:aeff:fe53:743e", false),
    ] {
        assert_eq!(in_addr_is_multicast(a(s)), multicast);
    }
    assert!(in_addr_is_link_local(a("169.254.3.4")) && !in_addr_is_link_local(a("169.255.3.4")));
    assert!(in_addr_is_link_local(a("febf::1")) && !in_addr_is_link_local(a("fec0::1")));
    assert!(in_addr_is_localhost(a("127.4.5.6")) && !in_addr_is_localhost_one(a("127.4.5.6")));
    assert!(in_addr_is_localhost_one(a("127.0.0.1")) && in_addr_is_localhost_one(a("::1")));
    let v4 = |s: &str| s.parse::<Ipv4Addr>().unwrap();
    assert!(
        in4_addr_is_link_local_dynamic(v4("169.254.1.0"))
            && !in4_addr_is_link_local_dynamic(v4("169.254.255.1"))
    );
    assert!(
        in4_addr_is_local_multicast(v4("224.0.0.9"))
            && !in4_addr_is_local_multicast(v4("224.0.1.9"))
    );
}

#[test]
fn intersections() {
    for (x, xl, y, yl, result) in [
        ("255.255.255.255", 32, "255.255.255.254", 32, false),
        ("255.255.255.255", 0, "255.255.255.255", 32, true),
        ("0.0.0.0", 0, "47.11.8.15", 32, true),
        ("1.1.1.1", 24, "1.1.1.1", 24, true),
        ("2.2.2.2", 24, "1.1.1.1", 24, false),
        ("1.1.1.1", 24, "1.1.1.127", 25, true),
        ("1.1.1.1", 24, "1.1.1.127", 26, true),
        ("1.1.1.1", 25, "1.1.1.127", 25, true),
        ("1.1.1.1", 25, "1.1.1.255", 25, false),
        (
            "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            128,
            "ffff:ffff:ffff:ffff:ffff:ffff:ffff:fffe",
            128,
            false,
        ),
        (
            "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            0,
            "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            128,
            true,
        ),
        (
            "::",
            0,
            "beef:beef:beef:beef:beef:beef:beef:beef",
            128,
            true,
        ),
        ("1::2", 64, "1::2", 64, true),
        ("2::2", 64, "1::2", 64, false),
        ("1::1", 120, "1::007f", 121, true),
        ("1::1", 120, "1::007f", 122, true),
        ("1::1", 121, "1::007f", 121, true),
        ("1::1", 121, "1::00ff", 121, false),
    ] {
        assert_eq!(
            in_addr_prefix_intersect(a(x), xl, a(y), yl),
            result,
            "{x}/{xl} {y}/{yl}"
        );
    }
}

#[test]
fn nth_prefix() {
    for (before, l, nth, after) in [
        ("192.168.0.0", 24, 1, Some("192.168.1.0")),
        ("192.168.0.0", 16, 1, Some("192.169.0.0")),
        ("192.168.0.0", 20, 1, Some("192.168.16.0")),
        ("0.0.0.0", 32, 1, Some("0.0.0.1")),
        ("255.255.255.254", 32, 1, Some("255.255.255.255")),
        ("255.255.255.255", 32, 1, None),
        ("255.255.255.0", 24, 1, None),
        ("4400::", 128, 1, Some("4400::0001")),
        ("4400::", 120, 1, Some("4400::0100")),
        ("4400::", 127, 1, Some("4400::0002")),
        ("4400::", 8, 1, Some("4500::")),
        ("4400::", 7, 1, Some("4600::")),
        ("::", 128, 1, Some("::1")),
        ("ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff", 128, 1, None),
        ("ffff:ffff:ffff:ffff:ffff:ffff:ffff:ff00", 120, 1, None),
        ("192.168.0.0", 24, 0, Some("192.168.0.0")),
        ("192.168.0.123", 24, 0, Some("192.168.0.0")),
        ("192.168.0.123", 24, 1, Some("192.168.1.0")),
        ("192.168.0.0", 24, 4, Some("192.168.4.0")),
        ("192.168.0.0", 25, 1, Some("192.168.0.128")),
        ("192.168.255.0", 25, 1, Some("192.168.255.128")),
        ("192.168.255.0", 24, 0, Some("192.168.255.0")),
        ("255.255.255.255", 0, 1, None),
        ("4400::", 64, 1, Some("4400:0:0:1::")),
        ("4400::", 64, 2, Some("4400:0:0:2::")),
        ("4400::", 64, 0xbad, Some("4400:0:0:0bad::")),
        ("4400:0:0:ffff::", 64, 1, Some("4400:0:1::")),
        ("4400::", 56, (1 << 48) - 1, Some("44ff:ffff:ffff:ff00::")),
        ("0000::", 8, 255, Some("ff00::")),
        ("0000::", 8, 256, None),
        ("ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff", 0, 1, None),
        (
            "1234:5678:90ab:cdef:1234:5678:90ab:cdef",
            12,
            1,
            Some("1240::"),
        ),
    ] {
        assert_eq!(
            in_addr_prefix_nth(a(before), l, nth).ok(),
            after.map(a),
            "{before}/{l} {nth}"
        );
    }
}

#[test]
fn ranges() {
    for (s, l, start, end) in [
        ("192.168.123.123", 24, "192.168.123.0", "192.168.124.0"),
        ("192.168.123.123", 16, "192.168.0.0", "192.169.0.0"),
        ("dead:beef::", 64, "dead:beef::", "dead:beef:0:1::"),
        ("dead:0:0:beef::", 64, "dead:0:0:beef::", "dead:0:0:bef0::"),
        ("2001::", 48, "2001::", "2001:0:1::"),
        ("2001::", 56, "2001::", "2001:0:0:0100::"),
        ("2001::", 65, "2001::", "2001::8000:0:0:0"),
        ("2001::", 66, "2001::", "2001::4000:0:0:0"),
        ("2001::", 127, "2001::", "2001::2"),
    ] {
        assert_eq!(
            in_addr_prefix_range(a(s), l),
            Ok((a(start), a(end))),
            "{s}/{l}"
        );
    }
}

#[test]
fn random_prefixes_keep_the_fixed_part() {
    for (s, fixed, l) in [
        ("192.168.10.1", 31, 32),
        ("192.168.10.1", 24, 26),
        ("192.168.10.1", 16, 24),
        ("192.168.10.1", 8, 24),
        ("192.168.10.1", 8, 16),
        ("fd00::1", 16, 64),
        ("fd00::1", 8, 16),
        ("fd00::1", 9, 13),
    ] {
        let x = in_addr_random_prefix(a(s), fixed, l).unwrap();
        assert_eq!(
            in_addr_mask(x, fixed as u8),
            in_addr_mask(a(s), fixed as u8)
        );
        assert_eq!(in_addr_mask(x, l as u8), x);
    }
    assert_eq!(
        in_addr_random_prefix(a("1.2.3.4"), 8, 8),
        Err(Errno::EINVAL)
    );
    assert_eq!(in_addr_random_prefix(a("1.2.3.4"), 0, 0), Ok(a("1.2.3.4")));
}

#[test]
fn netmasks() {
    for l in 0..=32 {
        let IpAddr::V4(mask) = in_addr_prefixlen_to_netmask(AF_INET, l).unwrap() else {
            panic!()
        };
        assert_eq!(u32::from(mask).leading_ones(), u32::from(l));
        assert_eq!(in4_addr_netmask_to_prefixlen(mask), l);
    }
    for (l, s) in [
        (0, "::"),
        (1, "8000::"),
        (7, "fe00::"),
        (9, "ff80::"),
        (33, "ffff:ffff:8000::"),
        (64, "ffff:ffff:ffff:ffff::"),
        (97, "ffff:ffff:ffff:ffff:ffff:ffff:8000:0"),
        (127, "ffff:ffff:ffff:ffff:ffff:ffff:ffff:fffe"),
        (128, "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"),
    ] {
        assert_eq!(in_addr_prefixlen_to_netmask(AF_INET6, l), Ok(a(s)));
    }
    let mask = |s: &str| in4_addr_default_subnet_mask(s.parse().unwrap()).map(|m| m.to_string());
    assert_eq!(mask("10.1.1.1").unwrap(), "255.0.0.0");
    assert_eq!(mask("192.168.1.1").unwrap(), "255.255.255.0");
    assert_eq!(mask("224.0.0.1"), Err(Errno::ERANGE));
}

#[test]
fn coverage() {
    let covers = |prefix: &str, address: &str| {
        let (p, a) = (
            in_addr_prefix_from_string_auto(prefix).unwrap(),
            in_addr_prefix_from_string_auto(address).unwrap(),
        );
        in_addr_prefix_covers_full(p.address, p.prefixlen, a.address, a.prefixlen)
    };
    for (prefix, expected) in [
        ("192.168.235.129/32", false),
        ("192.168.235.130/32", false),
        ("169.254.0.0/17", false),
        ("169.254.128.0/17", false),
        ("0.0.0.0/1", false),
        ("128.0.0.0/1", true),
        ("0.0.0.0/0", true),
    ] {
        assert_eq!(covers(prefix, "192.168.0.128/32"), expected, "{prefix}");
    }
    for i in 0..=32 {
        for j in 0..=32 {
            assert_eq!(
                covers(&format!("192.168.0.128/{i}"), &format!("192.168.0.128/{j}")),
                i <= j
            );
        }
        assert_eq!(
            covers(&format!("192.168.235.129/{i}"), "192.168.0.128/32"),
            i <= 16
        );
    }
    for i in 0..=128 {
        assert_eq!(
            covers(&format!("dead:beef::/{i}"), "dead:0:beef::1/128"),
            i <= 16
        );
    }
    assert!(!covers("0.0.0.0/0", "::1"));
}
