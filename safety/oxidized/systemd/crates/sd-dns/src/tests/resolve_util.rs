use std::net::Ipv6Addr;

use sd_basic::conf_parser::ParseContext;

use super::*;

#[test]
fn from_string() {
    for (s, dnssec, dns_over_tls, support, cache) in [
        (
            "yes",
            Some(DnssecMode::Yes),
            Some(DnsOverTlsMode::Yes),
            Some(ResolveSupport::Yes),
            Some(DnsCacheMode::Yes),
        ),
        (
            "off",
            Some(DnssecMode::No),
            Some(DnsOverTlsMode::No),
            Some(ResolveSupport::No),
            Some(DnsCacheMode::No),
        ),
        (
            "allow-downgrade",
            Some(DnssecMode::AllowDowngrade),
            None,
            None,
            None,
        ),
        (
            "opportunistic",
            None,
            Some(DnsOverTlsMode::Opportunistic),
            None,
            None,
        ),
        ("resolve", None, None, Some(ResolveSupport::Resolve), None),
        (
            "no-negative",
            None,
            None,
            None,
            Some(DnsCacheMode::NoNegative),
        ),
        ("", None, None, None, None),
    ] {
        assert_eq!(dnssec_mode_from_string(s), dnssec, "{s}");
        assert_eq!(dns_over_tls_mode_from_string(s), dns_over_tls, "{s}");
        assert_eq!(resolve_support_from_string(s), support, "{s}");
        assert_eq!(dns_cache_mode_from_string(s), cache, "{s}");
    }
}

#[test]
fn config_parse() {
    let c = |rvalue| ParseContext {
        unit: None,
        filename: "test",
        line: 1,
        section: None,
        section_line: 0,
        lvalue: "DNSSEC",
        ltype: 0,
        rvalue,
    };
    let mut mode = DnssecMode::No;
    assert_eq!(config_parse_dnssec_mode(&c("true"), &mut mode), Ok(true));
    assert_eq!(mode, DnssecMode::Yes);
    // Something else leaves it as it is.
    let mut mode = None;
    assert_eq!(config_parse_dnssec_mode(&c("maybe"), &mut mode), Ok(false));
    assert_eq!(mode, None::<DnssecMode>);
    assert_eq!(
        config_parse_dnssec_mode(&c("allow-downgrade"), &mut mode),
        Ok(true)
    );
    assert_eq!(mode, Some(DnssecMode::AllowDowngrade));
}

#[test]
fn dns_server_address_valid_() {
    for (a, valid) in [
        (IpAddr::V4(Ipv4Addr::UNSPECIFIED), false),
        (Ipv6Addr::UNSPECIFIED.into(), false),
        (INADDR_DNS_STUB.into(), false),
        (INADDR_DNS_PROXY_STUB.into(), false),
        (Ipv4Addr::LOCALHOST.into(), true),
        (Ipv6Addr::LOCALHOST.into(), true),
    ] {
        assert_eq!(dns_server_address_valid(a), valid, "{a}");
    }
}
