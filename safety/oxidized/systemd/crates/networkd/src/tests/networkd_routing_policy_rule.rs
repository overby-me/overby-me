use super::*;
use crate::networkd_manager::manager_new;
use crate::test_util::{in_own_network, ip, manager_with_dummy, parse_network, run_until};

/// The rules that are left of a .network file.
fn rules(text: &str) -> Vec<RoutingPolicyRule> {
    let m = manager_new(true).unwrap();
    let mut network = parse_network(&m, text);
    network_drop_invalid_routing_policy_rules(&mut network);
    network
        .rules_by_section
        .values()
        .map(|r| RoutingPolicyRule::clone(r))
        .collect()
}

fn rule(settings: &str) -> Option<RoutingPolicyRule> {
    rules(&format!("[RoutingPolicyRule]\n{settings}\n")).pop()
}

#[test]
fn actions() {
    for (action, name) in FR_ACT_NAMES {
        assert_eq!(fr_act_type_to_string(action.into()), Some(name));
        assert_eq!(fr_act_type_from_string(name), Some(action));
    }
    assert_eq!(
        (fr_act_type_to_string(0), fr_act_type_to_string(4)),
        (None, None)
    );
}

#[test]
fn firewall_marks() {
    for (s, expected) in [
        ("0", Ok((0, 0))),
        ("9999", Ok((9999, u32::MAX))),
        ("7/255", Ok((7, 255))),
        ("0/1", Ok((0, 1))),
        ("0x10/0xff", Ok((16, 255))),
        ("7/", Err(Errno::EINVAL)),
        ("/7", Err(Errno::EINVAL)),
        ("4294967296", Err(Errno::ERANGE)),
    ] {
        assert_eq!(parse_fwmark_fwmask(s), expected, "{s}");
    }
}

#[test]
fn families() {
    let family = |settings: &str| rule(settings).map(|r| r.family);
    assert_eq!(family("Table=1"), Some(AF_INET));
    assert_eq!(family("Family=ipv6"), Some(AF_INET6));
    assert_eq!(family("Family=both"), Some(AF_UNSPEC));
    assert_eq!(family("From=::/0"), Some(AF_INET6));
    assert_eq!(family("To=10.0.0.0/8"), Some(AF_INET));
    // These contradict each other.
    assert_eq!(family("From=10.0.0.0/8\nTo=::/0"), None);
    assert_eq!(family("From=10.0.0.0/8\nFamily=ipv6"), None);
    assert_eq!(family("From=10.0.0.0/8\nFamily=both"), None);
}

#[test]
fn settings() {
    let r = rule("Priority=5\nTable=7\nL3MasterDevice=yes\nUser=100-200\nSourcePort=1123-1150\nDestinationPort=80")
        .unwrap();
    assert_eq!(
        (r.priority_set, r.priority, r.table),
        (true, 5, RT_TABLE_UNSPEC)
    );
    assert_eq!(
        r.uid_range,
        Range {
            start: 100,
            end: 200
        }
    );
    assert_eq!(
        (r.sport, r.dport),
        (
            Range {
                start: 1123,
                end: 1150
            },
            Range { start: 80, end: 80 }
        )
    );
    assert_eq!(
        (r.protocol, r.action, r.suppress_prefixlen),
        (RTPROT_STATIC, FR_ACT_TO_TBL, -1)
    );

    let r =
        rule("GoTo=10\nInvertRule=yes\nSuppressPrefixLength=128\nSuppressInterfaceGroup=1\nIPProtocol=tcp").unwrap();
    assert_eq!(
        (r.action, r.priority_goto.get(), r.flags.get(), r.ipproto),
        (FR_ACT_GOTO, 10, FIB_RULE_INVERT, 6)
    );
    assert_eq!((r.suppress_prefixlen, r.suppress_ifgroup), (128, 1));

    for invalid in [
        "Type=goto",
        "Type=foo",
        "GoTo=0",
        "GoTo=10\nPriority=10",
        "SuppressPrefixLength=129",
        "SuppressPrefixLength=-1",
        "SourcePort=0",
        "FirewallMark=x",
        "Priority=x\nTable=7",
    ] {
        assert!(rule(invalid).is_none(), "{invalid}");
    }
}

