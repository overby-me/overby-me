use std::collections::HashSet;

use sd_basic::conf_parser::{SyntaxMessage, set_log_syntax_callback};
use sd_basic::tmpfile_util::mkdtemp_malloc;

use super::*;
use crate::networkd_manager::manager_new;

#[path = "network_tables.rs"]
mod tables;
#[path = "test_network.rs"]
mod test_network;

fn context<'a>(lvalue: &'a str, rvalue: &'a str) -> ParseContext<'a> {
    ParseContext {
        unit: Some("network"),
        filename: "filename",
        line: 1,
        section: Some("section"),
        section_line: 1,
        lvalue,
        ltype: 0,
        rvalue,
    }
}

/// What the parsers say while `f` runs.
fn messages<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
    let list = Rc::new(RefCell::new(Vec::new()));
    let copy = Rc::clone(&list);
    let callback = move |m: &SyntaxMessage<'_>| {
        if m.level < LOG_DEBUG {
            copy.borrow_mut().push(m.message.to_string());
        }
    };
    set_log_syntax_callback(Some(Box::new(callback)));
    let r = f();
    set_log_syntax_callback(None);
    (r, list.take())
}

/// Loads a file with these contents, as foobar.network.
fn load_with(m: &mut Manager, text: &[u8]) -> Result<Option<Network>> {
    let dir = mkdtemp_malloc(None).unwrap();
    let path = format!("{dir}/foobar.network");
    std::fs::write(&path, text).unwrap();
    let r = network_load_one(m, &path);
    std::fs::remove_dir_all(&dir).unwrap();
    r
}

fn load(text: &str) -> Network {
    load_with(
        &mut manager_new(true).unwrap(),
        format!("[Match]\nName=foo\n{text}").as_bytes(),
    )
    .unwrap()
    .unwrap()
}

#[test]
fn stacked_netdev() {
    let mut names = IndexMap::new();
    let mut parse = |rvalue, kind| {
        config_parse_stacked_netdev(&context("VLAN", rvalue), &mut names, Some(kind)).unwrap()
    };
    parse("foo bar baz invalid:name", NetDevKind::Vlan);
    parse("aaa 321 foo bbb", NetDevKind::Vxlan);
    let expected = [
        ("foo", NetDevKind::Vlan),
        ("bar", NetDevKind::Vlan),
        ("baz", NetDevKind::Vlan),
        ("aaa", NetDevKind::Vxlan),
        ("bbb", NetDevKind::Vxlan),
    ];
    assert_eq!(
        names,
        expected
            .map(|(name, kind)| (name.to_string(), Some(kind)))
            .into()
    );

    config_parse_stacked_netdev(&context("VXLAN", ""), &mut names, Some(NetDevKind::Vxlan))
        .unwrap();
    assert!(names.is_empty());
}

#[test]
fn files_that_are_not_used() {
    let mut m = manager_new(true).unwrap();
    assert!(
        load_with(&mut m, b"").unwrap().is_none(),
        "an empty file masks others"
    );
    assert_eq!(
        load_with(&mut m, b"[Network]\nDHCP=yes\n").err(),
        Some(Errno::EINVAL),
        "without [Match]"
    );
    assert_eq!(
        load_with(&mut m, b"[Match]\nArchitecture=vax\n").err(),
        Some(Errno::EINVAL),
        "conditions are enough, but must apply"
    );
    assert!(
        load_with(&mut m, b"[Match]\nArchitecture=!vax\n")
            .unwrap()
            .is_some()
    );
    assert_eq!(
        load_with(&mut m, b"[Match\nName=foo\n").err(),
        Some(Errno::EBADMSG)
    );
}

