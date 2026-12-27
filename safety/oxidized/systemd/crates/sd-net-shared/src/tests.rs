//! The vectors are from test-net-naming-scheme.c, test-arphrd-util.c, test-network-tables.c and test-networkd-conf.c,
//! or are what upstream's functions return.

use sd_basic::Errno;
use sd_basic::condition::ConditionType;
use sd_basic::conf_parser::ParseContext;
use sd_basic::ether_addr_util::HwAddrData;
use sd_basic::socket_util::IfnameValidFlags;
use sd_netlink::netlink_types_rtnl::RTM_SETLINK;
use sd_netlink::{Message, Netlink};

use crate::arphrd_util::*;
use crate::ethtool_util::*;
use crate::net_condition::*;
use crate::netif_naming_scheme::*;
use crate::netif_sriov::*;
use crate::netif_util::*;
use crate::wifi_util::*;

fn context<'a>(lvalue: &'a str, rvalue: &'a str) -> ParseContext<'a> {
    ParseContext {
        unit: None,
        filename: "filename",
        line: 1,
        section: Some("section"),
        section_line: 1,
        lvalue,
        ltype: 0,
        rvalue,
    }
}

#[test]
fn default_net_naming_scheme() {
    let n = naming_scheme_from_name(DEFAULT_NET_NAMING_SCHEME).unwrap();
    assert!(std::ptr::eq(naming_scheme_from_name(n.name).unwrap(), n));
}

#[test]
fn naming_scheme_conversions() {
    assert_eq!(naming_scheme_from_name("latest").unwrap().name, "v261");
    let n = naming_scheme_from_name("v238").unwrap();
    assert_eq!((n.name, n.flags), ("v238", NamingSchemeFlags::empty()));
    assert_eq!(naming_scheme_from_name("v242"), None);
    assert_eq!(naming_scheme_from_name(""), None);
}

/// Every scheme adds to the one before, except for the flag that turned out to not work.
#[test]
fn naming_schemes_grow() {
    use NamingSchemeFlags as F;
    let has = |name, flags| naming_scheme_from_name(name).unwrap().flags.contains(flags);
    assert!(!has("v250", F::BRIDGE_MULTIFUNCTION_SLOT));
    assert!(has("v254", F::BRIDGE_MULTIFUNCTION_SLOT));
    assert!(!has("v255", F::BRIDGE_MULTIFUNCTION_SLOT));
    assert_eq!(
        naming_scheme_from_name("v261").unwrap().flags,
        F::from_bits_retain((1 << 24) - 1) - F::BRIDGE_MULTIFUNCTION_SLOT
    );
}

#[test]
fn name_policies() {
    for p in NamePolicy::ALL {
        assert_eq!(NamePolicy::from_string(p.as_str()), Some(*p));
    }
    assert_eq!(
        alternative_names_policy_from_string("mac"),
        Some(NamePolicy::Mac)
    );
    assert_eq!(alternative_names_policy_from_string("kernel"), None);
    assert_eq!(alternative_names_policy_from_string("keep"), None);
}

#[test]
fn arphrd() {
    for (i, name) in (0..=u16::MAX).filter_map(|i| Some((i, arphrd_to_name(i)?))) {
        assert_eq!(arphrd_from_name(name), Some(i));
    }
    assert_eq!(arphrd_to_name(libc::ARPHRD_VOID), Some("VOID"));
    assert_eq!(arphrd_from_name("huddlduddl"), None);
    assert_eq!(arphrd_from_name(""), None);
    assert_eq!(arphrd_from_name("HDLC"), arphrd_from_name("CISCO"));
}

#[test]
fn tables() {
    assert_eq!([Duplex::Half as u8, Duplex::Full as u8], [0, 1]);
    assert_eq!(NetDevPort::from_string("fibre"), Some(NetDevPort::Fibre));
    assert_eq!(NetDevPort::Fibre as u8, 3);
    assert_eq!(Mdi::Auto as u8, 3);
    for i in 0..128 {
        if let Some(name) = ethtool_link_mode_bit_to_string(i) {
            assert_eq!(ethtool_link_mode_bit_from_string(name), Some(i));
        }
    }
    assert_eq!(
        ethtool_link_mode_bit_from_string("autonegotiation"),
        Some(6)
    );
    assert_eq!(ethtool_link_mode_bit_from_string("autoneg"), None);
    assert_eq!(Nl80211Iftype::Pd as u8, 14);
}

