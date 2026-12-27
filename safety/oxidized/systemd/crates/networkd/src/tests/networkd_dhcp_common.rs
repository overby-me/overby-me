use super::*;
use crate::networkd_manager::manager_new;
use crate::networkd_network::network_new;

const NONE: i32 = AF_UNSPEC;

fn context<'a>(section: &'a str, lvalue: &'a str, ltype: i32, rvalue: &'a str) -> ParseContext<'a> {
    let section = Some(section);
    ParseContext {
        unit: Some("network"),
        filename: "filename",
        line: 1,
        section,
        section_line: 1,
        lvalue,
        ltype,
        rvalue,
    }
}

fn network() -> Network {
    network_new(&manager_new(true).unwrap(), "hogehoge.network", "hogehoge")
}

#[test]
fn duid_type() {
    let parse = |rvalue: &str| {
        let mut duid = Duid::default();
        config_parse_duid_type(&context("section", "lvalue", 0, rvalue), &mut duid).unwrap();
        duid
    };
    for (rvalue, expected, llt_time) in [
        ("", None, 0),
        ("link-layer-time", Some(SD_DUID_TYPE_LLT), 0),
        (
            "link-layer-time:2000-01-01 00:00:00 UTC",
            Some(SD_DUID_TYPE_LLT),
            946_684_800_000_000,
        ),
        ("vendor", Some(SD_DUID_TYPE_EN), 0),
        ("vendor:2000-01-01 00:00:00 UTC", None, 0),
        ("link-layer", Some(SD_DUID_TYPE_LL), 0),
        ("link-layer:2000-01-01 00:00:00 UTC", None, 0),
        ("uuid", Some(SD_DUID_TYPE_UUID), 0),
        ("uuid:2000-01-01 00:00:00 UTC", None, 0),
        ("foo", None, 0),
        ("foo:2000-01-01 00:00:00 UTC", None, 0),
        ("1234", Some(1234), 0),
        ("65536", None, 0),
    ] {
        let duid = parse(rvalue);
        assert_eq!(
            (duid.duid_type, duid.llt_time),
            (expected, llt_time),
            "{rvalue}"
        );
    }
}

#[test]
fn duid_rawdata() {
    let ok: Vec<u8> = (0..128).collect();
    let str_ok = ok
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":");
    let too_long = format!("{str_ok}:80");
    for (rvalue, expected) in [
        ("", &[][..]),
        (
            "00:11:22:33:44:55:66:77",
            &[0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77],
        ),
        ("00:11:22:", &[0x00, 0x11, 0x22]),
        ("000:11:22", &[]),
        ("00:111:22", &[]),
        ("0:1:2:3:4:5:6:7", &[0, 1, 2, 3, 4, 5, 6, 7]),
        ("11::", &[0x11]),
        ("abcdef", &[]),
        ("0x:11", &[]),
        (&too_long, &[]),
        (&str_ok, &ok),
    ] {
        let mut duid = Duid::default();
        config_parse_duid_rawdata(&context("section", "lvalue", 0, rvalue), &mut duid).unwrap();
        assert_eq!(duid.raw_data, expected, "{rvalue}");
    }
}

#[test]
fn duid_of_dhcp6_follows_that_of_dhcp4() {
    let mut n = network();
    config_parse_network_duid_type(&context("DHCPv4", "DUIDType", 0, "vendor"), &mut n).unwrap();
    assert_eq!(n.dhcp_duid.duid_type, Some(SD_DUID_TYPE_EN));
    assert_eq!(n.dhcp6_duid.duid_type, Some(SD_DUID_TYPE_EN));
    config_parse_duid_type(&context("DHCPv6", "DUIDType", 1, "uuid"), &mut n.dhcp6_duid).unwrap();
    config_parse_network_duid_type(&context("DHCPv4", "DUIDType", 0, "link-layer"), &mut n)
        .unwrap();
    assert_eq!(n.dhcp_duid.duid_type, Some(SD_DUID_TYPE_LL));
    assert_eq!(n.dhcp6_duid.duid_type, Some(SD_DUID_TYPE_UUID));

    // The same for the IAID.
    config_parse_iaid(&context("DHCPv4", "IAID", AF_INET, "1"), &mut n).unwrap();
    assert_eq!((n.dhcp_iaid, n.dhcp6_iaid), (1, 1));
    config_parse_iaid(&context("DHCPv6", "IAID", AF_INET6, "2"), &mut n).unwrap();
    config_parse_iaid(&context("DHCPv4", "IAID", AF_INET, "3"), &mut n).unwrap();
    assert_eq!((n.dhcp_iaid, n.dhcp6_iaid), (3, 2));
}

