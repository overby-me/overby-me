//! The part of test-resolve-tables.c that is about types and classes.

use super::*;

#[test]
fn types() {
    let mut text = String::new();
    for i in 0..DNS_TYPE_MAX {
        let Some(s) = dns_type_to_string(i) else {
            continue;
        };
        assert_eq!(dns_type_from_string(s), Some(i));
        assert_eq!(dns_type_from_string(&s.to_lowercase()), Some(i));
        assert!(s.len() <= "TYPE65535".len() + 1);
        let words = [
            (dns_type_is_pseudo(i), " pseudo"),
            (dns_type_is_valid_query(i), " valid_query"),
            (dns_type_is_valid_rr(i), " is_valid_rr"),
            (dns_type_may_redirect(i), " may_redirect"),
            (dns_type_is_dnssec(i), " dnssec"),
            (dns_type_is_obsolete(i), " obsolete"),
            (dns_type_may_wildcard(i), " wildcard"),
            (dns_type_apex_only(i), " apex_only"),
            (dns_type_needs_authentication(i), " needs_authentication"),
        ];
        text += &format!("{s:<11}");
        text.extend(words.iter().filter(|(is, _)| *is).map(|(_, w)| *w));
        text += "\n";
    }
    // What the test prints when it is compiled from C.
    assert_eq!(text, include_str!("dns_type.txt"));
}

#[test]
fn types_from_string() {
    for (s, type_) in [
        ("TYPE1", Some(DNS_TYPE_A)),
        ("type65535", Some(65535)),
        ("TYPE65536", None),
        ("TYPE", None),
        ("TYPEx", None),
        ("", None),
        ("AA", None),
        ("NSAP_PTR", None),
        ("nsap-ptr", Some(DNS_TYPE_NSAP_PTR)),
    ] {
        assert_eq!(dns_type_from_string(s), type_, "{s}");
    }
    assert_eq!(dns_type_to_string(DNS_TYPE_MAX), None);
}

#[test]
fn classes() {
    let named = |i| {
        let s = dns_class_to_string(i)?;
        assert_eq!(dns_class_from_string(&s.to_lowercase()), Some(i));
        Some((s, dns_class_is_pseudo(i), dns_class_is_valid_rr(i)))
    };
    let classes: Vec<_> = (0..=DNS_CLASS_ANY).filter_map(named).collect();
    assert_eq!(classes, [("IN", false, true), ("ANY", true, false)]);
    assert_eq!(dns_class_from_string("CH"), None);
}

#[test]
fn families() {
    assert_eq!(dns_type_to_af(DNS_TYPE_A), Ok(libc::AF_INET));
    assert_eq!(dns_type_to_af(DNS_TYPE_AAAA), Ok(libc::AF_INET6));
    assert_eq!(dns_type_to_af(DNS_TYPE_ANY), Ok(libc::AF_UNSPEC));
    assert_eq!(dns_type_to_af(DNS_TYPE_TXT), Err(Errno::EINVAL));
}

/// The parts of the same test that are about messages.
#[test]
fn messages() {
    use crate::dns_packet::*;

    let names: Vec<_> = (0..DNS_RCODE_MAX_DEFINED)
        .filter_map(|i| {
            let name = dns_rcode_to_string(i)?;
            assert_eq!(dns_rcode_from_string(name), Some(i));
            Some(format!("{i} {name}"))
        })
        .collect();
    // What the test prints when it is compiled from C.
    assert_eq!(
        names.join(","),
        "0 SUCCESS,1 FORMERR,2 SERVFAIL,3 NXDOMAIN,4 NOTIMP,5 REFUSED,6 YXDOMAIN,7 YRRSET,8 NXRRSET,\
         9 NOTAUTH,10 NOTZONE,11 DSOTYPENI,16 BADVERS,17 BADKEY,18 BADTIME,19 BADMODE,20 BADNAME,\
         21 BADALG,22 BADTRUNC,23 BADCOOKIE"
    );
    assert_eq!(dns_rcode_from_string("BADSIG"), None);
    assert_eq!(
        (&*format_dns_rcode(3), &*format_dns_rcode(12)),
        ("NXDOMAIN", "12")
    );

    let protocols: Vec<_> = DnsProtocol::ALL.iter().map(|p| p.as_str()).collect();
    assert_eq!(protocols, ["dns", "mdns", "llmnr"]);
    for p in DnsProtocol::ALL {
        assert_eq!(DnsProtocol::from_string(p.as_str()), Some(*p));
    }
}
