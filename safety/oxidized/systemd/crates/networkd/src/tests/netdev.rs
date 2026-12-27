//! The files are only parsed, and the messages only built. Nothing here asks the kernel for anything.

use std::fmt::Debug;
use std::fs;

use sd_basic::tmpfile_util::mkdtemp_malloc;
use sd_netlink::linux::*;
use sd_netlink::netlink_types_genl::*;
use sd_netlink::netlink_types_rtnl::*;
use sd_netlink::netlink_util::rtattr_iter;
use sd_netlink::testing::add_genl_family;

use super::*;
use crate::networkd_link::link_alloc;
use crate::networkd_manager::manager_new;

fn manager() -> Manager {
    manager_new(true).unwrap()
}

/// A manager that messages can be built with.
fn manager_with_netlink() -> Manager {
    let mut m = manager();
    m.rtnl = Some(EventNetlink::new(Netlink::open().unwrap()));
    let genl = Netlink::open_genl().unwrap();
    let families = [
        BATADV_NL_NAME,
        FOU_GENL_NAME,
        L2TP_GENL_NAME,
        MACSEC_GENL_NAME,
        NL80211_GENL_NAME,
        WG_GENL_NAME,
    ];
    for (id, name) in (0x7001..).zip(families) {
        add_genl_family(&genl, name, id);
    }
    m.genl = Some(EventNetlink::new(genl));
    m
}

fn load_with(m: &Manager, text: &str) -> Result<NetDev> {
    let dir = mkdtemp_malloc(None).unwrap();
    let path = format!("{dir}/test.netdev");
    fs::write(&path, text).unwrap();
    let r = netdev_load_one(m, &path, &[]);
    fs::remove_dir_all(dir).unwrap();
    r
}

fn load(text: &str) -> NetDev {
    load_with(&manager(), text).unwrap()
}

fn load_kind(kind: &str, settings: &str) -> NetDev {
    load(&format!("[NetDev]\nName=test99\nKind={kind}\n{settings}"))
}

fn refused(kind: &str, settings: &str) -> Errno {
    load_with(
        &manager(),
        &format!("[NetDev]\nName=test99\nKind={kind}\n{settings}"),
    )
    .err()
    .unwrap()
}

fn link(ifindex: i32) -> Rc<Link> {
    Rc::new(link_alloc(
        ifindex,
        ARPHRD_ETHER,
        "parent",
        None,
        String::new(),
    ))
}

/// The message that makes the netdev, opened where the attributes of its kind are.
fn create_message(m: &Manager, netdev: &NetDev, link: Option<&Rc<Link>>) -> Message {
    let rtnl = m.rtnl().unwrap();
    let mut message = Message::new_link(&rtnl, RTM_NEWLINK, netdev.ifindex.get()).unwrap();
    netdev_create_message(m, netdev, link, &mut message).unwrap();
    message.rewind(&rtnl).unwrap();
    message
}

fn enter_info_data(message: &mut Message, kind: &str) {
    message.enter_container(IFLA_LINKINFO).unwrap();
    assert_eq!(message.read_string(IFLA_INFO_KIND).unwrap(), kind);
    message.enter_container(IFLA_INFO_DATA).unwrap();
}

fn info_data(netdev: &NetDev, link: Option<&Rc<Link>>, kind: &str) -> Message {
    let mut message = create_message(&manager_with_netlink(), netdev, link);
    enter_info_data(&mut message, kind);
    message
}

/// `test_table()`, and that nothing else is understood.
fn test_table<T: Copy + Debug + PartialEq>(
    all: &[T],
    to: fn(T) -> &'static str,
    from: fn(&str) -> Option<T>,
) {
    for v in all {
        assert_eq!(from(to(*v)), Some(*v));
    }
    assert_eq!(from("no such name"), None);
}

macro_rules! test_tables {
    ($($t:ty),* $(,)?) => { $(test_table(<$t>::ALL, <$t>::as_str, <$t>::from_string);)* };
}

#[test]
fn tables() {
    use super::bond_util::*;
    test_tables!(
        BondAdSelect,
        BondArpAllTargets,
        BondArpValidate,
        BondFailOverMac,
        BondLacpRate,
        BondMode,
        BondPrimaryReselect,
        BondXmitHashPolicy,
        tunnel::TunnelMode,
        ipvlan::IpVlanFlags,
        ipvlan::IpVlanMode,
        macvlan::MacVlanMode,
        NetDevKind,
        NetDevLocalAddressType,
    );
}

/// Where the number of the variant is what the kernel gets.
#[test]
fn enums_are_numbered_as_by_the_kernel() {
    use super::batadv::BatadvGatewayModes as Gw;
    use super::bond_util::{BondMode as Mode, BondXmitHashPolicy as Policy};
    use super::bridge::MulticastRouter as Router;
    use super::hsr::HsrProtocol as Hsr;
    use super::ipoib::IpoibMode;
    use super::ipvlan::{IpVlanFlags, IpVlanMode};
    use super::vxlan::VxLanDf;
    for (ours, kernel) in [
        (Mode::BalanceRr as u8, BOND_MODE_ROUNDROBIN),
        (Mode::ActiveBackup as u8, BOND_MODE_ACTIVEBACKUP),
        (Mode::BalanceXor as u8, BOND_MODE_XOR),
        (Mode::Broadcast as u8, BOND_MODE_BROADCAST),
        (Mode::Ieee8023Ad as u8, BOND_MODE_8023AD),
        (Mode::BalanceTlb as u8, BOND_MODE_TLB),
        (Mode::BalanceAlb as u8, BOND_MODE_ALB),
        (Policy::Layer2 as u8, BOND_XMIT_POLICY_LAYER2),
        (Policy::Layer34 as u8, BOND_XMIT_POLICY_LAYER34),
        (Policy::Layer23 as u8, BOND_XMIT_POLICY_LAYER23),
        (Policy::Encap23 as u8, BOND_XMIT_POLICY_ENCAP23),
        (Policy::Encap34 as u8, BOND_XMIT_POLICY_ENCAP34),
        (Gw::Off as u8, BATADV_GW_MODE_OFF),
        (Gw::Client as u8, BATADV_GW_MODE_CLIENT),
        (Gw::Server as u8, BATADV_GW_MODE_SERVER),
        (Router::None as u8, MDB_RTR_TYPE_DISABLED),
        (Router::TemporaryQuery as u8, MDB_RTR_TYPE_TEMP_QUERY),
        (Router::Permanent as u8, MDB_RTR_TYPE_PERM),
        (Router::Temporary as u8, MDB_RTR_TYPE_TEMP),
        (Hsr::Hsr as u8, HSR_PROTOCOL_HSR),
        (Hsr::Prp as u8, HSR_PROTOCOL_PRP),
        (VxLanDf::No as u8, VXLAN_DF_UNSET),
        (VxLanDf::Yes as u8, VXLAN_DF_SET),
        (VxLanDf::Inherit as u8, VXLAN_DF_INHERIT),
    ] {
        assert_eq!(ours, kernel);
    }
    for (ours, kernel) in [
        (IpVlanMode::L2 as u16, IPVLAN_MODE_L2),
        (IpVlanMode::L3 as u16, IPVLAN_MODE_L3),
        (IpVlanMode::L3S as u16, IPVLAN_MODE_L3S),
        (IpVlanFlags::Private as u16, IPVLAN_F_PRIVATE),
        (IpVlanFlags::Vepa as u16, IPVLAN_F_VEPA),
        (IpoibMode::Datagram as u16, IPOIB_MODE_DATAGRAM),
        (IpoibMode::Connected as u16, IPOIB_MODE_CONNECTED),
    ] {
        assert_eq!(ours, kernel);
    }
}