/// Mistakes of upstream that we share: elsewhere only the setting is ignored.
#[test]
fn settings_that_end_the_whole_file() {
    let mut m = manager_new(true).unwrap();
    let mut load = |section: &str, setting: &str| {
        let text = format!("[Match]\nName=foo\n[{section}]\n{setting}\n");
        load_with(&mut m, text.as_bytes()).map(|network| network.is_some())
    };
    for (section, setting) in [
        ("DHCPv4", "SendOption=1"),
        ("DHCPv4", "SendVendorOption=1"),
        ("DHCPv6", "SendOption=1"),
        ("DHCPv6", "SendVendorOption=2:1"),
        ("DHCPServer", "SendOption=1"),
        ("DHCPServer", "SendVendorOption=1"),
        ("DHCPRelay", "ExtraOption=1"),
    ] {
        assert_eq!(
            load(section, &format!("{setting}:string:x")),
            Ok(true),
            "{setting}"
        );
        assert_eq!(
            load(section, &format!("{setting}:foo:x")),
            Err(Errno::EINVAL),
            "{setting}"
        );
        assert_eq!(
            load(section, &format!("{setting}:uint8:x")),
            Ok(true),
            "{setting}"
        );
    }
    for (section, setting) in [
        ("DHCPRelay", "CircuitId"),
        ("DHCPRelay", "VirtualSubnetSelection"),
        ("DHCPServer", "RelayAgentCircuitId"),
        ("DHCPServer", "RelayAgentRemoteId"),
    ] {
        assert_eq!(
            load(section, &format!("{setting}=string:x")),
            Ok(true),
            "{setting}"
        );
        assert_eq!(
            load(section, &format!("{setting}=foo:x")),
            Err(Errno::EINVAL),
            "{setting}"
        );
    }
    for section in ["IPv6SendRA", "IPv6PrefixDelegation"] {
        assert_eq!(load(section, "Domains=a.test b.test"), Ok(true));
        assert_eq!(
            load(section, "Domains=a.test\nDomains=a.test"),
            Err(Errno::ENOMEM)
        );
    }
}

#[test]
fn required_for_online() {
    let get = |s: &str| {
        let n = load(&format!(
            "[Link]\nRequiredForOnline=no\nRequiredForOnline={s}\n"
        ));
        let range = n
            .required_operstate_for_online
            .map(|r| (r.min.as_str(), r.max.as_str()));
        (n.required_for_online, range)
    };
    let default = Some(("degraded", "routable"));
    assert_eq!(get(""), (Some(true), None));
    assert_eq!(get("yes"), (Some(true), default));
    assert_eq!(get("foo"), (Some(false), default), "ignored");
    assert_eq!(get("carrier"), (Some(true), Some(("carrier", "routable"))));
    assert_eq!(
        get("carrier:degraded"),
        (Some(true), Some(("carrier", "degraded")))
    );
}

#[test]
fn activation_policy_and_what_depends_on_it() {
    let get = |s: &str| {
        let n = load(&format!("[Link]\n{s}\n"));
        (
            n.activation_policy.unwrap().as_str(),
            n.required_for_online,
            n.ignore_carrier_loss_usec,
        )
    };
    assert_eq!(get(""), ("up", Some(true), 0));
    assert_eq!(get("[Network]\nBindCarrier=bar"), ("bound", Some(true), 0));
    assert_eq!(
        get("ActivationPolicy=manual\n[Network]\nBindCarrier=bar"),
        ("bound", Some(true), 0)
    );
    assert_eq!(
        get("ActivationPolicy=bound"),
        ("up", Some(true), 0),
        "needs BindCarrier="
    );
    assert_eq!(
        get("ActivationPolicy=always-up"),
        ("always-up", Some(true), USEC_INFINITY)
    );
    assert_eq!(
        get("ActivationPolicy=always-up\n[Network]\nIgnoreCarrierLoss=3s"),
        ("always-up", Some(true), USEC_INFINITY)
    );
    assert_eq!(get("ActivationPolicy=manual"), ("manual", Some(false), 0));
    assert_eq!(
        get("ActivationPolicy=down\nRequiredForOnline=yes"),
        ("down", Some(true), 0)
    );
    assert_eq!(
        get("ActivationPolicy=always-down\nRequiredForOnline=yes"),
        ("always-down", Some(false), 0)
    );
    assert_eq!(
        get("[Network]\nConfigureWithoutCarrier=yes"),
        ("up", Some(true), USEC_INFINITY)
    );
    assert_eq!(
        get("[Network]\nConfigureWithoutCarrier=yes\nIgnoreCarrierLoss=5s"),
        ("up", Some(true), 5_000_000)
    );
    assert_eq!(
        get("[Network]\nIgnoreCarrierLoss=yes"),
        ("up", Some(true), USEC_INFINITY)
    );
}

