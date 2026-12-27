//! `test-netlink.c`, without what is about callbacks, see `tests/netlink_event.rs` for that.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::process::Command;

use sd_basic::Errno;
use sd_basic::ether_addr_util::HwAddrData;
use sd_basic::socket_util::{socket, socket_autobind, socket_get_cookie};

use crate::linux::{
    NLM_F_ACK_TLVS, NLM_F_CAPPED, NLM_F_REQUEST, UDIAG_SHOW_NAME, UDIAG_SHOW_RQLEN,
};
use crate::netlink_genl::CTRL_CMD_GETFAMILY;
use crate::netlink_types::{NLMSG_ERROR, Policy, PolicySet};
use crate::netlink_types_genl::*;
use crate::netlink_types_nfnl::nfnl_get_policy;
use crate::netlink_types_rtnl::*;
use crate::netlink_types_sdnl::{UNIX_DIAG_NAME, UNIX_DIAG_RQLEN, sdnl_get_policy};
use crate::netlink_util::*;
use crate::testing::may_change_kernel;
use crate::{IfaCacheinfo, Message, NLMSGERR_ATTR_MSG, Netlink, UnixDiagMsg};

const LOOPBACK_IFINDEX: i32 = 1;
const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// Runs the test with this name in a process of its own with the variables that upstream's test-firewall-util sets.
/// Returns true in there.
pub(crate) fn in_own_process(test: &str) -> bool {
    run_child(Command::new(std::env::current_exe().unwrap()), test)
}

/// The same in a network that only has a loopback interface, if we [may](may_change_kernel).
pub(crate) fn in_own_network(test: &str) -> bool {
    if !may_change_kernel() {
        return false;
    }
    let mut command = Command::new("unshare");
    command.arg("--net").arg(std::env::current_exe().unwrap());
    run_child(command, test)
}

const CHILD_VARIABLE: &str = "SD_NETLINK_TEST_CHILD";

fn is_child() -> bool {
    std::env::var_os(CHILD_VARIABLE).is_some()
}

fn run_child(mut command: Command, test: &str) -> bool {
    if is_child() {
        return true;
    }
    let status = command
        .args([test, "--exact", "--nocapture"])
        .env(CHILD_VARIABLE, "1")
        .env(
            "SYSTEMD_FIREWALL_UTIL_NFT_TABLE_NAME",
            "io.systemd-test.nat",
        )
        .env(
            "SYSTEMD_FIREWALL_UTIL_DNAT_MAP_NAME",
            "test_map_port_ipport",
        )
        .status()
        .unwrap();
    assert!(status.success(), "{test} failed in its process");
    false
}

#[test]
fn message_newlink_bridge() {
    let rtnl = Netlink::open().unwrap();
    let mut m = Message::new_link(&rtnl, RTM_NEWLINK, 1).unwrap();
    m.link_set_family(libc::AF_BRIDGE).unwrap();
    m.open_container(IFLA_PROTINFO).unwrap();
    m.append_u32(IFLA_BRPORT_COST, 10).unwrap();
    m.close_container().unwrap();

    m.rewind(&rtnl).unwrap();
    m.enter_container(IFLA_PROTINFO).unwrap();
    assert_eq!(m.read_u32(IFLA_BRPORT_COST), Ok(10));
    m.exit_container().unwrap();
}

#[test]
fn message_getlink() {
    let rtnl = Netlink::open().unwrap();
    let mut m = Message::new_link(&rtnl, RTM_GETLINK, LOOPBACK_IFINDEX).unwrap();
    let reply = rtnl.call(&mut m, 0).unwrap().unwrap();

    assert_eq!(reply.message_type(), RTM_NEWLINK);
    assert_eq!(reply.link_get_ifindex(), Ok(LOOPBACK_IFINDEX));
    assert_eq!(reply.link_get_type(), Ok(libc::ARPHRD_LOOPBACK));
    for attribute in [IFLA_CARRIER, IFLA_OPERSTATE, IFLA_LINKMODE] {
        reply.read_u8(attribute).unwrap();
    }
    for attribute in [IFLA_MTU, IFLA_GROUP, IFLA_TXQLEN, IFLA_NUM_TX_QUEUES] {
        reply.read_u32(attribute).unwrap();
    }
    assert_eq!(reply.read_string(IFLA_IFNAME).as_deref(), Ok("lo"));
    assert_eq!(reply.read_ether_addr(IFLA_ADDRESS), Ok([0; 6]));
    assert_eq!(reply.read_hw_addr(IFLA_ADDRESS), HwAddrData::new(&[0; 6]));

    // Only what the table says can be read.
    assert_eq!(reply.read_u8(IFLA_MTU), Err(Errno::EINVAL));
    assert_eq!(reply.read_u32(IFLA_COST_UNKNOWN), Err(Errno::EOPNOTSUPP));
    assert_eq!(reply.read_u32(IFLA_NEW_NETNSID_ABSENT), Err(Errno::ENODATA));
}

/// `IFLA_COST`, which is not used.
const IFLA_COST_UNKNOWN: u16 = 8;
/// Exists, but not in this reply.
const IFLA_NEW_NETNSID_ABSENT: u16 = IFLA_EXT_MASK;