#[test]
fn wol_options() {
    assert_eq!(wol_options_to_string(0), "off");
    assert_eq!(wol_options_to_string(0b101), "phy,multicast");

    let mut opts = None;
    let mut parse = |s| {
        config_parse_wol(&context("WakeOnLan", s), &mut opts).unwrap();
        opts
    };
    assert_eq!(
        parse("magic nonsense secureon"),
        Some(1 << 5 | WAKE_MAGICSECURE)
    );
    assert_eq!(parse("phy"), Some(1 | 1 << 5 | WAKE_MAGICSECURE));
    assert_eq!(parse("off"), Some(0));
    assert_eq!(parse(""), None);
}

#[test]
fn ethtool_settings() {
    let mut advertise = [0; N_ADVERTISE];
    config_parse_advertise(
        &context("Advertise", "10baset-half 1600000basedr8-2-full bogus"),
        &mut advertise,
    )
    .unwrap();
    assert_eq!(advertise, [1, 0, 0, 1 << 28]);
    config_parse_advertise(&context("Advertise", ""), &mut advertise).unwrap();
    assert_eq!(advertise, [0; N_ADVERTISE]);

    let mut mdi = Mdi::Invalid;
    for (s, expected) in [
        ("straight", Mdi::Mdi),
        ("nonsense", Mdi::Mdi),
        ("crossover", Mdi::MdiX),
        ("auto", Mdi::Auto),
        ("", Mdi::Invalid),
    ] {
        config_parse_mdi(&context("MDI", s), &mut mdi).unwrap();
        assert_eq!(mdi, expected, "{s}");
    }

    let mut n = None;
    for (s, expected) in [
        ("max", Some(0)),
        ("0", Some(0)),
        ("7", Some(7)),
        ("-1", Some(7)),
        ("", None),
    ] {
        config_parse_ring_buffer_or_channel(&context("RxChannels", s), &mut n).unwrap();
        assert_eq!(n, expected, "{s}");
    }

    for (lvalue, s, expected) in [
        ("RxCoalesceSec", "1ms", Some(1000)),
        ("RxCoalesceSec", "2h", Some(1000)),
        ("RxCoalesceSec", "0", Some(0)),
        ("StatisticsBlockCoalesceSec", "0", Some(0)),
        ("StatisticsBlockCoalesceSec", "1us", Some(1)),
        ("StatisticsBlockCoalesceSec", "", None),
    ] {
        config_parse_coalesce_sec(&context(lvalue, s), &mut n).unwrap();
        assert_eq!(n, expected, "{s}");
    }
}

#[test]
fn without_settings_there_is_no_ioctl() {
    let fd = &mut None;
    assert_eq!(ethtool_set_wol(fd, "foo", None, None), Ok(()));
    assert_eq!(
        ethtool_set_features(fd, "foo", &[None; NetDevFeature::COUNT]),
        Ok(())
    );
    assert_eq!(
        ethtool_set_channels(fd, "foo", &NetdevChannels::default()),
        Ok(())
    );
    assert_eq!(
        ethtool_set_nic_buffer_size(fd, "foo", &NetdevRingParam::default()),
        Ok(())
    );
    assert_eq!(
        ethtool_set_flow_control(fd, "foo", None, None, None),
        Ok(())
    );
    assert_eq!(
        ethtool_set_nic_coalesce_settings(fd, "foo", &NetdevCoalesceParam::default()),
        Ok(())
    );
    assert_eq!(
        ethtool_set_eee_settings(fd, "foo", None, None, None, 0),
        Ok(())
    );
    assert_eq!(
        ethtool_set_link_settings(fd, "foo", &LinkSettings::default()),
        Ok(())
    );
    assert!(fd.is_none());

    assert_eq!(ethtool_get_driver(fd, "no-such-if"), Err(Errno::ENODEV));
    assert!(fd.is_some());
}