#[test]
fn dhcp() {
    for (rvalue, expected) in [
        ("yes", AddressFamily::YES),
        ("no", AddressFamily::NO),
        ("ipv4", AddressFamily::IPV4),
        ("ipv6", AddressFamily::IPV6),
        ("both", AddressFamily::YES),
        ("none", AddressFamily::NO),
        ("v4", AddressFamily::IPV4),
        ("v6", AddressFamily::IPV6),
    ] {
        for before in [AddressFamily::NO, AddressFamily::YES] {
            let mut family = before;
            assert_eq!(
                config_parse_dhcp(&context("Network", "DHCP", 0, rvalue), &mut family),
                Ok(true)
            );
            assert_eq!(family, expected, "{rvalue}");
        }
    }
    let mut family = AddressFamily::IPV4;
    assert_eq!(
        config_parse_dhcp(&context("Network", "DHCP", 0, "foo"), &mut family),
        Ok(false)
    );
    assert_eq!(family, AddressFamily::IPV4);
}

#[test]
fn route_metrics_and_tables() {
    let mut n = network();
    config_parse_dhcp_route_metric(&context("DHCP", "RouteMetric", NONE, "7"), &mut n).unwrap();
    assert_eq!(
        (
            n.dhcp_route_metric,
            n.ndisc_route_metric_low,
            n.dhcp_route_metric_set
        ),
        (7, 7, false)
    );
    config_parse_dhcp_route_metric(&context("DHCPv4", "RouteMetric", AF_INET, "8"), &mut n)
        .unwrap();
    config_parse_dhcp_route_metric(&context("DHCP", "RouteMetric", NONE, "9"), &mut n).unwrap();
    assert_eq!(
        (
            n.dhcp_route_metric,
            n.ndisc_route_metric_low,
            n.dhcp_route_metric_set
        ),
        (8, 9, true)
    );

    let mut parse = |rvalue| {
        config_parse_ndisc_route_metric(&context("IPv6AcceptRA", "RouteMetric", 0, rvalue), &mut n)
            .unwrap();
        (
            n.ndisc_route_metric_high,
            n.ndisc_route_metric_medium,
            n.ndisc_route_metric_low,
        )
    };
    assert_eq!(parse("1:2:3"), (1, 2, 3));
    for bad in ["1:2", "1:2:3:4", "1::3", "3:2:1", "1:1:2", "a", ""] {
        assert_eq!(parse(bad), (1, 2, 3), "{bad}");
    }
    assert_eq!(parse("5"), (5, 5, 5));

    let dhcp6 = NetworkConfigSource::Dhcp6 as i32;
    config_parse_dhcp_or_ra_route_table(&context("DHCPv6", "RouteTable", dhcp6, "local"), &mut n)
        .unwrap();
    assert_eq!(
        (
            n.dhcp6_route_table,
            n.dhcp6_route_table_set,
            n.dhcp_route_table_set
        ),
        (255, true, false)
    );
}