#[test]
fn message_address() {
    let rtnl = Netlink::open().unwrap();
    let mut m = Message::new_addr(&rtnl, RTM_GETADDR, LOOPBACK_IFINDEX, libc::AF_INET).unwrap();
    m.set_request_dump(true).unwrap();
    // Nothing if the loopback interface is down.
    if let Some(reply) = rtnl.call(&mut m, 0).unwrap() {
        reply.read_in_addr(IFA_LOCAL, libc::AF_INET).unwrap();
        reply.read_in_addr(IFA_ADDRESS, libc::AF_INET).unwrap();
        reply.read_string(IFA_LABEL).unwrap();
        reply.read_cache_info(IFA_CACHEINFO).unwrap();
        assert_eq!(
            reply.read_in_addr(IFA_LOCAL, libc::AF_INET6),
            Err(Errno::EIO)
        );
    }
}

#[test]
fn message_route() {
    let rtnl = Netlink::open().unwrap();
    let mut m =
        Message::new_route(&rtnl, RTM_NEWROUTE, libc::AF_INET, libc::RTPROT_STATIC).unwrap();
    m.append_in_addr(RTA_GATEWAY, LOCALHOST).unwrap();
    m.append_u32(RTA_OIF, 2).unwrap();

    m.rewind(&rtnl).unwrap();
    assert_eq!(m.read_in_addr(RTA_GATEWAY, libc::AF_INET), Ok(LOCALHOST));
    assert_eq!(m.read_u32(RTA_OIF), Ok(2));
    // It cannot be changed any more.
    assert_eq!(m.append_u32(RTA_OIF, 2), Err(Errno::EPERM));
}

#[test]
fn message_container() {
    let rtnl = Netlink::open().unwrap();
    let mut m = Message::new_link(&rtnl, RTM_NEWLINK, 0).unwrap();
    m.open_container(IFLA_LINKINFO).unwrap();
    assert_eq!(
        m.open_container_union(IFLA_INFO_DATA, "nonsense"),
        Err(Errno::EOPNOTSUPP)
    );
    m.open_container_union(IFLA_INFO_DATA, "vlan").unwrap();
    m.append_u16(IFLA_VLAN_ID, 100).unwrap();
    m.close_container().unwrap();
    m.close_container().unwrap();
    assert_eq!(m.close_container(), Err(Errno::EINVAL));

    m.rewind(&rtnl).unwrap();
    m.enter_container(IFLA_LINKINFO).unwrap();
    assert_eq!(m.read_string(IFLA_INFO_KIND).as_deref(), Ok("vlan"));
    m.enter_container(IFLA_INFO_DATA).unwrap();
    assert_eq!(m.read_u16(IFLA_VLAN_ID), Ok(100));
    m.exit_container().unwrap();
    assert_eq!(m.read_string(IFLA_INFO_KIND).as_deref(), Ok("vlan"));
    m.exit_container().unwrap();
    assert_eq!(m.read_u32(IFLA_LINKINFO), Err(Errno::EINVAL));
}

#[test]
fn dump_addresses() {
    let rtnl = Netlink::open().unwrap();
    let mut m = Message::new_addr(&rtnl, RTM_GETADDR, 0, libc::AF_UNSPEC).unwrap();
    m.set_request_dump(true).unwrap();
    for m in rtnl.call_dump(&mut m, 0).unwrap() {
        assert_eq!(m.message_type(), RTM_NEWADDR);
        assert!(m.addr_get_ifindex().unwrap() > 0);
        assert!(matches!(
            m.addr_get_family(),
            Ok(libc::AF_INET | libc::AF_INET6)
        ));
        m.addr_get_scope().unwrap();
        m.read_u32(IFA_FLAGS).unwrap();
    }
}

fn error_message(rtnl: &Netlink, error: i32) -> Message {
    let mut m = Message::new(rtnl, NLMSG_ERROR, 0).unwrap();
    m.put(16, error.to_ne_bytes());
    m
}

#[test]
fn sd_netlink_message_get_errno() {
    let rtnl = Netlink::open().unwrap();
    let m = error_message(&rtnl, -libc::ETIMEDOUT);
    assert!(m.is_error());
    assert_eq!(m.errno(), Err(Errno::ETIMEDOUT));
    // An acknowledgement.
    assert_eq!(error_message(&rtnl, 0).errno(), Ok(()));
}

#[test]
fn extended_acknowledgement() {
    let rtnl = Netlink::open().unwrap();

    for (request_size, flags) in [
        (16u32, 0),
        (16, NLM_F_CAPPED),
        (24, 0),
        (1000, NLM_F_CAPPED),
    ] {
        let mut m = error_message(&rtnl, -libc::EINVAL);
        m.set_flags(NLM_F_ACK_TLVS | flags).unwrap();
        m.put(20, request_size.to_ne_bytes());
        if request_size == 24 {
            // The rest of the request.
            m.append_data(1, &[0; 4]).unwrap();
        }
        m.append_string(NLMSGERR_ATTR_MSG, "No such thing").unwrap();
        m.rewind(&rtnl).unwrap();
        assert_eq!(
            m.read_string(NLMSGERR_ATTR_MSG).as_deref(),
            Ok("No such thing"),
            "{request_size}"
        );
        assert_eq!(m.errno(), Err(Errno::EINVAL));
    }

    // Sizes that make no sense.
    for request_size in [0, 15, u32::MAX] {
        let mut m = error_message(&rtnl, -libc::EINVAL);
        m.set_flags(NLM_F_ACK_TLVS).unwrap();
        m.put(20, request_size.to_ne_bytes());
        m.rewind(&rtnl).unwrap();
        assert_eq!(m.read_string(NLMSGERR_ATTR_MSG), Err(Errno::ENODATA));
    }
}