#[test]
fn common_settings() {
    let m = manager();
    assert_eq!(load_with(&m, "").err(), Some(Errno::ENOENT));
    assert_eq!(
        load_with(&m, "[NetDev]\nName=foo\n").err(),
        Some(Errno::EINVAL)
    );
    assert_eq!(
        load_with(&m, "[NetDev]\nKind=dummy\n").err(),
        Some(Errno::EINVAL)
    );
    assert_eq!(
        load_with(&m, "[Match]\nHost=!*\n[NetDev]\nName=foo\nKind=dummy\n").err(),
        Some(Errno::ESTALE)
    );

    // Neither an unknown kind nor another one replaces the first.
    let n = load(
        "[NetDev]\nName=foo\nKind=nonsense\nKind=dummy\nKind=bond\nMTUBytes=1400\nDescription=x y\n",
    );
    assert_eq!(
        (n.kind, &*n.ifname, n.mtu, n.description.as_deref()),
        (NetDevKind::Dummy, "foo", 1400, Some("x y"))
    );
    assert_eq!(n.hw_addr, None);
    assert_eq!(
        load_kind("dummy", "MACAddress=none").hw_addr,
        Some(hw_addr_none())
    );
    let mac = HwAddrData::new(&[0, 0xff, 0xff, 0xff, 0xff, 1]).unwrap();
    assert_eq!(
        load_kind("dummy", "MACAddress=00:ff:ff:ff:ff:01").hw_addr,
        Some(mac)
    );
    assert_eq!(
        load_kind("nlmon", "MACAddress=00:ff:ff:ff:ff:01").hw_addr,
        None
    );
}

#[test]
fn settings_that_are_required() {
    for (kind, settings) in [
        ("bareudp", "[BareUDP]\nEtherType=ipv4\n"),
        ("bareudp", "[BareUDP]\nDestinationPort=1000\n"),
        ("fou", "[FooOverUDP]\nPort=1\n"),
        (
            "fou",
            "[FooOverUDP]\nEncapsulation=GenericUDPEncapsulation\nProtocol=4\n",
        ),
        ("fou", "[FooOverUDP]\nProtocol=4\nPeerPort=4\n"),
        ("fou", "[FooOverUDP]\nProtocol=4\nPeer=::1\n"),
        ("geneve", ""),
        ("hsr", "[HSR]\nPorts=a\n"),
        ("hsr", "[HSR]\nPorts=a b c\n"),
        ("l2tp", ""),
        (
            "l2tp",
            "[L2TP]\nLocal=1.2.3.4\nTunnelId=1\nPeerTunnelId=1\n",
        ),
        ("l2tp", "[L2TP]\nRemote=1.2.3.4\nTunnelId=1\n"),
        ("gre", "[Tunnel]\nLocal=::1\n"),
        ("ip6tnl", "[Tunnel]\nRemote=1.2.3.4\n"),
        ("ipip", "[Tunnel]\nFooOverUDP=yes\n"),
        ("ipip", "[Tunnel]\nLocal=dhcp4\nIndependent=yes\n"),
        (
            "ipip",
            "[Tunnel]\nDiscoverPathMTU=yes\nIgnoreDontFragment=yes\n",
        ),
        ("ipip", "[Tunnel]\nMode=ip6ip\n"),
        ("gre", "[Tunnel]\nMode=any\n"),
        ("veth", ""),
        ("veth", "[Peer]\nName=test99\n"),
        ("vlan", ""),
        ("vlan", "[VLAN]\nId=4095\n"),
        ("vxcan", ""),
        ("vxlan", ""),
        ("vxlan", "[VXLAN]\nVNI=16777216\n"),
        ("vxlan", "[VXLAN]\nVNI=1\nGroup=239.1.1.1\nRemote=1.2.3.4\n"),
        ("vxlan", "[VXLAN]\nVNI=1\nLocal=dhcp4\nIndependent=yes\n"),
        ("wlan", "[WLAN]\nType=station\n"),
        ("wlan", "[WLAN]\nPhysicalDevice=0\n"),
        ("xfrm", ""),
    ] {
        assert_eq!(refused(kind, settings), Errno::EINVAL, "{kind} {settings}");
    }
}

#[test]
fn wireguard_key_from_credentials() {
    // Without a key in the file it has to be passed by the service manager, which is not there.
    assert_eq!(refused("wireguard", ""), Errno::ENXIO);
}

#[test]
fn message_of_a_dummy() {
    let m = manager_with_netlink();
    let n = load_kind("dummy", "MTUBytes=1400\n");
    let mut message = create_message(&m, &n, None);
    assert_eq!(message.read_string(IFLA_IFNAME).unwrap(), "test99");
    assert_eq!(message.read_u32(IFLA_MTU), Ok(1400));
    assert_eq!(message.read_u32(IFLA_LINK), Err(Errno::ENODATA));
    let a = message.read_hw_addr(IFLA_ADDRESS).unwrap();
    assert_eq!(a.bytes().len(), 6);
    // Local, not multicast, and the same every time.
    assert_eq!(a.bytes()[0] & 3, 2);
    assert_eq!(
        create_message(&m, &n, None)
            .read_hw_addr(IFLA_ADDRESS)
            .unwrap(),
        a
    );
    message.enter_container(IFLA_LINKINFO).unwrap();
    assert_eq!(message.read_string(IFLA_INFO_KIND).unwrap(), "dummy");
    assert_eq!(message.read_data(IFLA_INFO_DATA), Err(Errno::ENODATA));

    let message = create_message(&m, &load_kind("dummy", "MACAddress=none\n"), None);
    assert_eq!(message.read_data(IFLA_ADDRESS), Err(Errno::ENODATA));
    // The kind is one that does not generate addresses.
    let message = create_message(&m, &load_kind("vcan", ""), None);
    assert_eq!(message.read_data(IFLA_ADDRESS), Err(Errno::ENODATA));
}

#[test]
fn message_of_a_veth() {
    let n = load_kind(
        "veth",
        "MTUBytes=1492\n[Peer]\nName=peer99\nMACAddress=12:34:56:78:9a:bd\n",
    );
    let message = info_data(&n, None, "veth");
    // Behind a struct ifinfomsg.
    let peer = &message.read_data(VETH_INFO_PEER).unwrap()[16..];
    let attributes: Vec<_> = rtattr_iter(peer).collect();
    assert_eq!(
        attributes,
        [
            (IFLA_IFNAME, b"peer99\0".as_slice()),
            (IFLA_ADDRESS, &[0x12, 0x34, 0x56, 0x78, 0x9a, 0xbd]),
            (IFLA_MTU, &1492u32.to_ne_bytes()),
        ]
    );
}

#[test]
fn message_of_a_vlan() {
    let n = load_kind(
        "vlan",
        "[VLAN]\nId=99\nProtocol=802.1ad\nGVRP=yes\nLooseBinding=no\nEgressQOSMaps=0-1 1-3\nEgressQOSMaps=1-3 x 10-7\n",
    );
    let m = manager_with_netlink();
    let mut message = create_message(&m, &n, Some(&link(17)));
    assert_eq!(message.read_u32(IFLA_LINK), Ok(17));
    // Those of VLANs are inherited.
    assert_eq!(message.read_data(IFLA_ADDRESS), Err(Errno::ENODATA));
    enter_info_data(&mut message, "vlan");
    assert_eq!(message.read_u16(IFLA_VLAN_ID), Ok(99));
    assert_eq!(message.read_data(IFLA_VLAN_PROTOCOL).unwrap(), [0x88, 0xa8]);
    let words = |a: [u32; 2]| a.map(u32::to_ne_bytes).concat();
    let mask = VLAN_FLAG_GVRP | VLAN_FLAG_LOOSE_BINDING;
    assert_eq!(
        message.read_data(IFLA_VLAN_FLAGS).unwrap(),
        words([VLAN_FLAG_GVRP, mask])
    );
    assert_eq!(
        n.vlan().unwrap().egress_qos_maps,
        IndexSet::from([(0, 1), (1, 3), (10, 7)])
    );
    message.enter_container(IFLA_VLAN_EGRESS_QOS).unwrap();
    // Of several attributes the last one is read.
    assert_eq!(
        message.read_data(IFLA_VLAN_QOS_MAPPING).unwrap(),
        words([10, 7])
    );
}