#[test]
fn classes_and_request_options() {
    let mut classes = vec![b"old".to_vec()];
    let long = format!(r#"foo "b a\tr" {} "" x"#, "y".repeat(256));
    config_parse_dhcp4_user_class(&context("DHCPv4", "UserClass", 0, &long), &mut classes).unwrap();
    assert_eq!(
        classes,
        [&b"old"[..], b"foo", b"b a\tr", b"x"].map(<[u8]>::to_vec)
    );
    config_parse_dhcp4_user_class(&context("DHCPv4", "UserClass", 0, r"\xff"), &mut classes)
        .unwrap();
    assert_eq!(classes.pop().unwrap(), [0xff]);
    config_parse_dhcp4_user_class(&context("DHCPv4", "UserClass", 0, ""), &mut classes).unwrap();
    assert!(classes.is_empty());

    let mut n = network();
    let options = "1 0 254 255 foo 1";
    config_parse_dhcp_request_options(
        &context("DHCPv4", "RequestOptions", AF_INET, options),
        &mut n,
    )
    .unwrap();
    assert!(n.dhcp_request_options.iter().eq(&[1, 254]));
    assert!(n.dhcp6_request_options.is_empty());
}

#[test]
fn options() {
    let mut options = Tlv::new(libsystemd_network::tlv_util::TlvFlags::DHCP4);
    let mut parse = |ltype, rvalue: &str| {
        config_parse_dhcp_option_tlv(
            &context("DHCPv4", "SendOption", ltype, rvalue),
            &mut options,
        )
        .unwrap();
        options
            .iter()
            .map(|(tag, data)| (tag, data.concat()))
            .collect::<Vec<_>>()
    };
    assert_eq!(parse(0, "1:uint8:255"), [(1, vec![255])]);
    assert_eq!(parse(0, "1:uint8:256"), [(1, vec![255])]);
    assert_eq!(parse(0, "2:uint16:0x102").last(), Some(&(2, vec![1, 2])));
    assert_eq!(
        parse(0, "3:uint32:0x1020304").last(),
        Some(&(3, vec![1, 2, 3, 4]))
    );
    assert_eq!(
        parse(0, r"4:string:a:b\x00c").last(),
        Some(&(4, b"a:b\0c".to_vec()))
    );
    assert_eq!(
        parse(0, "5:ipv4address:192.0.2.1").last(),
        Some(&(5, vec![192, 0, 2, 1]))
    );
    let address: Ipv6Addr = "2001:db8::1".parse().unwrap();
    assert_eq!(
        parse(0, "6:ipv6address:2001:db8::1").last(),
        Some(&(6, address.octets().to_vec()))
    );
    for bad in [
        "0:uint8:1",
        "255:uint8:1",
        "7:uint8:",
        "7:uint8",
        "7",
        ":uint8:1",
        "7:ipv4address:::1",
    ] {
        assert_eq!(parse(0, bad).len(), 6, "{bad}");
    }
    let long = format!("7:string:{}", "x".repeat(256));
    assert_eq!(parse(1, &long).len(), 6);
    assert_eq!(parse(0, &long).len(), 7);
    assert!(parse(0, "").is_empty());

    let mut options6 = IndexMap::new();
    let mut parse = |lvalue, rvalue: &str| {
        config_parse_dhcp6_send_option(&context("DHCPv6", lvalue, 0, rvalue), &mut options6)
            .unwrap();
        options6.values().cloned().collect::<Vec<_>>()
    };
    let expected = Dhcp6Option {
        enterprise_identifier: 0,
        option: 65001,
        data: b"hoge".to_vec(),
    };
    assert_eq!(
        parse("SendOption", "65001:string:hoge"),
        std::slice::from_ref(&expected)
    );
    let vendor = Dhcp6Option {
        enterprise_identifier: 11,
        option: 65001,
        data: vec![0, 1],
    };
    assert_eq!(
        parse("SendVendorOption", "11:65001:uint16:1"),
        std::slice::from_ref(&vendor),
        "is replaced"
    );
    for bad in [
        "65535:string:hoge",
        "0:string:hoge",
        "1:string:",
        "x:string:hoge",
    ] {
        assert_eq!(
            parse("SendOption", bad),
            std::slice::from_ref(&vendor),
            "{bad}"
        );
    }
}

#[test]
fn uplink() {
    let mut n = network();
    let mut parse = |section, rvalue| {
        config_parse_uplink(&context(section, "UplinkInterface", 0, rvalue), &mut n).unwrap();
        match section {
            "DHCPServer" => (
                n.dhcp_server_uplink_index,
                n.dhcp_server_uplink_name.clone(),
            ),
            _ => (n.dhcp_pd_uplink_index, n.dhcp_pd_uplink_name.clone()),
        }
    };
    let name = Some("eth0".to_owned());
    assert_eq!(
        parse("DHCPServer", "eth0"),
        (UPLINK_INDEX_AUTO, name.clone())
    );
    assert_eq!(parse("DHCPServer", "a/b"), (UPLINK_INDEX_AUTO, name));
    assert_eq!(parse("DHCPServer", ":none"), (UPLINK_INDEX_NONE, None));
    assert_eq!(parse("DHCPServer", ":self"), (UPLINK_INDEX_NONE, None));
    assert_eq!(parse("DHCPServer", "7"), (7, None));
    assert_eq!(parse("DHCPServer", ":auto"), (UPLINK_INDEX_AUTO, None));
    assert_eq!(
        parse("DHCPPrefixDelegation", ":self"),
        (UPLINK_INDEX_SELF, None)
    );
    assert_eq!(
        parse("DHCPPrefixDelegation", ":none"),
        (UPLINK_INDEX_SELF, None)
    );
    assert_eq!(
        parse("DHCPv6PrefixDelegation", ""),
        (UPLINK_INDEX_AUTO, None)
    );
}

#[test]
fn filters() {
    let set = |l: &[&str]| {
        l.iter()
            .map(|s| sd_basic::in_addr_util::in_addr_prefix_from_string_auto(s).unwrap())
            .collect::<IndexSet<_>>()
    };
    let filtered = |a: &str, prefixlen, allow: &[&str], deny: &[&str]| {
        address_is_filtered(a.parse().unwrap(), prefixlen, &set(allow), &set(deny))
    };
    assert!(!filtered("192.0.2.1", 32, &[], &[]));
    assert!(
        !filtered("192.0.2.1", 32, &["192.0.2.0/24"], &["192.0.2.1/32"]),
        "the deny list is ignored"
    );
    assert!(filtered("192.0.3.1", 32, &["192.0.2.0/24"], &[]));
    assert!(filtered("192.0.2.1", 32, &["::/0"], &[]));
    assert!(filtered("2001:db8::", 32, &["2001:db8::/64"], &[]));
    assert!(filtered("192.0.2.1", 32, &[], &["192.0.2.0/24"]));
    assert!(!filtered("192.0.3.1", 32, &[], &["192.0.2.0/24", "::/0"]));
    assert!(filtered("2001:db8::", 32, &[], &["2001:db8:1::/64"]));
}

/// The invalid value of upstream's enum is not negative, so the check for it does nothing.
#[test]
fn unknown_data_types_are_errors() {
    let c = |lvalue, rvalue| context("DHCPv4", lvalue, 0, rvalue);
    let mut data = b"foo".to_vec();
    assert_eq!(
        config_parse_dhcp_option(&c("CircuitId", "foo:1"), &mut data),
        Err(Errno::EINVAL)
    );
    assert_eq!(data, b"foo");
    let mut options = Tlv::new(libsystemd_network::tlv_util::TlvFlags::DHCP4);
    assert_eq!(
        config_parse_dhcp_option_tlv(&c("SendOption", "7:foo:1"), &mut options),
        Err(Errno::EINVAL)
    );
    let mut options6 = IndexMap::new();
    for (lvalue, rvalue) in [("SendOption", "7:foo:1"), ("SendVendorOption", "9:7:foo:1")] {
        let r = config_parse_dhcp6_send_option(&c(lvalue, rvalue), &mut options6);
        assert_eq!(r, Err(Errno::EINVAL), "{rvalue}");
    }
    assert!(options.is_empty() && options6.is_empty());
}