#[test]
fn kernel_errors_are_returned() {
    let rtnl = Netlink::open().unwrap();
    let mut m = Message::new_link(&rtnl, RTM_GETLINK, i32::MAX).unwrap();
    assert_eq!(rtnl.call(&mut m, 0).err(), Some(Errno::ENODEV));
    // A message is sent only once.
    assert_eq!(rtnl.call(&mut m, 0).err(), Some(Errno::EPERM));
    // The connection works afterwards.
    assert_eq!(
        rtnl_get_ifname(&mut Some(rtnl), LOOPBACK_IFINDEX).as_deref(),
        Ok("lo")
    );
}

/// The replies do not have to be read in the order of the requests.
#[test]
fn several_requests_at_once() {
    let rtnl = Netlink::open().unwrap();
    let serials: Vec<u32> = [RTM_GETLINK, RTM_GETADDR]
        .into_iter()
        .map(|t| {
            let mut m = match t {
                RTM_GETLINK => Message::new_link(&rtnl, t, LOOPBACK_IFINDEX),
                _ => Message::new_addr(&rtnl, t, 0, libc::AF_UNSPEC),
            }
            .unwrap();
            m.set_request_dump(t == RTM_GETADDR).unwrap();
            rtnl.send(&mut m).unwrap()
        })
        .collect();
    let addresses = rtnl.read(serials[1], 0).unwrap();
    assert!(addresses.iter().all(|m| m.message_type() == RTM_NEWADDR));
    assert_eq!(
        rtnl.read(serials[0], 0).unwrap()[0].message_type(),
        RTM_NEWLINK
    );
}

#[test]
fn message_array() {
    let genl = Netlink::open_genl().unwrap();
    let mut m = genl
        .genl_message_new(CTRL_GENL_NAME, CTRL_CMD_GETFAMILY)
        .unwrap();
    m.open_container(CTRL_ATTR_MCAST_GROUPS).unwrap();
    for i in 0..10 {
        m.open_array(i + 1).unwrap();
        m.append_u32(CTRL_ATTR_MCAST_GRP_ID, u32::from(i) + 1000)
            .unwrap();
        m.append_string(CTRL_ATTR_MCAST_GRP_NAME, &format!("hoge{}", i + 1000))
            .unwrap();
        m.close_container().unwrap();
    }
    m.open_array(11).unwrap();
    m.append_u32(CTRL_ATTR_MCAST_GRP_ID, 1).unwrap();
    m.cancel_array().unwrap();
    m.close_container().unwrap();

    m.rewind(&genl).unwrap();
    m.enter_container(CTRL_ATTR_MCAST_GROUPS).unwrap();
    assert_eq!(m.max_attribute(), 10);
    for i in 0..10 {
        m.enter_array(i + 1).unwrap();
        assert_eq!(m.read_u32(CTRL_ATTR_MCAST_GRP_ID), Ok(u32::from(i) + 1000));
        assert_eq!(
            m.read_string(CTRL_ATTR_MCAST_GRP_NAME),
            Ok(format!("hoge{}", i + 1000))
        );
        m.exit_container().unwrap();
    }
    m.exit_container().unwrap();
}

#[test]
fn message_strv() {
    let rtnl = Netlink::open().unwrap();
    let mut m = Message::new_link(&rtnl, RTM_NEWLINKPROP, 1).unwrap();
    let names: Vec<String> = (0..10).map(|i| format!("hoge{}", i + 1000)).collect();
    m.open_container(IFLA_PROP_LIST).unwrap();
    m.append_strv(IFLA_ALT_IFNAME, &names).unwrap();
    m.close_container().unwrap();

    m.rewind(&rtnl).unwrap();
    assert_eq!(m.read_strv(IFLA_PROP_LIST, IFLA_ALT_IFNAME), Ok(names));
    m.enter_container(IFLA_PROP_LIST).unwrap();
    assert_eq!(m.read_string(IFLA_ALT_IFNAME).as_deref(), Ok("hoge1009"));
    m.exit_container().unwrap();
}

#[test]
fn limits() {
    let rtnl = Netlink::open().unwrap();
    let mut m = Message::new_link(&rtnl, RTM_SETLINK, 1).unwrap();
    assert_eq!(
        m.append_string(IFLA_IFNAME, "0123456789abcdef"),
        Err(Errno::EINVAL)
    );
    assert_eq!(m.append_string(IFLA_IFNAME, "nul\0nul"), Err(Errno::EINVAL));
    m.append_string(IFLA_IFNAME, "0123456789abcde").unwrap();
    // Nothing is left behind by what does not fit.
    assert_eq!(m.append_data(IFLA_MAP, &[0; 5000]), Err(Errno::ENOBUFS));
    m.append_u32(IFLA_MTU, 1500).unwrap();
    m.rewind(&rtnl).unwrap();
    assert_eq!(m.read_data(IFLA_MAP), Err(Errno::ENODATA));
    assert_eq!(m.read_u32(IFLA_MTU), Ok(1500));

    let mut m = Message::new_route(&rtnl, RTM_NEWROUTE, libc::AF_INET, 0).unwrap();
    assert_eq!(m.route_set_dst_prefixlen(33), Err(Errno::ERANGE));
    m.route_set_dst_prefixlen(32).unwrap();
    assert_eq!(m.route_get_dst_prefixlen(), Ok(32));
    assert_eq!(m.link_get_ifindex(), Err(Errno::EINVAL));
    assert_eq!(
        Message::new_link(&rtnl, RTM_NEWROUTE, 1).err(),
        Some(Errno::EINVAL)
    );
}