#[test]
fn message_of_a_bond() {
    let n = load_kind(
        "bond",
        "[Bond]\nMode=802.3ad\nTransmitHashPolicy=layer3+4\nMIIMonitorSec=1s\nLACPTransmitRate=fast\nUpDelaySec=2s\n\
         ResendIGMP=4\nMinLinks=1\nAdActorSystemPriority=1218\nAdUserPortKey=811\nAdActorSystem=00:11:22:33:44:55\n\
         ARPIntervalSec=5\nARPIPTargets=10.0.0.1 10.0.0.2 10.0.0.1 ::1\nARPMissedMax=10\nAllSlavesActive=yes\n",
    );
    let mut message = info_data(&n, None, "bond");
    assert_eq!(message.read_u8(IFLA_BOND_MODE), Ok(4));
    assert_eq!(message.read_u8(IFLA_BOND_XMIT_HASH_POLICY), Ok(1));
    assert_eq!(message.read_u8(IFLA_BOND_AD_LACP_RATE), Ok(1));
    assert_eq!(message.read_u32(IFLA_BOND_MIIMON), Ok(1000));
    assert_eq!(message.read_u32(IFLA_BOND_UPDELAY), Ok(2000));
    assert_eq!(message.read_u32(IFLA_BOND_ARP_INTERVAL), Ok(5000));
    assert_eq!(message.read_u32(IFLA_BOND_LP_INTERVAL), Ok(1));
    assert_eq!(message.read_u32(IFLA_BOND_RESEND_IGMP), Ok(4));
    assert_eq!(message.read_u32(IFLA_BOND_MIN_LINKS), Ok(1));
    assert_eq!(message.read_u8(IFLA_BOND_NUM_PEER_NOTIF), Ok(1));
    assert_eq!(message.read_u16(IFLA_BOND_AD_ACTOR_SYS_PRIO), Ok(1218));
    assert_eq!(message.read_u16(IFLA_BOND_AD_USER_PORT_KEY), Ok(811));
    assert_eq!(
        message.read_ether_addr(IFLA_BOND_AD_ACTOR_SYSTEM),
        Ok([0, 0x11, 0x22, 0x33, 0x44, 0x55])
    );
    assert_eq!(message.read_u8(IFLA_BOND_ALL_SLAVES_ACTIVE), Ok(1));
    assert_eq!(message.read_u8(IFLA_BOND_MISSED_MAX), Ok(10));
    // Only of another mode.
    assert_eq!(
        message.read_u32(IFLA_BOND_PACKETS_PER_SLAVE),
        Err(Errno::ENODATA)
    );
    message.enter_container(IFLA_BOND_ARP_IP_TARGET).unwrap();
    assert_eq!(message.read_data(0).unwrap(), [10, 0, 0, 1]);
    assert_eq!(message.read_data(1).unwrap(), [10, 0, 0, 2]);
    assert_eq!(message.max_attribute(), 1);
}

#[test]
fn message_of_a_vxlan() {
    let settings = "[VXLAN]\nVNI=999\nLocal=192.168.23.4\nRemote=::1\nTTL=inherit\nFlowLabel=7\nPortRange=5555-5556\n\
                    L2MissNotification=yes\nGroupPolicyExtension=yes\nGenericProtocolExtension=yes\n";
    let n = load_kind("vxlan", settings);
    let mut message = info_data(&n, Some(&link(5)), "vxlan");
    assert_eq!(message.read_u32(IFLA_VXLAN_ID), Ok(999));
    assert_eq!(message.read_u32(IFLA_VXLAN_LINK), Ok(5));
    assert_eq!(
        message.read_data(IFLA_VXLAN_LOCAL).unwrap(),
        [192, 168, 23, 4]
    );
    assert_eq!(
        message.read_in_addr(IFLA_VXLAN_GROUP6, AF_INET6),
        Ok(Ipv6Addr::LOCALHOST.into())
    );
    assert_eq!(message.has_flag(IFLA_VXLAN_TTL_INHERIT), Ok(true));
    assert_eq!(message.has_flag(IFLA_VXLAN_GBP), Ok(true));
    assert_eq!(message.read_u8(IFLA_VXLAN_LEARNING), Ok(1));
    assert_eq!(message.read_u8(IFLA_VXLAN_L2MISS), Ok(1));
    assert_eq!(
        message.read_data(IFLA_VXLAN_LABEL).unwrap(),
        7u32.to_be_bytes()
    );
    assert_eq!(
        message.read_data(IFLA_VXLAN_PORT).unwrap(),
        4790u16.to_be_bytes()
    );
    assert_eq!(
        message.read_data(IFLA_VXLAN_PORT_RANGE).unwrap(),
        [5555u16, 5556].map(u16::to_be_bytes).concat()
    );
    message.exit_container().unwrap();

    // Of an interface that exists only some settings can be changed.
    n.ifindex.set(4711);
    let mut message = create_message(&manager_with_netlink(), &n, Some(&link(5)));
    assert_eq!(message.read_data(IFLA_IFNAME), Err(Errno::ENODATA));
    enter_info_data(&mut message, "vxlan");
    assert_eq!(message.read_u32(IFLA_VXLAN_LINK), Ok(5));
    assert_eq!(message.read_u32(IFLA_VXLAN_ID), Err(Errno::ENODATA));
}

#[test]
fn vxlan_local_address() {
    let n = load_kind(
        "vxlan",
        "[VXLAN]\nVNI=1\nLocal=1.2.3.4\nLocal=ipv4_link_local\n",
    );
    let v = n.vxlan().unwrap();
    assert_eq!(
        (v.local, v.local_type),
        (None, Some(NetDevLocalAddressType::Ipv4LL))
    );
    assert!(netdev_needs_reconfigure(
        &n,
        Some(NetDevLocalAddressType::Ipv4LL)
    ));
    assert!(!netdev_needs_reconfigure(
        &n,
        Some(NetDevLocalAddressType::Dhcp4)
    ));
    assert!(netdev_needs_reconfigure(&n, None));
    let v = load_kind(
        "vxlan",
        "[VXLAN]\nVNI=1\nLocal=dhcp4\nLocal=1.2.3.4\nLocal=239.0.0.1\nGroup=1.2.3.4\n",
    );
    let v = v.vxlan().unwrap();
    assert_eq!(
        (v.local, v.local_type, v.group),
        (Some([1, 2, 3, 4].into()), None, None)
    );
}