#[test]
fn keep_configuration() {
    let get = |s: &str| load(&format!("[Network]\nKeepConfiguration={s}\n")).keep_configuration;
    assert_eq!(get(""), KeepConfiguration::NO);
    assert_eq!(get("no"), KeepConfiguration::NO);
    assert_eq!(get("true"), KeepConfiguration::YES);
    assert_eq!(get("static"), KeepConfiguration::STATIC);
    assert_eq!(get("dhcp"), KeepConfiguration::DYNAMIC);
    assert_eq!(get("dynamic"), KeepConfiguration::DYNAMIC);
    assert_eq!(get("dhcp-on-stop"), KeepConfiguration::DYNAMIC_ON_STOP);
    assert_eq!(get("foo"), KeepConfiguration::NO);

    let mut m = manager_new(true).unwrap();
    m.keep_configuration = Some(KeepConfiguration::YES);
    let mut get = |s: &str| {
        let text = format!("[Match]\nName=foo\n[Network]\nKeepConfiguration=static\n{s}\n");
        load_with(&mut m, text.as_bytes())
            .unwrap()
            .unwrap()
            .keep_configuration
    };
    assert_eq!(get(""), KeepConfiguration::STATIC);
    assert_eq!(
        get("KeepConfiguration="),
        KeepConfiguration::YES,
        "the default of the manager"
    );

    let get = |s: &str| load(&format!("[DHCP]\n{s}\n")).keep_configuration;
    assert_eq!(get("CriticalConnection=yes"), KeepConfiguration::YES);
    assert_eq!(get("CriticalConnection=no"), KeepConfiguration::NO);
    assert_eq!(
        get("CriticalConnection=yes\n[Network]\nKeepConfiguration=static"),
        KeepConfiguration::STATIC
    );
}

#[test]
fn link_settings() {
    let n = load(
        "[Link]\nMACAddress=00:01:02:aa:bb:cc\nMTUBytes=9K\nGroup=2147483647\nARP=no\nMulticast=\nAllMulticast=yes\nUnmanaged=true\n\
         RequiredFamilyForOnline=ipv6\n",
    );
    assert_eq!(n.hw_addr.unwrap().bytes(), [0, 1, 2, 0xaa, 0xbb, 0xcc]);
    assert_eq!((n.mtu, n.group), (9216, Some(i32::MAX as u32)));
    assert_eq!(
        (n.arp, n.multicast, n.allmulticast, n.promiscuous),
        (Some(false), None, Some(true), None)
    );
    assert!(n.unmanaged);
    assert_eq!(n.required_family_for_online, Some(AddressFamily::IPV6));

    let (n, messages) = messages(|| {
        load("[Link]\nGroup=3\nGroup=-1\nGroup=2147483648\nRequiredFamilyForOnline=no\nFoo=bar\n")
    });
    assert_eq!(n.group, Some(3));
    assert_eq!(n.required_family_for_online, Some(AddressFamily::NO));
    assert_eq!(
        messages,
        [
            "Value of Group= must be in the range 0…2147483647, ignoring assignment: -1",
            "Failed to parse Group=, ignoring assignment: 2147483648",
            "Failed to parse RequiredFamilyForOnline=no, ignoring: Invalid argument",
            "Unknown key 'Foo' in section [Link], ignoring.",
        ]
    );
}

