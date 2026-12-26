use super::*;
use crate::in_addr_util::in_addr_prefix_to_string;

fn parse(s: &str, prefixes: &mut IndexSet<InAddrPrefix>) {
    config_parse_in_addr_prefixes(
        SyntaxLocation::default(),
        "Service",
        "IPAddressAllow",
        0,
        s,
        prefixes,
    );
}

#[test]
fn any_length_is_formatted() {
    for a in [
        "192.168.0.1",
        "10.11.12.13",
        "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
        "::1",
        "fe80::",
    ] {
        for l in [0, 1, 31, 32, 256, u32::MAX] {
            assert_eq!(
                in_addr_prefix_to_string(a.parse().unwrap(), l),
                format!("{a}/{l}")
            );
        }
    }
}

#[test]
fn covered_networks_are_dropped() {
    let mut prefixes = IndexSet::new();
    for i in 0..=255u8 {
        parse(
            &format!(
                "169.254.{i}.0/24 {}/16",
                Ipv6Addr::new(0xff00 | u16::from(i), 0, 0, 0, 0, 0, 0, 0)
            ),
            &mut prefixes,
        );
        for j in 0..=255u8 {
            let a = Ipv6Addr::new(0xff00 | u16::from(i), u16::from(j) << 8, 0, 0, 0, 0, 0, 0);
            parse(&format!("169.254.{i}.{j}/32 {a}/24"), &mut prefixes);
        }
    }
    let mut step = |add: &str, before: usize, after: usize, any: bool| {
        parse(add, &mut prefixes);
        if add.is_empty() {
            return;
        }
        assert_eq!(prefixes.len(), before);
        assert_eq!(in_addr_prefixes_is_any(&prefixes), any);
        in_addr_prefixes_reduce(&mut prefixes);
        assert_eq!(prefixes.len(), after);
        assert_eq!(in_addr_prefixes_is_any(&prefixes), any);
    };
    step("169.254.0.0/24", 2 * 256 * 257, 2 * 256, false);
    step("link-local", 2 * 256 + 2, 256 + 2, false);
    step("multicast", 256 + 4, 4, false);
    step("any", 6, 2, true);
}

#[test]
fn words_and_resetting() {
    let mut prefixes = IndexSet::new();
    parse("localhost 10.1.2.3/8 bogus 1.2.3.4/33 ::1", &mut prefixes);
    let s: Vec<String> = prefixes.iter().map(ToString::to_string).collect();
    assert_eq!(s, ["127.0.0.0/8", "::1/128", "10.0.0.0/8"]);
    let mut other = IndexSet::new();
    in_addr_prefixes_merge(&mut other, &prefixes);
    assert_eq!(other, prefixes);
    parse("", &mut prefixes);
    assert!(prefixes.is_empty());

    let at = SyntaxLocation::default();
    config_parse_in_addr_prefixes(
        at,
        "Route",
        "Gateway",
        libc::AF_INET,
        "any ::1 1.1.1.1",
        &mut prefixes,
    );
    let s: Vec<String> = prefixes.iter().map(ToString::to_string).collect();
    assert_eq!(s, ["0.0.0.0/0", "1.1.1.1/32"]);
}