#[test]
fn messages_of_tunnels() {
    let n = load_kind(
        "gre",
        "[Tunnel]\nLocal=1.2.3.4\nRemote=5.6.7.8\nTTL=64\nKey=1.0.0.7\nOutputKey=9\nSerializeTunneledPackets=yes\n\
         DiscoverPathMTU=yes\n",
    );
    let message = info_data(&n, Some(&link(3)), "gre");
    assert_eq!(message.read_u32(IFLA_GRE_LINK), Ok(3));
    assert_eq!(message.read_data(IFLA_GRE_LOCAL).unwrap(), [1, 2, 3, 4]);
    assert_eq!(message.read_data(IFLA_GRE_REMOTE).unwrap(), [5, 6, 7, 8]);
    assert_eq!(message.read_data(IFLA_GRE_IKEY).unwrap(), [1, 0, 0, 7]);
    assert_eq!(message.read_data(IFLA_GRE_OKEY).unwrap(), [0, 0, 0, 9]);
    assert_eq!(message.read_data(IFLA_GRE_IFLAGS).unwrap(), [0x30, 0]);
    assert_eq!(message.read_data(IFLA_GRE_OFLAGS).unwrap(), [0x30, 0]);
    assert_eq!(message.read_u8(IFLA_GRE_PMTUDISC), Ok(1));

    let n = load_kind(
        "vti6",
        "[Tunnel]\nRemote=2001:db8::1\nInputKey=5\nIndependent=yes\n",
    );
    let message = info_data(&n, None, "vti6");
    assert_eq!(message.read_data(IFLA_VTI_LINK), Err(Errno::ENODATA));
    assert_eq!(message.read_data(IFLA_VTI_IKEY).unwrap(), [0, 0, 0, 5]);
    assert_eq!(message.read_data(IFLA_VTI_OKEY).unwrap(), [0; 4]);
    assert_eq!(
        message.read_in_addr(IFLA_VTI_LOCAL, AF_INET6),
        Ok(Ipv6Addr::UNSPECIFIED.into())
    );

    let n = load_kind(
        "ip6tnl",
        "[Tunnel]\nMode=ipip6\nLocal=2a00:ffde:4567:edde::4987\nRemote=2001:473:fece:cafe::5179\nIPv6FlowLabel=5\n\
         CopyDSCP=yes\nAllowLocalRemote=yes\nEncapsulationLimit=none\n",
    );
    let message = info_data(&n, Some(&link(3)), "ip6tnl");
    assert_eq!(message.read_u8(IFLA_IPTUN_PROTO), Ok(4));
    assert_eq!(message.read_u8(IFLA_IPTUN_TTL), Ok(64));
    assert_eq!(
        message.read_data(IFLA_IPTUN_FLOWINFO).unwrap(),
        [0, 0, 0, 5]
    );
    let flags = IP6_TNL_F_IGN_ENCAP_LIMIT | IP6_TNL_F_RCV_DSCP_COPY | IP6_TNL_F_ALLOW_LOCAL_REMOTE;
    assert_eq!(message.read_u32(IFLA_IPTUN_FLAGS), Ok(flags));
    assert_eq!(
        message.read_data(IFLA_IPTUN_ENCAP_LIMIT),
        Err(Errno::ENODATA)
    );

    let n = load_kind(
        "sit",
        "[Tunnel]\nIPv6RapidDeploymentPrefix=2602::/24\nISATAP=yes\nAssignToLoopback=yes\n",
    );
    assert!(!netdev_is_stacked(&n));
    let message = info_data(&n, None, "sit");
    assert_eq!(message.read_u32(IFLA_IPTUN_LINK), Ok(1));
    assert_eq!(message.read_u16(IFLA_IPTUN_6RD_PREFIXLEN), Ok(24));
    assert_eq!(message.read_u16(IFLA_IPTUN_FLAGS), Ok(SIT_ISATAP));

    let n = load_kind("ipip", "[Tunnel]\nExternal=yes\nLocal=::1\n");
    let message = info_data(&n, None, "ipip");
    assert_eq!(message.has_flag(IFLA_IPTUN_COLLECT_METADATA), Ok(true));
    assert_eq!(message.max_attribute(), IFLA_IPTUN_COLLECT_METADATA);
}

#[test]
fn tunnel_addresses() {
    let tunnel = |kind: &str, settings: &str| {
        let n = load_kind(kind, &format!("[Tunnel]\n{settings}"));
        let t = n.tunnel().unwrap();
        (t.family, t.local, t.local_type, t.remote)
    };
    let a: IpAddr = [1, 2, 3, 4].into();
    let dhcp4 = Some(NetDevLocalAddressType::Dhcp4);
    // The other family is ignored, unless what it conflicts with is unset.
    assert_eq!(
        tunnel("ipip", "Local=1.2.3.4\nRemote=::1\n"),
        (AF_INET, Some(a), None, None)
    );
    assert_eq!(
        tunnel("ipip", "Remote=::1\nRemote=any\nLocal=1.2.3.4\n"),
        (AF_INET, Some(a), None, None)
    );
    assert_eq!(
        tunnel("ipip", "Local=dhcp4\nRemote=::1\nRemote=1.2.3.4\n"),
        (AF_INET, None, dhcp4, Some(a))
    );
    assert_eq!(
        tunnel("ip6tnl", "Local=dhcp4\nLocal=0.0.0.0\nRemote=::1\n").3,
        Some(Ipv6Addr::LOCALHOST.into())
    );
}

#[test]
fn bridge_settings() {
    let n = load_kind(
        "bridge",
        "[Bridge]\nHelloTimeSec=9\nForwardDelaySec=9\nPriority=9\nDefaultPVID=none\nMulticastIGMPVersion=4\n\
         MulticastIGMPVersion=3\nFDBMaxLearned=4\nLinkLocalLearning=no\nSTP=true\nVLANProtocol=802.1Q\n",
    );
    let b = n.bridge().unwrap();
    assert_eq!(
        (b.igmp_version, b.default_pvid, b.fdb_max_learned),
        (3, 0, Some(4))
    );
    let m = manager_with_netlink();
    let rtnl = m.rtnl().unwrap();
    let mut message = Message::new_link(&rtnl, RTM_NEWLINK, 4711).unwrap();
    bridge::netdev_bridge_post_create_message(&n, &mut message).unwrap();
    message.rewind(&rtnl).unwrap();
    enter_info_data(&mut message, "bridge");
    let jiffies = sd_basic::time::usec_to_jiffies(9 * USEC_PER_SEC);
    assert_eq!(message.read_u32(IFLA_BR_HELLO_TIME), Ok(jiffies));
    assert_eq!(message.read_u32(IFLA_BR_FORWARD_DELAY), Ok(jiffies));
    assert_eq!(message.read_data(IFLA_BR_MAX_AGE), Err(Errno::ENODATA));
    assert_eq!(message.read_u16(IFLA_BR_PRIORITY), Ok(9));
    assert_eq!(message.read_u32(IFLA_BR_STP_STATE), Ok(1));
    assert_eq!(message.read_data(IFLA_BR_VLAN_PROTOCOL).unwrap(), [0x81, 0]);
    let no_ll_learn = 1u32 << BR_BOOLOPT_NO_LL_LEARN;
    assert_eq!(
        message.read_data(IFLA_BR_MULTI_BOOLOPT).unwrap(),
        [no_ll_learn; 2].map(u32::to_ne_bytes).concat()
    );
}

const MACSEC: &str = "[MACsec]\nPort=11\nEncrypt=yes\n\
    [MACsecTransmitAssociation]\nPacketNumber=1024\nKeyId=01\nKey=81818181818181818181818181818181\n\
    [MACsecTransmitAssociation]\nPacketNumber=1\nKeyId=02\nKey=82828282828282828282828282828282\nUseForEncoding=yes\n\
    [MACsecTransmitAssociation]\nPacketNumber=0\nKeyId=03\nKey=83838383838383838383838383838383\n\
    [MACsecReceiveChannel]\nPort=1\nMACAddress=c6:19:52:8f:e6:a0\n\
    [MACsecReceiveChannel]\nPort=1\nMACAddress=c6:19:52:8f:e6:a0\n\
    [MACsecReceiveAssociation]\nPort=1\nMACAddress=c6:19:52:8f:e6:a0\nKeyId=04\nKey=84848484848484848484848484848484\n\
    [MACsecReceiveAssociation]\nPort=2\nMACAddress=8c:16:45:6c:83:b9\nKeyId=05\nKey=85858585858585858585858585858585\n\
    [MACsecReceiveAssociation]\nPort=2\nMACAddress=8c:16:45:6c:83:b9\nKeyId=06\nKey=8686\n";

