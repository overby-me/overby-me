use super::*;
use crate::networkd_manager::manager_new;
use crate::test_util::{new_link, parse_network};

const SECRET: &str = "86b123b969ba4b7eb8b3d8605123525a";

fn parse(tokens: &[&str]) -> (IndexSet<Rc<Ipv6Token>>, Vec<bool>) {
    let mut set = IndexSet::new();
    let used = tokens.iter().map(|rvalue| {
        let c = ParseContext {
            unit: None,
            filename: "filename",
            line: 1,
            section: Some("IPv6AcceptRA"),
            section_line: 1,
            lvalue: "Token",
            ltype: 0,
            rvalue,
        };
        config_parse_address_generation_type(&c, &mut set).unwrap()
    });
    let used = used.collect();
    (set, used)
}

fn addresses(tokens: &[&str], prefix: &str) -> Vec<Ipv6Addr> {
    let mut m = manager_new(true).unwrap();
    let network = parse_network(&m, "");
    let link = new_link(&mut m, 99, "veth99", network);
    let generated =
        radv_generate_addresses(&link, &parse(tokens).0, prefix.parse().unwrap(), 64).unwrap();
    generated.into_keys().collect()
}

fn list(addresses: &[&str]) -> Vec<Ipv6Addr> {
    addresses.iter().map(|a| a.parse().unwrap()).collect()
}

/// 25-ipv6-prefix-veth-token-prefixstable.network of upstream's integration tests, which says what is invalid.
#[test]
fn tokens() {
    let null = "00000000000000000000000000000000";
    let invalid = [
        &format!("prefixstable:2002:da8:1::,{null}"),
        "prefixstable:2002:da8:1::,",
        &format!("prefixstable,{null}"),
        "prefixstable,",
        "prefixstable@",
        "prefixstableé",
        "prefixstable:",
        "static",
        "static:",
        "static:::",
        "::",
        "2001:db8::",
    ];
    assert_eq!(
        parse(&invalid),
        (IndexSet::new(), vec![false; invalid.len()])
    );

    let token = |generation_type, address: &str, secret_key: &str| {
        Rc::new(Ipv6Token {
            generation_type,
            address: address.parse().unwrap(),
            secret_key: secret_key.parse().unwrap(),
        })
    };
    use AddressGenerationType::{Eui64, PrefixStable, Static};
    let with_key = &format!("prefixstable:2002:da8:1::1,{SECRET}");
    let valid = [
        "prefixstable",
        "prefixstable:2002:da8:1::",
        with_key,
        &format!("prefixstable,{SECRET}"),
    ];
    let expected = [
        token(PrefixStable, "::", null),
        token(PrefixStable, "2002:da8:1::", null),
        // Only the prefix of 64 bits counts.
        token(PrefixStable, "2002:da8:1::", SECRET),
        token(PrefixStable, "::", SECRET),
    ];
    assert_eq!(parse(&valid).0, IndexSet::from(expected));
    assert_eq!(
        parse(&["eui64", "::1a:2b:3c:4d", "static:2001:db8::1a:2b:3c:4d"]).0,
        // Here the rest.
        IndexSet::from([
            token(Eui64, "::", null),
            token(Static, "::1a:2b:3c:4d", null)
        ])
    );
    assert!(parse(&["eui64", ""]).0.is_empty());
}

/// The addresses that upstream's integration tests expect for this interface, test_ipv6_token_prefixstable().
#[test]
fn stable_private_addresses() {
    let token = &format!("prefixstable:2002:da8:1::,{SECRET}");
    assert_eq!(
        addresses(&[token], "2002:da8:1::"),
        list(&["2002:da8:1:0:b47e:7975:fc7a:7d6e"])
    );
    // The token is for another prefix, so there is EUI-64.
    assert_eq!(
        addresses(&[token], "2002:da8:2::"),
        list(&["2002:da8:2:0:1034:56ff:fe78:9abc"])
    );
    // This one is for all prefixes.
    let token = &format!("prefixstable,{SECRET}");
    assert_eq!(
        addresses(&[token], "2002:da8:2::"),
        list(&["2002:da8:2:0:f689:561a:8eda:7443"])
    );
}

/// The kernel said twice that the address is in use.
#[test]
fn stable_private_addresses_after_conflicts() {
    let mut m = manager_new(true).unwrap();
    let network = parse_network(&m, "");
    let link = new_link(&mut m, 99, "veth99", network);
    let mut address = Address::new("2002:da8:1:0:b47e:7975:fc7a:7d6e".parse().unwrap(), 64);
    address.source.set(NetworkConfigSource::NDisc);
    assert_eq!(regenerate_address(&mut address, &link), Ok(false));

    address.token = RefCell::new(parse(&[&format!("prefixstable,{SECRET}")]).0.pop());
    for expected in [
        "2002:da8:1:0:da5d:e50a:43fd:5d0f",
        "2002:da8:1:0:c7e4:77ec:eb31:1b0d",
    ] {
        assert_eq!(regenerate_address(&mut address, &link), Ok(true));
        assert_eq!(address.in_addr, expected.parse::<IpAddr>().unwrap());
    }
    assert_eq!(
        regenerate_address(&mut address, &link),
        Err(Errno::EADDRINUSE)
    );
    address.in_addr = "2002:da8:1::1".parse().unwrap();
    assert_eq!(
        regenerate_address(&mut address, &link),
        Err(Errno::EADDRNOTAVAIL)
    );
}

#[test]
fn static_and_eui64_addresses() {
    let tokens = [
        "::1a:2b:3c:4d",
        "eui64",
        "static:::fa:de:ca:fe",
        "static:::1a:2b:3c:4d",
    ];
    assert_eq!(
        addresses(&tokens, "2001:db8:0:1::5"),
        list(&[
            "2001:db8:0:1:1a:2b:3c:4d",
            "2001:db8:0:1:1034:56ff:fe78:9abc",
            "2001:db8:0:1:fa:de:ca:fe"
        ])
    );
}

/// Subnet-router anycast, and the two ranges of RFC 5453 and RFC 2526.
#[test]
fn reserved_addresses() {
    for (address, valid) in [
        ("::1", false),
        ("200:5eff:fe00::1", false),
        ("fdff:ffff:ffff:ff80::1", false),
        ("fdff:ffff:ffff:ff7f::1", true),
        ("2002:da8:1:0:b47e:7975:fc7a:7d6e", true),
    ] {
        assert_eq!(
            stable_private_address_is_valid(address.parse().unwrap()),
            valid,
            "{address}"
        );
    }
}