#[test]
fn netdevs_that_do_not_exist() {
    let n = load("[Network]\nBridge=br0\nVLAN=v1 v2\nTunnel=t1\n");
    assert!(n.bridge.is_none() && n.bridge_name.is_none());
    assert!(n.stacked_netdevs.is_empty() && n.stacked_netdev_names.is_empty());
    assert_eq!(n.link_local, Some(AddressFamily::IPV6));
    assert_eq!(
        load("[Network]\nKeepMaster=yes\n").link_local,
        Some(AddressFamily::NO)
    );
}

#[test]
fn subnet_ids_of_the_networks() {
    let mut m = manager_new(true).unwrap();
    for (name, unmanaged, dhcp_pd, subnet_id) in [
        ("a", false, Some(true), Some(1)),
        ("b", false, Some(false), Some(2)),
        ("c", true, Some(true), Some(3)),
        ("d", false, None, Some(4)),
        ("e", false, Some(true), None),
    ] {
        let mut n = network_new(&m, name, name);
        (n.unmanaged, n.dhcp_pd, n.dhcp_pd_subnet_id) = (unmanaged, dhcp_pd, subnet_id);
        m.networks.insert(name.into(), Rc::new(n));
    }
    manager_build_dhcp_pd_subnet_ids(&mut m).unwrap();
    assert_eq!(m.dhcp_pd_subnet_ids, HashSet::from([1, 4]));
}

/// `NETWORK_GPERF_DIR=.../src/network cargo test -- --ignored gperf`: every setting of upstream's tables is known.
#[test]
#[ignore]
fn gperf_tables_are_complete() {
    let dir = std::env::var("NETWORK_GPERF_DIR").unwrap();
    let keys = |file: &str| -> Vec<String> {
        let text = std::fs::read_to_string(format!("{dir}/{file}")).unwrap();
        let (_, entries) = text.split_once("\n%%\n").unwrap();
        let entries = entries.lines().filter(|l| !l.starts_with("/*"));
        entries
            .map(|l| l.split(',').next().unwrap().to_string())
            .collect()
    };
    let networks = keys("networkd-network-gperf.gperf");
    assert!(networks.len() > 500);
    let missing: Vec<_> = networks
        .iter()
        .filter(|k| network_network_gperf_lookup(k).is_none())
        .collect();
    assert!(missing.is_empty(), "{missing:#?}");
}

/// `FUZZ_CORPUS=.../test/fuzz cargo test -- --ignored fuzz`: also with damaged copies of the files.
#[test]
#[ignore]
fn fuzz_network_parser() {
    let mut seed = 1u32;
    let mut random = move |n: usize| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 8) as usize % n.max(1)
    };
    let dir = std::env::var("FUZZ_CORPUS").unwrap();
    let mut m = manager_new(true).unwrap();
    let mut n = 0;
    for entry in std::fs::read_dir(format!("{dir}/fuzz-network-parser")).unwrap() {
        let path = entry.unwrap().path();
        let text = std::fs::read(&path).unwrap();
        println!("{}", path.display());
        let _ = load_with(&mut m, &text);
        let lines: Vec<&[u8]> = text.split(|b| *b == b'\n').collect();
        for _ in 0..50 {
            // What belongs to one section or setting ends up in another one.
            let mut lines = lines.clone();
            for _ in 0..=random(5) {
                let (a, b) = (random(lines.len()), random(lines.len()));
                lines.swap(a, b);
            }
            let mut text = lines.join(&b'\n');
            for _ in 0..random(4) {
                let i = random(text.len());
                if let Some(b) = text.get_mut(i) {
                    *b = [b'0', b'-', b'/', b'=', b' ', b':', 0xff, random(256) as u8][random(8)];
                }
            }
            let _ = load_with(&mut m, &text);
        }
        n += 1;
    }
    assert!(n > 70);
}

/// Logs what there is to say about the configuration of this machine, to compare it with what upstream logs. Another directory can be
/// mounted at /run/systemd/network: `SYSTEMD_LOG_LEVEL=debug cargo test -- --ignored --nocapture load_config`
#[test]
#[ignore]
fn load_config() {
    sd_basic::log::log_setup();
    let mut m = manager_new(true).unwrap();
    crate::networkd_manager::manager_load_config(&mut m).unwrap();
}