/// See <https://github.com/systemd/systemd/issues/35874>.
#[test]
fn equality() {
    let equal = |a: &str, b: &str| rule(a).unwrap() == rule(b).unwrap();
    assert!(equal(
        "To=192.0.2.0/26\nTable=1001",
        "Table=1001\nTo=192.0.2.0/26"
    ));
    assert!(!equal(
        "To=192.0.2.0/26\nTable=1001",
        "To=192.0.2.64/26\nTable=1001"
    ));
    assert!(equal("From=0.0.0.0/0", "Family=ipv4"));
    assert!(!equal("Priority=1", "Priority=2"));
    // Flags and the target do not count, but cannot be changed either.
    let (a, b) = (
        rule("Priority=1").unwrap(),
        rule("Priority=1\nInvertRule=yes").unwrap(),
    );
    assert!(a == b && !routing_policy_rule_can_update(&a, &b));
    let (a, b) = (
        rule("Priority=1\nGoTo=5").unwrap(),
        rule("Priority=1\nGoTo=6").unwrap(),
    );
    assert!(a == b && !routing_policy_rule_can_update(&a, &b));
    // The file may leave these open.
    let (a, b) = (
        rule("Priority=1\nTable=7").unwrap(),
        rule("Family=both\nTable=7").unwrap(),
    );
    assert!(a != b && routing_policy_rule_can_update(&a, &b));
}

/// What we send is understood when it comes back.
#[test]
fn messages() {
    let mut m = manager_new(true).unwrap();
    let nl = Netlink::open().unwrap();
    for settings in [
        "Priority=0",
        "Priority=111\nTypeOfService=0x08\nTable=7\nFrom=192.168.100.18\nIncomingInterface=test1\nOutgoingInterface=test1",
        "Priority=101\nTable=1001\nFrom=2001:db8::/32\nTo=2001:db8:1::/48",
        "Priority=1500\nL3MasterDevice=true\nType=unreachable",
        "Priority=103\nGoTo=111\nTable=300\nInvertRule=yes",
        "Priority=1\nUser=100-200\nSourcePort=1123-1150\nDestinationPort=3224-3290\nIPProtocol=tcp",
        "Priority=2\nFirewallMark=7/255\nSuppressPrefixLength=0\nSuppressInterfaceGroup=5",
    ] {
        let r = RoutingPolicyRule {
            tunnel_id: 0x1234,
            realms: 5,
            ..rule(settings).unwrap()
        };
        let message = |message_type| {
            let mut message =
                Message::new_routing_policy_rule(&nl, message_type, r.family).unwrap();
            routing_policy_rule_set_netlink_message(&r, &mut message).unwrap();
            message.rewind(&nl).unwrap();
            message
        };
        // The kernel always sends FRA_TABLE, we only for larger numbers.
        let mut read = rule_from_message(&message(RTM_NEWRULE)).unwrap();
        if r.table < 256 {
            assert_eq!(read.table, RT_TABLE_MAIN);
            read.table = r.table;
        }
        assert!(read == r, "{settings}");

        if r.table >= 256 {
            assert_eq!(
                manager_rtnl_process_rule(&mut m, &mut message(RTM_NEWRULE)),
                Ok(true)
            );
            let known = m.rules();
            assert!(known.len() == 1 && *known[0] == r && known[0].exists());
            assert_eq!(known[0].flags, r.flags);
            assert_eq!(known[0].priority_goto, r.priority_goto);
            assert_eq!(
                manager_rtnl_process_rule(&mut m, &mut message(RTM_DELRULE)),
                Ok(false)
            );
            assert!(m.rules.is_empty() && !known[0].exists());
        }
    }

    m.manage_foreign_rules = false;
    let mut message = Message::new_routing_policy_rule(&nl, RTM_NEWRULE, AF_INET).unwrap();
    message.append_u8(FRA_PROTOCOL, RTPROT_STATIC).unwrap();
    message.rewind(&nl).unwrap();
    assert_eq!(manager_rtnl_process_rule(&mut m, &mut message), Ok(false));
    assert!(m.rules.is_empty());
}