#[test]
fn macsec_sections() {
    let n = load_kind("macsec", MACSEC);
    let s = n.macsec().unwrap();
    // The third one is refused by the parser, and with it the whole section.
    let numbers: Vec<_> = s
        .transmit_associations
        .iter()
        .map(|a| (a.association_number, a.packet_number, a.activate))
        .collect();
    assert_eq!(numbers, [(0, 1024, None), (1, 1, Some(true))]);
    assert_eq!(s.encoding_an, 1);
    let channels: Vec<_> = s
        .receive_channels
        .iter()
        .map(|(sci, rxsa)| (sci.mac[0], sci.port, rxsa.len()))
        .collect();
    assert_eq!(channels, [(0xc6, 1, 1), (0x8c, 2, 1)]);

    let message = info_data(&n, Some(&link(3)), "macsec");
    assert_eq!(
        message.read_data(IFLA_MACSEC_PORT).unwrap(),
        11u16.to_be_bytes()
    );
    assert_eq!(message.read_u8(IFLA_MACSEC_ENCODING_SA), Ok(1));
}

#[test]
fn macsec_messages() {
    let m = manager_with_netlink();
    let n = load_kind("macsec", MACSEC);
    n.ifindex.set(42);
    let (sci, rxsa) = n.macsec().unwrap().receive_channels.first().unwrap();
    let (genl, mut message) =
        macsec::netdev_macsec_create_message(&m, &n, MACSEC_CMD_ADD_RXSA).unwrap();
    macsec::netdev_macsec_fill_message_sa(&rxsa[0], &mut message).unwrap();
    macsec::netdev_macsec_fill_message_sci(*sci, &mut message).unwrap();
    message.rewind(&genl).unwrap();
    assert_eq!(message.read_u32(MACSEC_ATTR_IFINDEX), Ok(42));
    message.enter_container(MACSEC_ATTR_SA_CONFIG).unwrap();
    assert_eq!(message.read_u8(MACSEC_SA_ATTR_AN), Ok(0));
    assert_eq!(
        message.read_data(MACSEC_SA_ATTR_KEYID).unwrap(),
        [&[4], [0; 15].as_slice()].concat()
    );
    assert_eq!(message.read_data(MACSEC_SA_ATTR_KEY).unwrap(), [0x84; 16]);
    assert_eq!(message.read_data(MACSEC_SA_ATTR_PN), Err(Errno::ENODATA));
    message.exit_container().unwrap();
    message.enter_container(MACSEC_ATTR_RXSC_CONFIG).unwrap();
    assert_eq!(
        message.read_data(MACSEC_RXSC_ATTR_SCI).unwrap(),
        [0xc6, 0x19, 0x52, 0x8f, 0xe6, 0xa0, 0, 1]
    );
}

const L2TP: &str = "[L2TP]\nTunnelId=11\nPeerTunnelId=12\nUDPSourcePort=3000\nUDPDestinationPort=4000\n\
    Local=192.168.30.100@eth0\nRemote=192.168.30.101\nUDPChecksum=true\nUDP6ChecksumTx=no\n\
    [L2TPSession]\nName=l2tp-ses1\nSessionId=25\nPeerSessionId=26\n\
    [L2TPSession]\nName=l2tp-ses2\nSessionId=27\nPeerSessionId=28\nLayer2SpecificHeader=none\n\
    [L2TPSession]\nName=l2tp-ses2\nSessionId=29\nPeerSessionId=30\n\
    [L2TPSession]\nName=l2tp-ses3\nSessionId=0\nSessionId=31\nPeerSessionId=32\n\
    [L2TPSession]\nName=test99\nSessionId=33\nPeerSessionId=34\n";

#[test]
fn l2tp_messages() {
    let m = manager_with_netlink();
    let n = load_kind("l2tp", L2TP);
    let t = n.l2tp().unwrap();
    let names: Vec<_> = t
        .sessions_by_section
        .values()
        .map(|s| s.name.as_deref().unwrap())
        .collect();
    assert_eq!(names, ["l2tp-ses1", "l2tp-ses2"]);
    assert_eq!(
        (t.local_ifname.as_deref(), t.local_address_type),
        (Some("eth0"), None)
    );

    let genl = manager_genl(&m).unwrap();
    let mut message =
        l2tp_tunnel::netdev_l2tp_create_message_tunnel(&genl, t, t.local.unwrap()).unwrap();
    message.rewind(&genl).unwrap();
    assert_eq!(message.read_u32(L2TP_ATTR_CONN_ID), Ok(11));
    assert_eq!(message.read_u32(L2TP_ATTR_PEER_CONN_ID), Ok(12));
    assert_eq!(
        message.read_u16(L2TP_ATTR_ENCAP_TYPE),
        Ok(L2TP_ENCAPTYPE_UDP)
    );
    assert_eq!(
        message.read_data(L2TP_ATTR_IP_SADDR).unwrap(),
        [192, 168, 30, 100]
    );
    assert_eq!(
        message.read_data(L2TP_ATTR_IP_DADDR).unwrap(),
        [192, 168, 30, 101]
    );
    assert_eq!(message.read_u16(L2TP_ATTR_UDP_SPORT), Ok(3000));
    assert_eq!(message.read_u8(L2TP_ATTR_UDP_CSUM), Ok(1));
    assert_eq!(message.has_flag(L2TP_ATTR_UDP_ZERO_CSUM6_TX), Ok(false));
    assert_eq!(message.has_flag(L2TP_ATTR_UDP_ZERO_CSUM6_RX), Ok(true));

    let mut message =
        l2tp_tunnel::netdev_l2tp_create_message_session(&genl, t, &t.sessions_by_section[1])
            .unwrap();
    message.rewind(&genl).unwrap();
    assert_eq!(message.read_u32(L2TP_ATTR_SESSION_ID), Ok(27));
    assert_eq!(message.read_u32(L2TP_ATTR_PEER_SESSION_ID), Ok(28));
    assert_eq!(message.read_u8(L2TP_ATTR_L2SPEC_LEN), Ok(0));
    assert_eq!(message.read_string(L2TP_ATTR_IFNAME).unwrap(), "l2tp-ses2");
}

#[test]
fn l2tp_local_address() {
    use super::l2tp_tunnel::L2tpLocalAddressType::{Auto, Dynamic};
    let local = |settings: &str| {
        let ids = "TunnelId=1\nPeerTunnelId=1\nRemote=1.2.3.4";
        let n = load_kind("l2tp", &format!("[L2TP]\n{ids}\n{settings}\n"));
        let t = n.l2tp().unwrap();
        (t.local, t.local_address_type, t.local_ifname.clone())
    };
    let eth0 = || Some("eth0".to_string());
    assert_eq!(local(""), (None, Some(Auto), None));
    assert_eq!(local("Local=dynamic@eth0"), (None, Some(Dynamic), eth0()));
    assert_eq!(
        local("Local=5.6.7.8@eth0\nLocal=dynamic"),
        (None, Some(Dynamic), None)
    );
    assert_eq!(
        local("Local=dynamic@eth0\nLocal="),
        (None, Some(Auto), None)
    );
    for ignored in ["::1", "0.0.0.0", "nonsense", "5.6.7.8@a/b", "@eth0"] {
        let expected = (Some([5, 6, 7, 8].into()), None, eth0());
        let parsed = local(&format!("Local=5.6.7.8@eth0\nLocal={ignored}"));
        assert_eq!(parsed, expected, "{ignored}");
    }
}

const PRIVATE_KEY: &str = "EEGlnEPYJV//kbvvIqxKkQwOiS+UENyPncC4bF46ong=";
const PUBLIC_KEY: &str = "RDf+LSpeEre7YEIKaxg+wbpsNV7du+ktR99uBEtIiCA=";