/// Whatever is received must not be able to make us read elsewhere.
#[test]
fn broken_attributes() {
    let rtnl = Netlink::open().unwrap();
    let mut m = Message::new_link(&rtnl, RTM_NEWLINK, 1).unwrap();
    m.open_container(IFLA_LINKINFO).unwrap();
    m.append_string(IFLA_INFO_KIND, "vlan").unwrap();
    m.close_container().unwrap();
    m.append_data(IFLA_IFNAME, b"no NUL").unwrap();
    let good = m.data().to_vec();
    for i in 32..good.len() {
        for value in [0, 1, 3, 4, 5, 0x7f, 0x80, 0xff] {
            let mut data = good.clone();
            data[i] = value;
            let mut m = Message::new_received(&rtnl, &data, 0).unwrap();
            let _ = m.read_string(IFLA_IFNAME);
            if m.enter_container(IFLA_LINKINFO).is_ok() {
                let _ = m.read_string(IFLA_INFO_KIND);
                let _ = m.enter_container(IFLA_INFO_DATA);
            }
            for end in 32..data.len() {
                let _ = Message::new_received(&rtnl, &data[..end], 0)
                    .unwrap()
                    .read_string(IFLA_IFNAME);
            }
        }
    }
}

#[test]
fn genl() {
    let genl = Netlink::open_genl().unwrap();
    let m = genl
        .genl_message_new(CTRL_GENL_NAME, CTRL_CMD_GETFAMILY)
        .unwrap();
    assert_eq!(
        genl.genl_message_get_family_name(&m).as_deref(),
        Ok(CTRL_GENL_NAME)
    );
    assert_eq!(genl.genl_message_get_command(&m), Ok(CTRL_CMD_GETFAMILY));

    let rtnl = Netlink::open().unwrap();
    assert_eq!(
        rtnl.genl_message_new(CTRL_GENL_NAME, CTRL_CMD_GETFAMILY)
            .err(),
        Some(Errno::EINVAL)
    );

    if !may_change_kernel() {
        return;
    }
    for _ in 0..2 {
        let r = genl.genl_message_new("should-not-exist", CTRL_CMD_GETFAMILY);
        assert_eq!(r.err(), Some(Errno::EOPNOTSUPP));
    }
    // The kernel may or may not have them, and says the same when it is asked again.
    for name in [
        FOU_GENL_NAME,
        L2TP_GENL_NAME,
        MACSEC_GENL_NAME,
        NL80211_GENL_NAME,
        NETLBL_NLTYPE_UNLABELED_NAME,
    ] {
        let r = genl.genl_message_new(name, 0).map(|m| m.message_type());
        assert!(
            !matches!(r, Err(e) if e != Errno::EOPNOTSUPP),
            "{name}: {r:?}"
        );
        assert_eq!(genl.genl_message_new(name, 0).map(|m| m.message_type()), r);
    }
}

#[test]
fn resolve_names() {
    let mut rtnl = None;
    assert_eq!(
        rtnl_get_ifname(&mut rtnl, LOOPBACK_IFINDEX).as_deref(),
        Ok("lo")
    );
    assert!(rtnl.is_some());
    assert_eq!(rtnl_get_ifname(&mut rtnl, i32::MAX), Err(Errno::ENODEV));

    assert_eq!(rtnl_resolve_ifname(&mut rtnl, "lo"), Ok(LOOPBACK_IFINDEX));
    assert_eq!(rtnl_resolve_ifname(&mut rtnl, "1"), Err(Errno::ENODEV));
    assert_eq!(rtnl_resolve_interface(&mut rtnl, "1"), Ok(LOOPBACK_IFINDEX));
    assert_eq!(
        rtnl_resolve_interface(&mut rtnl, "lo"),
        Ok(LOOPBACK_IFINDEX)
    );
    // The kernel finds main names among the alternative ones, too.
    assert_eq!(
        rtnl_resolve_link_alternative_name(&mut rtnl, "lo"),
        Ok((LOOPBACK_IFINDEX, "lo".into()))
    );
    for name in ["", "no-such-interface", "a/b", "0", "-1", "4294967297"] {
        assert_eq!(
            rtnl_resolve_interface(&mut rtnl, name),
            Err(Errno::ENODEV),
            "{name}"
        );
    }

    let info = rtnl_get_link_info_full(&mut rtnl, LOOPBACK_IFINDEX).unwrap();
    assert_eq!((info.iftype, info.kind), (libc::ARPHRD_LOOPBACK, None));
    assert_eq!(
        info.flags & libc::IFF_LOOPBACK as u32,
        libc::IFF_LOOPBACK as u32
    );
}