/// Upstream does not test this. `available` and `never_changed` are the first and last of the kernel's four numbers.
#[test]
fn features_are_set_by_name() {
    let strings: Vec<String> = [
        "tx-checksum-ipv4",
        "rx-gro",
        "tx-checksum-ipv6",
        "tx-checksum-sctp",
        "rx-lro",
    ]
    .map(String::from)
    .into();
    let gfeatures = [0b01111, 0, 0, 0b00100];
    let mut sfeatures = [0, 0];
    let mut set =
        |feature, flag| set_features_bits(&strings, &gfeatures, &mut sfeatures, feature, flag);

    assert_eq!(set(NetDevFeature::IpCsum, false), Ok(()));
    assert_eq!(set(NetDevFeature::Gro, true), Ok(()));
    assert_eq!(set(NetDevFeature::Ipv6Csum, true), Err(Errno::EOPNOTSUPP));
    assert_eq!(set(NetDevFeature::Lro, true), Err(Errno::EOPNOTSUPP));
    assert_eq!(set(NetDevFeature::Tso, true), Err(Errno::ENODATA));
    // This does not overrule the first one.
    assert_eq!(set(NetDevFeature::Txcsum, true), Ok(()));
    assert_eq!(sfeatures, [0b01011, 0b01010]);
}

#[test]
fn shorten_ifname() {
    for (name, expected) in [
        ("", None),
        ("123456789012345", None),
        ("1234567890123456", Some("123456789012tUe")),
        ("ve-averyverylongcontainername", Some("ve-averyverDxYq")),
        ("vb-x-1234567890123456789", Some("vb-x-123456mfTg")),
    ] {
        assert_eq!(
            net_shorten_ifname(name, false).as_deref(),
            expected,
            "{name}"
        );
    }
}

#[test]
fn verify_hardware_address() {
    let ib = HwAddrData::new(&[9; 20]).unwrap();
    let verify = |iftype, is_static, bytes: &[u8]| {
        let mut a = HwAddrData::new(bytes).unwrap();
        net_verify_hardware_address("foo", is_static, iftype, &ib, &mut a)
            .map(|()| a.bytes().to_vec())
    };
    const E: u16 = libc::ARPHRD_ETHER;
    const I: u16 = libc::ARPHRD_INFINIBAND;
    assert_eq!(verify(E, true, &[]), Ok(vec![]));
    assert_eq!(verify(E, true, &[2; 5]), Err(Errno::EINVAL));
    assert_eq!(verify(E, true, &[0; 6]), Err(Errno::EINVAL));
    assert_eq!(verify(E, true, &[0xff; 6]), Err(Errno::EINVAL));
    assert_eq!(
        verify(E, true, &[5, 1, 1, 1, 1, 1]),
        Ok(vec![4, 1, 1, 1, 1, 1])
    );
    assert_eq!(
        verify(E, false, &[5, 1, 1, 1, 1, 1]),
        Ok(vec![6, 1, 1, 1, 1, 1])
    );
    assert_eq!(verify(libc::ARPHRD_PPP, true, &[1; 6]), Err(Errno::EINVAL));
    assert_eq!(verify(I, true, &[0; 20]), Err(Errno::EINVAL));
    assert_eq!(
        verify(I, false, &[7; 20]),
        Ok([[9; 12].as_slice(), &[7; 8]].concat())
    );
}

#[test]
fn match_ifnames() {
    let mut names = Vec::new();
    for s in ["!hoge hogehoge foo", "!baz", "aaa bbb ccc", "a/b"] {
        config_parse_match_ifnames(&context("Name", s), &mut names).unwrap();
    }
    assert_eq!(
        names,
        ["!hoge", "!hogehoge", "!foo", "!baz", "aaa", "bbb", "ccc"]
    );
    config_parse_match_ifnames(&context("Name", ""), &mut names).unwrap();
    assert!(names.is_empty());

    let c = ParseContext {
        ltype: IfnameValidFlags::ALTERNATIVE.bits() as i32,
        ..context("Name", "very-long-interface-name")
    };
    config_parse_match_ifnames(&c, &mut names).unwrap();
    assert_eq!(names, ["very-long-interface-name"]);
}