#[test]
fn wireguard_settings() {
    let n = load_kind(
        "wireguard",
        &format!(
            "[WireGuard]\nPrivateKey={PRIVATE_KEY}\nListenPort=51820\nFirewallMark=1234\nRouteTable=1234\n\
             [WireGuardPeer]\nPublicKey={PUBLIC_KEY}\nAllowedIPs=fd31:bf08:57cb::/48,192.168.26.3/24\n\
             Endpoint=wireguard.example.com:51820\nPersistentKeepalive=20\n\
             [WireGuardPeer]\nPublicKey={PUBLIC_KEY}\nEndpoint=[2001:db8::1]:7\nRouteTable=off\nAllowedIPs=10.0.0.0/8\n\
             [WireGuardPeer]\nPresharedKey={PUBLIC_KEY}\n\
             [WireGuardPeer]\nPublicKey={PUBLIC_KEY}\nPersistentKeepalive=65536\n"
        ),
    );
    let w = n.wireguard().unwrap();
    assert_eq!((w.port, w.fwmark, w.private_key[0]), (51820, 1234, 0x10));
    // One without a key, one with a setting that is invalid. The others are in reverse order.
    let [second, first] = w.peers_by_section.values().collect::<Vec<_>>()[..] else {
        panic!()
    };
    assert_eq!(
        first.endpoint_host.as_deref(),
        Some("wireguard.example.com")
    );
    assert_eq!(first.endpoint_port.as_deref(), Some("51820"));
    assert_eq!(first.persistent_keepalive_interval, 20);
    let masks: Vec<_> = first
        .ipmasks
        .iter()
        .map(|p| (p.address.to_string(), p.prefixlen))
        .collect();
    assert_eq!(
        masks,
        [("192.168.26.0".into(), 24), ("fd31:bf08:57cb::".into(), 48)]
    );
    assert_eq!(
        second.endpoint.get(),
        Some("[2001:db8::1]:7".parse().unwrap())
    );
    assert_eq!(second.route_table, Some(0));
    let routes: Vec<_> = n
        .wireguard_routes()
        .iter()
        .map(|r| (r.dst.to_string(), r.table))
        .collect();
    assert_eq!(
        routes,
        [
            ("192.168.26.0".into(), 1234),
            ("fd31:bf08:57cb::".into(), 1234)
        ]
    );
}

/// All allowed addresses arrive, although they do not fit into one message, and everything else is said once.
#[test]
fn wireguard_messages() {
    let m = manager_with_netlink();
    let genl = manager_genl(&m).unwrap();
    let peer = |net: u8| {
        let ips: Vec<_> = (0..400u32)
            .map(|i| format!("10.{net}.{}.{}", i / 256, i % 256))
            .collect();
        format!(
            "[WireGuardPeer]\nPublicKey={PUBLIC_KEY}\nEndpoint=1.2.3.4:5\nAllowedIPs={}\nAllowedIPs={}\n",
            ips[..200].join(","),
            ips[200..].join(" ")
        )
    };
    let n = load_kind(
        "wireguard",
        &format!(
            "[WireGuard]\nPrivateKey={PRIVATE_KEY}\n{}{}",
            peer(1),
            peer(2)
        ),
    );

    let (mut addresses, mut with_flags, mut with_endpoint, mut messages) = (Vec::new(), 0, 0, 0);
    let (mut next, mut mask_start) = (Some(0), None);
    while let Some(start) = next {
        let mut message = genl
            .genl_message_new(WG_GENL_NAME, WG_CMD_SET_DEVICE)
            .unwrap();
        next = wireguard::wireguard_fill_message(
            &n,
            &mut message,
            messages == 0,
            start,
            &mut mask_start,
        )
        .unwrap();
        messages += 1;
        message.rewind(&genl).unwrap();
        assert_eq!(message.read_string(WGDEVICE_A_IFNAME).unwrap(), "test99");
        with_flags += u32::from(message.read_u32(WGDEVICE_A_FLAGS) == Ok(WGDEVICE_F_REPLACE_PEERS));
        message.enter_container(WGDEVICE_A_PEERS).unwrap();
        for i in 1.. {
            if message.enter_array(i).is_err() {
                break;
            }
            with_endpoint += u32::from(message.read_data(WGPEER_A_ENDPOINT).is_ok());
            message.enter_container(WGPEER_A_ALLOWEDIPS).unwrap();
            for j in 1.. {
                if message.enter_array(j).is_err() {
                    break;
                }
                assert_eq!(message.read_u8(WGALLOWEDIP_A_CIDR_MASK), Ok(32));
                addresses.push(message.read_in_addr(WGALLOWEDIP_A_IPADDR, AF_INET).unwrap());
                message.exit_container().unwrap();
            }
            message.exit_container().unwrap();
            message.exit_container().unwrap();
        }
    }
    assert!(messages > 2);
    assert_eq!((with_flags, with_endpoint), (1, 2));
    let expected: Vec<IpAddr> = [2, 1]
        .into_iter()
        .flat_map(|net| {
            (0..400u32)
                .rev()
                .map(move |i| IpAddr::from([10, net, (i / 256) as u8, i as u8]))
        })
        .collect();
    assert_eq!(addresses, expected);
}

/// With as many settings as possible, so that every attribute is appended once: the types have to be those that the tables of
/// sd-netlink know.
#[test]
fn messages_of_all_kinds() {
    const TUNNEL: &str = "[Tunnel]\nTOS=1\nTTL=3\nInputKey=1\nOutputKey=2\nDiscoverPathMTU=no\nIgnoreDontFragment=yes\n\
         IPv6FlowLabel=inherit\nCopyDSCP=yes\nEncapsulationLimit=3\nAllowLocalRemote=no\nERSPANIndex=5\nERSPANDirection=egress\n\
         ERSPANHardwareId=7\nSerializeTunneledPackets=yes\nISATAP=no\nIPv6RapidDeploymentPrefix=2602::/24\n";
    const FOU: &str = "FooOverUDP=yes\nFOUDestinationPort=1\nFOUSourcePort=2\nEncapsulation=GenericUDPEncapsulation\n";
    let v4 = "Local=1.2.3.4\nRemote=5.6.7.8\n";
    let v6 = "Local=::1\nRemote=::2\n";
    let kinds: Vec<(&str, String)> = vec![
        ("bareudp", "[BareUDP]\nDestinationPort=1\nMinSourcePort=2\nEtherType=mpls-mc\n".into()),
        ("batadv", "[BatmanAdvanced]\nRoutingAlgorithm=batman-iv\n".into()),
        (
            "bond",
            "[Bond]\nMode=active-backup\nFailOverMACPolicy=follow\nARPValidate=all\nARPAllTargets=all\n\
             PrimaryReselectPolicy=better\nDynamicTransmitLoadBalancing=no\nDownDelaySec=1\nPeerNotifyDelaySec=1\n"
                .into(),
        ),
        ("bond", "[Bond]\nMode=balance-rr\nPacketsPerSlave=3\n".into()),
        ("bond", "[Bond]\nMode=802.3ad\nAdSelect=count\n".into()),
        ("bridge", String::new()),
        ("dummy", String::new()),
        ("erspan", format!("{TUNNEL}{v4}ERSPANVersion=1\n")),
        ("erspan", format!("{TUNNEL}{v4}ERSPANVersion=2\n")),
        (
            "geneve",
            "[GENEVE]\nId=1\nRemote=::1\nTTL=inherit\nDestinationPort=1\nFlowLabel=7\nInheritInnerProtocol=yes\nIPDoNotFragment=yes\n"
                .into(),
        ),
        ("geneve", "[GENEVE]\nId=1\nRemote=1.2.3.4\nTTL=3\nIPDoNotFragment=inherit\n".into()),
        ("gre", format!("{TUNNEL}{v4}{FOU}")),
        ("gretap", format!("{TUNNEL}{v4}{FOU}")),
        ("gretap", "[Tunnel]\nExternal=yes\n".into()),
        ("ifb", String::new()),
        ("ip6gre", format!("{TUNNEL}{v6}")),
        ("ip6gretap", format!("{TUNNEL}{v6}")),
        ("ip6gretap", "[Tunnel]\nExternal=yes\n".into()),
        ("ip6tnl", format!("{TUNNEL}{v6}Mode=any\n")),
        ("ip6tnl", "[Tunnel]\nExternal=yes\n".into()),
        ("ipip", format!("{TUNNEL}{v4}{FOU}Mode=ipip\n")),
        ("ipvlan", "[IPVLAN]\nMode=L3S\nFlags=vepa\n".into()),
        ("ipvtap", "[IPVTAP]\nMode=L2\nFlags=private\n".into()),
        ("macsec", "[MACsec]\nPort=1\nEncrypt=no\n".into()),
        (
            "macvlan",
            "[MACVLAN]\nMode=source\nSourceMACAddress=00:11:22:33:44:55 00:11:22:33:44:56\n\
             BroadcastMulticastQueueLength=5\nBroadcastQueueThreshold=no\n"
                .into(),
        ),
        ("macvtap", "[MACVTAP]\nMode=bridge\n".into()),
        ("nlmon", String::new()),
        ("sit", format!("{TUNNEL}{v4}{FOU}Mode=ip6ip\n")),
        ("vcan", String::new()),
        ("veth", "[Peer]\nName=peer\n".into()),
        ("vlan", "[VLAN]\nId=0\nProtocol=802.1Q\nMVRP=yes\nReorderHeader=no\nIngressQOSMaps=1-2\n".into()),
        ("vrf", "[VRF]\nTable=main\n".into()),
        ("vti", format!("{TUNNEL}{v4}")),
        ("vti6", format!("{TUNNEL}{v6}")),
        ("vxcan", "[VXCAN]\nPeer=peer\n".into()),
        (
            "vxlan",
            "[VXLAN]\nExternal=yes\nVNIFilter=yes\nGroup=ff02::1\nLocal=::1\nTOS=1\nFDBAgeingSec=5\nMaximumFDBEntries=3\n\
             IPDoNotFragment=no\n"
                .into(),
        ),
        ("wireguard", format!("[WireGuard]\nPrivateKey={PRIVATE_KEY}\n")),
        ("xfrm", "[Xfrm]\nInterfaceId=7\n".into()),
    ];
    let m = manager_with_netlink();
    for (kind, settings) in &kinds {
        let mut message = create_message(&m, &load_kind(kind, settings), Some(&link(2)));
        message.enter_container(IFLA_LINKINFO).unwrap();
        assert_eq!(message.read_string(IFLA_INFO_KIND).unwrap(), *kind);
    }
    // These are not made that way, or need more, see below. All others were there.
    let missing: Vec<_> = NetDevKind::ALL
        .iter()
        .map(|k| k.as_str())
        .filter(|k| kinds.iter().all(|l| l.0 != *k))
        .collect();
    assert_eq!(
        missing,
        ["fou", "hsr", "ipoib", "l2tp", "tap", "tun", "wlan"]
    );
}