#[test]
fn nothing_to_do() {
    let mut rtnl = None;
    assert_eq!(rtnl_set_link_name(&mut rtnl, 1, None, &[]), Ok(()));
    assert_eq!(
        rtnl_set_link_name(&mut rtnl, 1, Some("in/valid"), &[]),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        rtnl_append_link_alternative_names(&mut rtnl, 1, &[]),
        Ok(())
    );
    assert_eq!(
        rtnl_set_link_properties(&mut rtnl, 1, &LinkProperties::default()),
        Ok(())
    );
    assert_eq!(rtnl_rename_link(&mut rtnl, "a", "a"), Ok(()));
    // Not even a connection was opened.
    assert!(rtnl.is_none());
}

pub(crate) fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

/// Hexadecimal, without the serial.
fn dump(m: &Message) -> String {
    let mut data = m.data().to_vec();
    data[8..12].fill(0);
    hex(&data)
}

/// The file has what the C library makes of the same calls.
#[test]
fn messages_are_those_of_upstream() {
    let mut messages = Vec::new();
    let mut add = |name: &str, m: &Message| messages.push(format!("{name} {}", dump(m)));
    let rtnl = Netlink::open().unwrap();
    let genl = Netlink::open_genl().unwrap();

    let mut m = Message::new_link(&rtnl, RTM_NEWLINK, 0).unwrap();
    m.append_string(IFLA_IFNAME, "veth0").unwrap();
    m.append_ether_addr(IFLA_ADDRESS, &[1, 2, 3, 4, 5, 6])
        .unwrap();
    m.open_container(IFLA_LINKINFO).unwrap();
    m.open_container_union(IFLA_INFO_DATA, "veth").unwrap();
    m.open_container(VETH_INFO_PEER).unwrap();
    m.append_string(IFLA_IFNAME, "peer").unwrap();
    m.append_u32(IFLA_MTU, 1500).unwrap();
    m.close_container().unwrap();
    m.close_container().unwrap();
    m.close_container().unwrap();
    add("veth", &m);

    let mut m = Message::new_link(&rtnl, RTM_NEWLINKPROP, 7).unwrap();
    m.open_container(IFLA_PROP_LIST).unwrap();
    m.append_strv(IFLA_ALT_IFNAME, &["a", "ab", "abc", "abcd"])
        .unwrap();
    m.close_container().unwrap();
    add("altnames", &m);

    let mut m = Message::new_link(&rtnl, RTM_SETLINK, 7).unwrap();
    m.link_set_family(libc::AF_BRIDGE).unwrap();
    m.link_set_flags(1, 1).unwrap();
    m.open_container(IFLA_AF_SPEC).unwrap();
    m.append_u16(IFLA_BRIDGE_FLAGS, 1).unwrap();
    m.close_container().unwrap();
    add("bridge", &m);

    let mut m = Message::new_addr_update(&rtnl, 7, libc::AF_INET6).unwrap();
    m.addr_set_prefixlen(64).unwrap();
    m.addr_set_scope(253).unwrap();
    m.append_in_addr(IFA_LOCAL, IpAddr::V6(Ipv6Addr::LOCALHOST))
        .unwrap();
    m.append_cache_info(
        IFA_CACHEINFO,
        &IfaCacheinfo {
            preferred: 1,
            valid: 2,
            cstamp: 3,
            tstamp: 4,
        },
    )
    .unwrap();
    add("address", &m);

    let mut m = Message::new_route(&rtnl, RTM_NEWROUTE, libc::AF_INET, 4).unwrap();
    m.route_set_dst_prefixlen(24).unwrap();
    m.route_set_table(254).unwrap();
    m.route_set_type(1).unwrap();
    m.append_in_addr(RTA_DST, LOCALHOST).unwrap();
    m.open_container(RTA_METRICS).unwrap();
    m.append_u32(RTAX_MTU, 1400).unwrap();
    m.append_string(RTAX_CC_ALGO, "bbr").unwrap();
    m.close_container().unwrap();
    add("route", &m);

    let m = Message::new_nexthop(&rtnl, RTM_NEWNEXTHOP, libc::AF_INET, 4).unwrap();
    add("nexthop", &m);
    let mut m = Message::new_neigh(&rtnl, RTM_NEWNEIGH, 7, libc::AF_BRIDGE).unwrap();
    m.neigh_set_state(0x80).unwrap();
    m.neigh_set_flags(2).unwrap();
    add("neighbor", &m);
    let mut m = Message::new_addrlabel(&rtnl, RTM_NEWADDRLABEL, 7, libc::AF_INET6).unwrap();
    m.addrlabel_set_prefixlen(64).unwrap();
    add("label", &m);
    let mut m = Message::new_routing_policy_rule(&rtnl, RTM_NEWRULE, libc::AF_INET).unwrap();
    m.routing_policy_rule_set_src_prefixlen(8).unwrap();
    m.routing_policy_rule_set_table(7).unwrap();
    m.routing_policy_rule_set_action(1).unwrap();
    m.routing_policy_rule_set_flags(2).unwrap();
    m.append_u64(FRA_TUN_ID, 0x0102_0304_0506_0708).unwrap();
    add("rule", &m);
    let mut m = Message::new_traffic_control(&rtnl, RTM_NEWQDISC, 7, 0x10000, 0xffff_ffff).unwrap();
    m.open_container_union(TCA_OPTIONS, "cake").unwrap();
    m.append_s32(TCA_CAKE_OVERHEAD, -7).unwrap();
    m.close_container().unwrap();
    add("qdisc", &m);
    add("mdb", &Message::new_mdb(&rtnl, RTM_NEWMDB, 7).unwrap());
    add("nsid", &Message::new_nsid(&rtnl, RTM_NEWNSID).unwrap());

    let mut m = genl
        .genl_message_new(CTRL_GENL_NAME, CTRL_CMD_GETFAMILY)
        .unwrap();
    m.append_string(CTRL_ATTR_FAMILY_NAME, "nl80211").unwrap();
    add("genl", &m);

    assert_eq!(
        messages,
        include_str!("tests/messages.txt")
            .lines()
            .collect::<Vec<_>>()
    );
}