#[test]
fn match_strv() {
    let mut names = Vec::new();
    for s in [
        "!hoge hogehoge foo",
        "!baz",
        "KEY=val \"KEY2=val with space\" \"KEY3=val with \\\"quotation\\\"\"",
    ] {
        config_parse_match_strv(&context("Name", s), &mut names).unwrap();
    }
    let expected = [
        "!hoge",
        "!hogehoge",
        "!foo",
        "!baz",
        "KEY=val",
        "KEY2=val with space",
        "KEY3=val with \\quotation\\",
    ];
    assert_eq!(names, expected);
}

#[test]
fn match_property() {
    let mut properties = Vec::new();
    config_parse_match_property(
        &context("Property", "!A=1 nonsense \"B=\\x41 b\""),
        &mut properties,
    )
    .unwrap();
    assert_eq!(properties, ["!A=1", "!B=A b"]);
}

#[test]
fn conditions_replace_each_other() {
    let mut list = Vec::new();
    let mut parse = |s, t| {
        config_parse_net_condition(&context("x", s), &mut list, t).unwrap();
        list.iter()
            .map(|c| (c.parameter.clone(), c.negate))
            .collect::<Vec<_>>()
    };
    assert_eq!(parse("a", ConditionType::Host), [("a".into(), false)]);
    assert_eq!(
        parse("!b", ConditionType::Architecture),
        [("b".into(), true), ("a".into(), false)]
    );
    assert_eq!(
        parse("c", ConditionType::Host),
        [("c".into(), false), ("b".into(), true)]
    );
    assert_eq!(parse("", ConditionType::Host), [("b".into(), true)]);
}

#[test]
fn match_config() {
    let strv = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let mac = HwAddrData::new(&[1, 2, 3, 4, 5, 6]).unwrap();
    let altnames = strv(&["wan0"]);
    let target = NetMatchTarget {
        hw_addr: Some(&mac),
        iftype: libc::ARPHRD_ETHER,
        ifname: Some("eth0"),
        alternative_names: &altnames,
        ..Default::default()
    };
    let matches = |m: NetMatch| net_match_config(&m, &target);

    assert!(net_match_is_empty(&NetMatch::default()));
    assert!(matches(NetMatch::default()));
    for (patterns, expected) in [
        (&["eth*"][..], true),
        (&["wan*"], true),
        (&["foo", "eth0"], true),
        (&["foo"], false),
        (&["!foo"], true),
        // The alternative name still matches.
        (&["!eth0"], true),
        (&["!eth0", "!wan0"], false),
        (&["*", "!eth0", "!wan0"], false),
    ] {
        let m = NetMatch {
            ifname: strv(patterns),
            ..Default::default()
        };
        assert!(!net_match_is_empty(&m));
        assert_eq!(matches(m), expected, "{patterns:?}");
    }
    assert!(matches(NetMatch {
        iftype: strv(&["ether"]),
        ..Default::default()
    }));
    assert!(!matches(NetMatch {
        iftype: strv(&["wlan"]),
        ..Default::default()
    }));
    assert!(!matches(NetMatch {
        driver: strv(&["*"]),
        ..Default::default()
    }));
    assert!(matches(NetMatch {
        driver: strv(&["!foo"]),
        ..Default::default()
    }));
    assert!(matches(NetMatch {
        hw_addr: [mac.clone()].into(),
        ..Default::default()
    }));
    assert!(!matches(NetMatch {
        permanent_hw_addr: [mac.clone()].into(),
        ..Default::default()
    }));
    assert!(!matches(NetMatch {
        property: strv(&["A=1"]),
        ..Default::default()
    }));
    assert!(matches(NetMatch {
        property: strv(&["!A=1"]),
        ..Default::default()
    }));
}