#[test]
fn messages_that_depend_on_links() {
    let mut m = manager_with_netlink();
    let n = load_kind(
        "hsr",
        "[HSR]\nPorts=port0 port1\nProtocol=prp\nSupervision=9\n",
    );
    assert!(!netdev_is_ready_to_create(&m, &n, None));
    for (ifindex, name) in [(3, "port0"), (4, "port1")] {
        m.links_by_name.insert(name.into(), link(ifindex));
    }
    assert!(netdev_is_ready_to_create(&m, &n, None));
    let mut message = create_message(&m, &n, None);
    enter_info_data(&mut message, "hsr");
    assert_eq!(
        (
            message.read_u32(IFLA_HSR_SLAVE1),
            message.read_u32(IFLA_HSR_SLAVE2)
        ),
        (Ok(3), Ok(4))
    );
    assert_eq!(
        (
            message.read_u8(IFLA_HSR_PROTOCOL),
            message.read_u8(IFLA_HSR_MULTICAST_SPEC)
        ),
        (Ok(1), Ok(9))
    );

    // Only the last 8 bytes are our choice.
    let parent = link(5);
    *parent.hw_addr.borrow_mut() = HwAddrData::new(&[7; 20]).unwrap();
    let n = load_kind(
        "ipoib",
        "[IPoIB]\nPartitionKey=0x8001\nMode=connected\nIgnoreUserspaceMulticastGroups=no\n",
    );
    let mut message = create_message(&m, &n, Some(&parent));
    let a = message.read_hw_addr(IFLA_ADDRESS).unwrap();
    assert_eq!(a.bytes()[..12], [7; 12]);
    assert_ne!(a.bytes()[12..], [7; 8]);
    enter_info_data(&mut message, "ipoib");
    assert_eq!(message.read_u16(IFLA_IPOIB_PKEY), Ok(0x8001));
    assert_eq!(message.read_u16(IFLA_IPOIB_MODE), Ok(IPOIB_MODE_CONNECTED));
    assert_eq!(message.read_u16(IFLA_IPOIB_UMCAST), Ok(0));
}

/// What an interface that exists already lets us change.
#[test]
fn updating_the_address_and_the_mtu() {
    let mut m = manager_with_netlink();
    let interface = link(42);
    interface.max_mtu.set(9000);
    interface.mtu.set(1500);
    interface.flags.set(IFF_RUNNING);
    m.links_by_index.insert(42, Rc::clone(&interface));
    let sent = |kind: &str, settings: &str| {
        let n = load_kind(kind, settings);
        n.ifindex.set(42);
        let message = create_message(&m, &n, Some(&link(2)));
        (
            message.read_hw_addr(IFLA_ADDRESS).is_ok(),
            message.read_u32(IFLA_MTU).ok(),
        )
    };
    let vxlan = "MACAddress=00:11:22:33:44:55\nMTUBytes=1400\n[VXLAN]\nVNI=1\n";
    let ipvlan = "MACAddress=00:11:22:33:44:55\nMTUBytes=1500\n[IPVLAN]\n";
    // By default not while it is running.
    assert_eq!(
        sent("ifb", "MACAddress=00:11:22:33:44:55\nMTUBytes=9001\n"),
        (false, None)
    );
    assert_eq!(
        sent("dummy", "MACAddress=00:11:22:33:44:55\nMTUBytes=1400\n"),
        (true, Some(1400))
    );
    assert_eq!(sent("vxlan", vxlan), (true, None));
    assert_eq!(sent("ipvlan", ipvlan), (false, None));
    interface.flags.set(0);
    interface.kernel_operstate.set(IF_OPER_DOWN);
    assert_eq!(
        sent("ifb", "MACAddress=00:11:22:33:44:55\nMTUBytes=9000\n"),
        (true, Some(9000))
    );
    *interface.hw_addr.borrow_mut() = HwAddrData::new(&[0, 0x11, 0x22, 0x33, 0x44, 0x55]).unwrap();
    assert_eq!(
        sent("dummy", "MACAddress=00:11:22:33:44:55\n"),
        (false, None)
    );
}