#[test]
fn socket_addresses() {
    let genl = Netlink::open_genl().unwrap();
    let mut m = Message::new_full(&genl, 0x10, 0, &GENL_WIREGUARD, 4);
    m.open_container(WGDEVICE_A_PEERS).unwrap();
    m.append_sockaddr(WGPEER_A_ENDPOINT, SocketAddr::new(LOCALHOST, 51820))
        .unwrap();
    m.append_sockaddr(WGPEER_A_ENDPOINT, "[::1%3]:51820".parse().unwrap())
        .unwrap();
    m.close_container().unwrap();
    assert_eq!(
        dump(&m)[48..],
        "140004000200ca6c7f0000010000000000000000\
         200004000a00ca6c000000000000000000000000000000000000000103000000"[..]
    );
}

#[test]
fn rtnl_set_link_names() {
    if !in_own_network("tests::rtnl_set_link_names") {
        return;
    }
    let nl = Netlink::open().unwrap();
    let mut m = Message::new_link(&nl, RTM_NEWLINK, 0).unwrap();
    m.append_string(IFLA_IFNAME, "test-netlink").unwrap();
    m.open_container(IFLA_LINKINFO).unwrap();
    m.append_string(IFLA_INFO_KIND, "dummy").unwrap();
    m.close_container().unwrap();
    match nl.call(&mut m, 0) {
        Err(e @ (Errno::EPERM | Errno::EOPNOTSUPP)) => {
            println!("cannot create a dummy interface, skipping: {e}");
            return;
        }
        r => r.unwrap(),
    };

    struct Dummy(i32);
    impl Drop for Dummy {
        fn drop(&mut self) {
            let nl = Netlink::open().unwrap();
            nl.call(&mut Message::new_link(&nl, RTM_DELLINK, self.0).unwrap(), 0)
                .unwrap();
        }
    }
    let rtnl = &mut Some(nl);
    let Dummy(ifindex) = &Dummy(rtnl_resolve_ifname(rtnl, "test-netlink").unwrap());
    let ifindex = *ifindex;

    // If the name is an alternative name that is too long for a main one, it stays an alternative name.
    match rtnl_set_link_alternative_names(
        rtnl,
        ifindex,
        &["testlongalternativename", "test-shortname"],
    ) {
        Err(e @ (Errno::EPERM | Errno::EOPNOTSUPP)) => {
            println!("cannot set alternative names, skipping: {e}");
            return;
        }
        r => r.unwrap(),
    }
    let altnames = |rtnl: &mut Option<Netlink>| {
        let mut names = rtnl_get_link_alternative_names(rtnl, ifindex).unwrap();
        names.sort();
        names
    };
    assert_eq!(
        altnames(rtnl),
        ["test-shortname", "testlongalternativename"]
    );
    assert_eq!(
        rtnl_set_link_name(rtnl, ifindex, Some("testlongalternativename"), &[]),
        Err(Errno::EINVAL)
    );

    let names = [
        "testlongalternativename",
        "test-shortname",
        "test-additional-name",
    ]
    .map(String::from);
    rtnl_set_link_name(rtnl, ifindex, Some("test-shortname"), &names).unwrap();
    assert_eq!(
        altnames(rtnl),
        ["test-additional-name", "testlongalternativename"]
    );

    rtnl_delete_link_alternative_names(rtnl, ifindex, &["testlongalternativename"]).unwrap();
    assert_eq!(altnames(rtnl), ["test-additional-name"]);
    let resolve =
        |rtnl: &mut Option<Netlink>, name| rtnl_resolve_link_alternative_name(rtnl, name).unwrap();
    assert_eq!(
        resolve(rtnl, "test-additional-name"),
        (ifindex, "test-shortname".into())
    );

    rtnl_rename_link(rtnl, "test-shortname", "test-shortname").unwrap();
    rtnl_rename_link(rtnl, "test-shortname", "test-shortname2").unwrap();
    rtnl_rename_link(&mut None, "test-shortname2", "test-shortname3").unwrap();
    assert_eq!(
        resolve(rtnl, "test-additional-name"),
        (ifindex, "test-shortname3".into())
    );
    assert_eq!(
        resolve(rtnl, "test-shortname3"),
        (ifindex, "test-shortname3".into())
    );

    let p = LinkProperties {
        alias: Some("an alias"),
        hw_addr: HwAddrData::new(&[2, 0, 0, 0, 0, 1]).unwrap(),
        mtu: 1400,
        txqueuelen: Some(0),
        ..Default::default()
    };
    rtnl_set_link_properties(rtnl, ifindex, &p).unwrap();
    let info = rtnl_get_link_info_full(rtnl, ifindex).unwrap();
    assert_eq!(
        (info.hw_addr, info.kind.as_deref()),
        (p.hw_addr, Some("dummy"))
    );
}