type SrIovParser = fn(&ParseContext<'_>, &mut SrIovBySection) -> sd_basic::Result<bool>;

fn parse_sr_iov(assignments: &[(u32, &str, &str)]) -> SrIovBySection {
    let mut sections = SrIovBySection::new();
    for (section_line, lvalue, rvalue) in assignments {
        let parse: SrIovParser = match *lvalue {
            "VirtualFunction" | "VLANId" | "QualityOfService" => config_parse_sr_iov_uint32,
            "VLANProtocol" => config_parse_sr_iov_vlan_proto,
            "LinkState" => config_parse_sr_iov_link_state,
            "MACAddress" => config_parse_sr_iov_mac,
            _ => config_parse_sr_iov_boolean,
        };
        parse(
            &ParseContext {
                section_line: *section_line,
                ..context(lvalue, rvalue)
            },
            &mut sections,
        )
        .unwrap();
    }
    sections
}

#[test]
fn sr_iov_sections() {
    let sections = [
        (1, "VirtualFunction", "0"),
        // No function.
        (5, "VLANId", "5"),
        // Something invalid drops the whole section.
        (10, "VirtualFunction", "1"),
        (10, "Trust", "nonsense"),
        (10, "Trust", "yes"),
        (20, "VirtualFunction", "2"),
        // The later one wins.
        (30, "VirtualFunction", "0"),
        (40, "VirtualFunction", "7"),
    ];
    let lines = |num_vfs| {
        let mut s = parse_sr_iov(&sections);
        sr_iov_drop_invalid_sections(num_vfs, &mut s);
        s.keys().map(|s| s.line).collect::<Vec<_>>()
    };
    assert_eq!(lines(None), [20, 30, 40]);
    assert_eq!(lines(Some(7)), [20, 30]);
    assert_eq!(lines(Some(0)), [0; 0]);

    for (lvalue, rvalue) in [
        ("VLANId", "0"),
        ("VLANId", "4096"),
        ("VirtualFunction", "2147483647"),
        ("VLANProtocol", "802.1q"),
        ("LinkState", "maybe"),
        ("MACAddress", "1:2"),
    ] {
        assert!(
            parse_sr_iov(&[(1, lvalue, rvalue)])[0].invalid,
            "{lvalue}={rvalue}"
        );
    }
}

#[test]
fn sr_iov_messages() {
    let s = &parse_sr_iov(&[
        (1, "VirtualFunction", "3"),
        (1, "VLANId", "5"),
        (1, "QualityOfService", "7"),
        (1, "VLANProtocol", "802.1ad"),
        (1, "MACSpoofCheck", "yes"),
        (1, "QueryReceiveSideScaling", "no"),
        (1, "Trust", "yes"),
        (1, "LinkState", "no"),
        (1, "MACAddress", "01:02:03:04:05:06"),
    ])[0];
    let rtnl = Netlink::open().unwrap();
    let attributes = SrIovAttribute::ALL.iter().map(|attr| {
        let mut m = Message::new_link(&rtnl, RTM_SETLINK, 7).unwrap();
        sr_iov_set_netlink_message(s, *attr, &mut m).unwrap();
        m.data()[32..]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    });
    let expected = [
        "300016802c00018028000100030000000102030405060000000000000000000000000000000000000000000000000000",
        "14001680100001800c0004000300000001000000",
        "14001680100001800c0007000300000000000000",
        "14001680100001800c0009000300000001000000",
        "14001680100001800c0005000300000002000000",
        "200016801c00018018000c801400010003000000050000000700000088a80000",
    ];
    assert_eq!(attributes.collect::<Vec<_>>(), expected);

    let mut m = Message::new_link(&rtnl, RTM_SETLINK, 7).unwrap();
    let nothing = SrIov {
        vf: Some(1),
        ..Default::default()
    };
    for attr in SrIovAttribute::ALL {
        assert_eq!(
            sr_iov_set_netlink_message(&nothing, *attr, &mut m),
            Err(Errno::ENODATA)
        );
    }
}

#[test]
fn carrier() {
    let flags = (libc::IFF_LOWER_UP | libc::IFF_RUNNING) as u32;
    assert!(netif_has_carrier(6, 0));
    assert!(!netif_has_carrier(5, flags));
    assert!(netif_has_carrier(0, flags));
    assert!(!netif_has_carrier(0, flags | libc::IFF_DORMANT as u32));
    assert!(!netif_has_carrier(0, libc::IFF_RUNNING as u32));
}