#[test]
fn messages_of_generic_netlink() {
    let mut m = manager_with_netlink();
    let genl = manager_genl(&m).unwrap();

    let n = load_kind(
        "batadv",
        "[BatmanAdvanced]\nGatewayMode=server\nGatewayBandwidthDown=20M\nOriginatorIntervalSec=2\n",
    );
    n.ifindex.set(42);
    let mut message = genl
        .genl_message_new(BATADV_NL_NAME, BATADV_CMD_SET_MESH)
        .unwrap();
    batadv::netdev_batadv_post_create_message(&n, &mut message).unwrap();
    message.rewind(&genl).unwrap();
    assert_eq!(message.read_u32(BATADV_ATTR_MESH_IFINDEX), Ok(42));
    assert_eq!(message.read_u8(BATADV_ATTR_GW_MODE), Ok(2));
    assert_eq!(message.read_u32(BATADV_ATTR_GW_BANDWIDTH_DOWN), Ok(200));
    assert_eq!(message.read_u32(BATADV_ATTR_GW_BANDWIDTH_UP), Ok(2000));
    assert_eq!(message.read_u32(BATADV_ATTR_ORIG_INTERVAL), Ok(2000));

    let n = load_kind(
        "fou",
        "[FooOverUDP]\nPort=55555\nProtocol=4\nLocal=1.2.3.4\nPeer=::1\nPeerPort=1\n",
    );
    let mut message = genl.genl_message_new(FOU_GENL_NAME, FOU_CMD_ADD).unwrap();
    fou_tunnel::netdev_fill_fou_tunnel_message(&n, &mut message).unwrap();
    message.rewind(&genl).unwrap();
    assert_eq!(
        message.read_data(FOU_ATTR_PORT).unwrap(),
        55555u16.to_be_bytes()
    );
    assert_eq!(message.read_data(FOU_ATTR_PEER_PORT).unwrap(), [0, 1]);
    assert_eq!(message.read_u8(FOU_ATTR_TYPE), Ok(FOU_ENCAP_DIRECT));
    assert_eq!(message.read_u8(FOU_ATTR_IPPROTO), Ok(4));
    assert_eq!(message.read_data(FOU_ATTR_LOCAL_V4).unwrap(), [1, 2, 3, 4]);
    assert_eq!(
        message.read_in_addr(FOU_ATTR_PEER_V6, AF_INET6),
        Ok(Ipv6Addr::LOCALHOST.into())
    );

    let n = load_kind(
        "wlan",
        "MACAddress=00:11:22:33:44:55\n[WLAN]\nPhysicalDevice=phy7\nType=ap\nWDS=yes\n",
    );
    let mut message = genl
        .genl_message_new(NL80211_GENL_NAME, NL80211_CMD_NEW_INTERFACE)
        .unwrap();
    assert_eq!(
        wlan::wlan_fill_message(&m, &n, &mut message),
        Err(Errno::ENODEV)
    );
    let wiphy = Rc::new(crate::networkd_wiphy::Wiphy {
        index: 7,
        name: RefCell::new("phy7".into()),
        dev: RefCell::default(),
        rfkill: RefCell::default(),
        rfkill_state: Cell::new(crate::networkd_wiphy::RfkillState::Unknown),
    });
    m.wiphy_by_name.insert("phy7".into(), wiphy);
    wlan::wlan_fill_message(&m, &n, &mut message).unwrap();
    message.rewind(&genl).unwrap();
    assert_eq!(message.read_u32(NL80211_ATTR_WIPHY), Ok(7));
    assert_eq!(message.read_string(NL80211_ATTR_IFNAME).unwrap(), "test99");
    assert_eq!(message.read_u32(NL80211_ATTR_IFTYPE), Ok(NL80211_IFTYPE_AP));
    assert_eq!(
        message.read_ether_addr(NL80211_ATTR_MAC),
        Ok([0, 0x11, 0x22, 0x33, 0x44, 0x55])
    );
    assert_eq!(message.read_u8(NL80211_ATTR_4ADDR), Ok(1));
}

#[test]
fn attaching() {
    let mut m = manager();
    let load = |text: &str| Rc::new(load(text));
    let veth = load("[NetDev]\nName=veth99\nKind=veth\n[Peer]\nName=veth-peer\n");
    netdev_attach_and_request(&mut m, &veth);
    assert!(netdev_is_managed(&m, &veth));
    assert!(netdev_get(&m, "veth-peer").is_some_and(|n| Rc::ptr_eq(&n, &veth)));

    // The name of its peer is taken, so that nothing of it stays.
    let other = load("[NetDev]\nName=other99\nKind=vxcan\n[VXCAN]\nPeer=veth99\n");
    netdev_attach_and_request(&mut m, &other);
    assert!(!netdev_is_managed(&m, &other));
    assert_eq!(m.netdevs.len(), 2);

    // It is ready once both interfaces are there. The indices cannot change.
    netdev_set_ifindex_impl(&mut m, &veth, "veth-peer", 8).unwrap();
    assert_eq!(veth.state.get(), NetDevState::Loading);
    netdev_set_ifindex_impl(&mut m, &veth, "veth99", 7).unwrap();
    assert_eq!(veth.state.get(), NetDevState::Ready);
    assert_eq!(
        netdev_set_ifindex_impl(&mut m, &veth, "veth99", 9),
        Err(Errno::EEXIST)
    );
    assert_eq!(
        netdev_set_ifindex_impl(&mut m, &veth, "veth-peer", 9),
        Err(Errno::EEXIST)
    );
    assert_eq!(
        netdev_set_ifindex_impl(&mut m, &veth, "eth0", 9),
        Err(Errno::EINVAL)
    );
    let get_ifindex = veth.vtable().get_ifindex.unwrap();
    assert_eq!(
        (
            get_ifindex(&veth, "veth99"),
            get_ifindex(&veth, "veth-peer")
        ),
        (Some(7), Some(8))
    );

    netdev_drop(&mut m, &veth);
    assert!(m.netdevs.is_empty());
    assert_eq!(veth.state.get(), NetDevState::Linger);

    // One that is stacked comes back together with the interface below.
    let vlan = load("[NetDev]\nName=vlan99\nKind=vlan\n[VLAN]\nId=99\n");
    netdev_attach_and_request(&mut m, &vlan);
    vlan.ifindex.set(5);
    netdev_drop(&mut m, &vlan);
    assert!(netdev_is_managed(&m, &vlan));
    assert_eq!(
        (vlan.ifindex.get(), vlan.state.get()),
        (0, NetDevState::Loading)
    );
}

/// `FUZZ_CORPUS=.../test/fuzz`, see libsystemd-network/src/tests/fuzz.rs.
#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_netdev_parser() {
    let m = manager_with_netlink();
    let dir = mkdtemp_malloc(None).unwrap();
    let path = format!("{dir}/fuzz.netdev");
    let corpus = std::env::var("FUZZ_CORPUS").expect("$FUZZ_CORPUS is not set");
    let mut n = 0;
    for entry in fs::read_dir(format!("{corpus}/fuzz-netdev-parser")).unwrap() {
        let file = entry.unwrap().path();
        let mut data = fs::read(&file).unwrap();
        // As it is, and with a byte changed here and there.
        for i in 0..200 {
            fs::write(&path, &data).unwrap();
            if let Ok(netdev) = netdev_load_one(&m, &path, &[]) {
                let mut message = Message::new_link(&m.rtnl().unwrap(), RTM_NEWLINK, 0).unwrap();
                let _ = netdev_create_message(&m, &netdev, Some(&link(2)), &mut message);
            }
            let at = (i * 7919 + 13) % data.len().max(1);
            if let Some(b) = data.get_mut(at) {
                *b = b"\0=[]\n0:-9\xff"[i % 10];
            }
        }
        n += 1;
    }
    fs::remove_dir_all(dir).unwrap();
    assert!(n > 0);
    println!("{n} files");
}

/// `NETDEV_DIR=.../test/test-network/conf cargo test -- --ignored --nocapture load_directory`: prints what is logged about the files,
/// with the directory in the place of all that networkd looks into.
#[test]
#[ignore = "needs $NETDEV_DIR"]
fn load_directory() {
    let dir = std::env::var("NETDEV_DIR").expect("$NETDEV_DIR is not set");
    sd_basic::log::log_set_max_level(LOG_DEBUG);
    let mut m = manager();
    let dirs = [dir];
    let files = netdev_list_files(&dirs).unwrap();
    assert!(!files.is_empty());
    for file in &files {
        match netdev_load_one(&m, file, &dirs) {
            Ok(netdev) => netdev_attach_and_request(&mut m, &Rc::new(netdev)),
            Err(e) => println!("{file}: {e}"),
        }
    }
    println!("{} files, {} names", files.len(), m.netdevs.len());
}