/// Lists the attributes like the C program that made the file, every set only once.
struct PolicyDump {
    lines: Vec<String>,
    seen: Vec<(*const PolicySet, String)>,
}

impl PolicyDump {
    fn policy(&mut self, path: &str, policy: Policy) {
        match policy {
            Policy::String(size) => self.lines.push(format!("{path} String({size})")),
            Policy::Nested(set, size) => {
                self.lines.push(format!("{path} Nested({size})"));
                self.set(path, set);
            }
            Policy::NestedUnionByString(sets) => {
                self.lines
                    .push(format!("{path} ByString({})", sets.match_attribute));
                for (name, set) in sets.elements {
                    self.set(&format!("{path}/{name}"), set);
                }
            }
            Policy::NestedUnionByFamily(sets) => {
                self.lines.push(format!("{path} ByFamily"));
                for (family, set) in sets.0 {
                    self.set(&format!("{path}/{family}"), set);
                }
            }
            other => {
                let name = match other {
                    Policy::Binary => "Binary",
                    Policy::Flag => "Flag",
                    Policy::U8 => "U8",
                    Policy::U16 => "U16",
                    Policy::U32 => "U32",
                    Policy::U64 => "U64",
                    Policy::S8 => "S8",
                    Policy::S16 => "S16",
                    Policy::S32 => "S32",
                    Policy::S64 => "S64",
                    Policy::InAddr => "InAddr",
                    Policy::EtherAddr => "EtherAddr",
                    Policy::CacheInfo => "CacheInfo",
                    _ => "Sockaddr",
                };
                self.lines.push(format!("{path} {name}"));
            }
        }
    }

    fn set(&mut self, path: &str, set: &'static PolicySet) {
        if set.0.is_empty() {
            return;
        }
        if let Some((_, first)) = self.seen.iter().find(|s| std::ptr::eq(s.0, set)) {
            self.lines.push(format!("{path} = {first}"));
            return;
        }
        self.seen.push((set, path.into()));
        let mut policies = set.0.to_vec();
        policies.sort_by_key(|p| p.0);
        for (attr_type, policy) in policies {
            self.policy(&format!("{path}/{attr_type}"), policy);
        }
    }
}

#[test]
fn policies_are_those_of_upstream() {
    let mut dump = PolicyDump {
        lines: Vec::new(),
        seen: Vec::new(),
    };
    type GetPolicy = fn(u16) -> Option<Policy>;
    let get: [(&str, GetPolicy); 4] = [
        ("rtnl", |t| RTNL.get(t)),
        ("nfnl", nfnl_get_policy),
        ("sock_diag request", |t| sdnl_get_policy(t, NLM_F_REQUEST)),
        ("sock_diag", |t| sdnl_get_policy(t, 0)),
    ];
    for (protocol, get) in get {
        for (t, policy) in (16..=u16::MAX).filter_map(|t| Some((t, get(t)?))) {
            dump.policy(&format!("{protocol}/{t}"), policy);
        }
    }
    for (name, set) in GENL {
        dump.set(name, set);
    }
    assert_eq!(
        dump.lines,
        include_str!("tests/policies.txt")
            .lines()
            .collect::<Vec<_>>()
    );
}

/// Of several failures the first one that upstream checks for is returned.
#[test]
fn sealed_messages_are_not_changed() {
    let rtnl = Netlink::open().unwrap();
    let mut m = Message::new_link(&rtnl, RTM_NEWLINK, 1).unwrap();
    // Also if there is nothing to append.
    assert_eq!(m.append_strv::<&str>(IFLA_MTU, &[]), Err(Errno::EINVAL));
    m.rewind(&rtnl).unwrap();
    assert_eq!(m.append_u8(IFLA_MTU, 1), Err(Errno::EPERM));
    assert_eq!(m.append_string(IFLA_COST_UNKNOWN, ""), Err(Errno::EPERM));
    assert_eq!(m.append_strv::<&str>(IFLA_IFNAME, &[]), Err(Errno::EPERM));
    assert_eq!(
        m.append_hw_addr(IFLA_MTU, &HwAddrData::default()),
        Err(Errno::EPERM)
    );
    assert_eq!(m.open_container(IFLA_MTU), Err(Errno::EPERM));
    assert_eq!(m.open_container_union(IFLA_MTU, ""), Err(Errno::EPERM));
    assert_eq!(m.open_array(1), Err(Errno::EPERM));
    assert_eq!(m.cancel_array(), Err(Errno::EPERM));
    assert_eq!(m.close_container(), Err(Errno::EPERM));
    assert_eq!(rtnl.send(&mut m), Err(Errno::EPERM));
}

#[test]
fn structures() {
    let rtnl = Netlink::open().unwrap();
    let mut m = Message::new_routing_policy_rule(&rtnl, RTM_NEWRULE, libc::AF_INET).unwrap();
    m.append_data(FRA_SPORT_RANGE, &[1, 2, 3, 4]).unwrap();
    m.rewind(&rtnl).unwrap();
    assert_eq!(m.read(FRA_SPORT_RANGE), Ok([1, 2, 3, 4]));
    assert_eq!(m.read(FRA_SPORT_RANGE), Ok([1, 2, 3, 4, 0, 0]));
    assert_eq!(m.read::<3>(FRA_SPORT_RANGE), Err(Errno::ENOBUFS));
    assert_eq!(m.read::<3>(FRA_DPORT_RANGE), Err(Errno::ENODATA));
}