#[test]
fn priorities() {
    let mut m = manager_new(true).unwrap();
    let acquire = |m: &Manager, settings| {
        let mut r = rule(settings).unwrap();
        routing_policy_rule_acquire_priority(m, &mut r);
        r.priority
    };
    assert_eq!(acquire(&m, "Table=1"), 32765);
    assert_eq!(acquire(&m, "Table=1\nPriority=9"), 9);
    assert_eq!(acquire(&m, "GoTo=20"), 19);
    // One that the kernel has, and one that is only configured, for the other family.
    m.rules.insert(Rc::new(rule("Priority=32765").unwrap()));
    let network = parse_network(&m, "[RoutingPolicyRule]\nPriority=32764\nFamily=both\n");
    m.networks.insert("25-test".into(), Rc::new(network));
    assert_eq!(acquire(&m, "Table=1"), 32763);
    assert_eq!(acquire(&m, "Table=1\nFamily=ipv6"), 32765);
}

/// 25-routing-policy-rule-test1.network of upstream's integration tests, and what these expect of ip(8).
#[test]
fn static_rules() {
    if !in_own_network("networkd_routing_policy_rule::tests::static_rules") {
        return;
    }
    let (mut m, link) = manager_with_dummy("");
    let mut network = parse_network(
        &m,
        "[RoutingPolicyRule]
TypeOfService=0x08
Table=7
From= 192.168.100.18
Priority=111
IncomingInterface=dummy98
OutgoingInterface=dummy98

[RoutingPolicyRule]
IncomingInterface=dummy98
Table=9
Priority=101
Family=both

[RoutingPolicyRule]
Type=table
IncomingInterface=dummy98
From=0.0.0.0/8
Table=10
Priority=102

[RoutingPolicyRule]
Type=goto
IncomingInterface=dummy98
From=10.0.0.0/16
Priority=103
GoTo=111
Table=11

[RoutingPolicyRule]
IncomingInterface=dummy98
FirewallMark=7/255
Priority=201
Table=21

[RoutingPolicyRule]
To=192.0.2.0/26
Table=1001

[RoutingPolicyRule]
To=192.0.2.64/26
Table=1001
",
    );
    network_drop_invalid_routing_policy_rules(&mut network);
    link.network_cell.replace(Some(Rc::new(network)));
    link_request_static_routing_policy_rules(&mut m, &link).unwrap();
    assert_eq!(link.static_routing_policy_rule_messages.get(), 8);
    let l = Rc::clone(&link);
    run_until(&mut m, |m| {
        l.static_routing_policy_rules_configured.get() && m.rules.len() == 8
    });
    assert!(
        m.rules()
            .iter()
            .all(|r| r.source.get() == NetworkConfigSource::Static && r.exists())
    );

    let (ipv4, ipv6) = (ip(&["-4", "rule"]), ip(&["-6", "rule"]));
    println!("{ipv4}{ipv6}");
    for expected in [
        "101:\tfrom all iif dummy98 lookup 9",
        "102:\tfrom 0.0.0.0/8 iif dummy98 lookup 10",
        "103:\tfrom 10.0.0.0/16 iif dummy98 lookup 11 goto 111",
        "201:\tfrom all fwmark 0x7/0xff iif dummy98 lookup 21",
        "to 192.0.2.0/26 lookup 1001",
        "to 192.0.2.64/26 lookup 1001",
    ] {
        assert!(ipv4.contains(expected), "{expected}");
    }
    assert!(
        ipv4.contains("111:\tfrom 192.168.100.18 tos ")
            && ipv4.contains(" iif dummy98 oif dummy98 lookup 7")
    );
    assert!(ipv6.contains("101:\tfrom all iif dummy98 lookup 9"));

    // Nobody wants them anymore.
    link_drop_static_routing_policy_rules(&mut m, &link).unwrap();
    run_until(&mut m, |m| m.rules.is_empty());
    assert!(!ip(&["-4", "rule"]).contains("dummy98"));
}