#[test]
fn several_messages_at_once() {
    let rtnl = Netlink::open().unwrap();
    let mut messages =
        [i32::MAX, LOOPBACK_IFINDEX].map(|i| Message::new_link(&rtnl, RTM_GETLINK, i).unwrap());
    let serials = rtnl.sendv(&mut messages).unwrap();
    assert_eq!(
        rtnl.read(serials[1], 0).unwrap()[0].link_get_ifindex(),
        Ok(LOOPBACK_IFINDEX)
    );
    assert_eq!(rtnl.read(serials[0], 0).err(), Some(Errno::ENODEV));
    assert_eq!(rtnl.sendv(&mut messages), Err(Errno::EPERM));
    assert_eq!(rtnl.sendv(&mut []), Err(Errno::EINVAL));
}

/// `struct rtnexthop` with attributes behind it, as in [`RTA_MULTIPATH`].
#[test]
fn attributes_outside_of_messages() {
    let via = RouteVia("fe80::1".parse().unwrap());
    let mut rta = vec![7; 8];
    rtattr_append_attribute(&mut rta, RTA_VIA, &via.to_bytes()).unwrap();
    rtattr_append_attribute(&mut rta, RTA_GATEWAY, &[1, 2, 3, 4]).unwrap();
    assert_eq!(rta.len(), 8 + 24 + 8);
    assert_eq!(
        hex(&rta[8..]),
        "160012000a00fe8000000000000000000000000000010000\
         0800050001020304"
    );
    let attributes: Vec<_> = rtattr_iter(&rta[8..]).collect();
    assert_eq!(
        attributes,
        [(RTA_VIA, &via.to_bytes()[..]), (RTA_GATEWAY, &[1, 2, 3, 4])]
    );
    assert_eq!(rtattr_iter(&rta[8..30]).count(), 1);
    assert_eq!(rtattr_iter(&rta[8..29]).count(), 0);
    assert_eq!(rtattr_iter(&[0; 100]).count(), 0);

    assert_eq!(RouteVia::from_bytes(via.to_bytes()), Ok(via));
    assert_eq!(
        RouteVia::from_bytes(RouteVia(LOCALHOST).to_bytes()),
        Ok(RouteVia(LOCALHOST))
    );
    assert_eq!(
        RouteVia::from_bytes([0; RouteVia::SIZE]),
        Err(Errno::EAFNOSUPPORT)
    );

    // The one that this becomes part of has a header, too.
    let mut rta = vec![0; 4084];
    assert_eq!(
        rtattr_append_attribute(&mut rta, 1, &[0; 5]),
        Err(Errno::ENOBUFS)
    );
    rtattr_append_attribute(&mut rta, 1, &[0; 4]).unwrap();
    assert_eq!(rta.len(), 4092);
}

#[test]
fn sock_diag_unix() {
    // Asking loads the module.
    if !std::path::Path::new("/sys/module/unix_diag").exists() && !may_change_kernel() {
        return;
    }
    let nl = Netlink::open_sock_diag().unwrap();
    let fd = socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0).unwrap();
    let name = socket_autobind(fd.as_fd()).unwrap();
    nix::sys::socket::listen(&fd, nix::sys::socket::Backlog::new(123).unwrap()).unwrap();
    let inode = std::fs::File::from(fd.try_clone().unwrap())
        .metadata()
        .unwrap()
        .ino();
    let cookie = socket_get_cookie(fd.as_fd()).unwrap();

    let show = UDIAG_SHOW_NAME | UDIAG_SHOW_RQLEN;
    let reply = match nl.call(
        &mut Message::new_unix_diag(&nl, inode, cookie, show).unwrap(),
        0,
    ) {
        Err(Errno::ENOENT) => {
            println!("CONFIG_UNIX_DIAG is off, skipping");
            return;
        }
        r => r.unwrap().unwrap(),
    };
    let expected = UnixDiagMsg {
        family: libc::AF_UNIX as u8,
        socket_type: libc::SOCK_STREAM as u8,
        // TCP_LISTEN
        state: 10,
        ino: inode as u32,
        cookie: [cookie as u32, (cookie >> 32) as u32],
    };
    assert_eq!(reply.get_unix_diag(), Ok(expected));
    // The second number is the backlog.
    assert_eq!(
        reply.read::<8>(UNIX_DIAG_RQLEN).unwrap()[4..],
        123u32.to_ne_bytes()
    );
    // Not NUL-terminated, but beginning with one, since it is abstract.
    assert_eq!(
        reply.read_data(UNIX_DIAG_NAME),
        Ok(name.replacen('@', "\0", 1).as_bytes())
    );

    let sockets = nl
        .call_dump(
            &mut Message::new_unix_diag_dump(&nl, 1 << 10, show).unwrap(),
            0,
        )
        .unwrap();
    assert!(sockets.iter().any(|m| m.get_unix_diag() == Ok(expected)));
    assert!(
        sockets
            .iter()
            .all(|m| m.get_unix_diag().unwrap().state == 10)
    );
}
