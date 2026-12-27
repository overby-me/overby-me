//! What of test-network.c is not in the modules that it is about.

use libsystemd_network::network_internal::{deserialize_in_addrs, deserialize_in6_addrs};
use sd_basic::socket_netlink::rtnl_resolve_interface;
use sd_netlink::netlink_types_rtnl::RTM_GETLINK;

use super::*;
use crate::netdev::vrf::{Vrf, config_parse_vrf_table};
use crate::netdev::{NetDevData, NetDevParser};
use crate::networkd_queue::manager_queue_request_full;
use crate::networkd_route_util::config_parse_route_table_names;

#[test]
fn deserialize_in_addr() {
    let addresses =
        "192.168.0.1 0:0:0:0:0:FFFF:204.152.189.116 192.168.0.2 ::1 192.168.0.3 1:0:0:0:0:0:0:8";
    let v4: Vec<Ipv4Addr> = ["192.168.0.1", "192.168.0.2", "192.168.0.3"]
        .map(|a| a.parse().unwrap())
        .into();
    let v6: Vec<Ipv6Addr> = ["::ffff:204.152.189.116", "::1", "1::8"]
        .map(|a| a.parse().unwrap())
        .into();
    assert_eq!(deserialize_in_addrs(addresses), Ok(v4));
    assert_eq!(deserialize_in6_addrs(addresses), Ok(v6));
}

#[test]
fn vrf_table() {
    let mut m = manager_new(true).unwrap();
    config_parse_route_table_names(&context("RouteTable", "vrf-test:1234"), &mut m).unwrap();
    let mut p = NetDevParser {
        m: &m,
        conditions: Vec::new(),
        description: None,
        ifname: None,
        kind: Some(NetDevKind::Vrf),
        hw_addr: None,
        mtu: 0,
        data: NetDevData::Vrf(Vrf::default()),
    };
    for (rvalue, table) in [
        ("default", 253),
        ("vrf-test", 1234),
        ("5678", 5678),
        ("no-such-table", 5678),
    ] {
        config_parse_vrf_table(&context("Table", rvalue), &mut p).unwrap();
        assert_eq!(p.data.vrf_mut().unwrap().table, table, "{rvalue}");
    }
}

/// Asks the kernel about the loopback interface, and changes nothing.
fn request_netlink_handler_one(detach: bool) {
    let mut m = manager_new(true).unwrap();
    let rtnl = EventNetlink::new(Netlink::open().unwrap());
    let counter = Counter::default();
    let called = Rc::new(Cell::new(false));

    let c = Rc::clone(&called);
    let (new, req) = manager_queue_request_full(
        &mut m,
        RequestType::AddressLabel,
        RequestObject::None,
        |_, _| unreachable!(),
        Some(&counter),
        Some(Rc::new(move |_, _, req| {
            assert!(req.link().is_none());
            c.set(true);
            Ok(())
        })),
    )
    .unwrap();
    assert!(new);
    assert_eq!(counter.get(), 1);

    let ifindex = rtnl_resolve_interface("lo").unwrap();
    let mut message = Message::new_link(&rtnl, RTM_GETLINK, ifindex).unwrap();
    request_call_netlink_async(&rtnl, &mut message, &req).unwrap();
    assert_eq!(rtnl.reply_callback_count(), 1);
    if detach {
        request_detach(&mut m, &req);
        // It counts until the last reference is gone, which in C is that of the queue.
        drop(req);
        assert_eq!((counter.get(), rtnl.reply_callback_count()), (0, 0));
    }

    rtnl.wait(0).unwrap();
    assert!(rtnl.process(&mut m).unwrap());
    assert_eq!(called.get(), !detach);
    assert_eq!((counter.get(), rtnl.reply_callback_count()), (0, 0));
    assert!(m.request_queue.list().is_empty());
}

#[test]
fn request_netlink_handler_called() {
    request_netlink_handler_one(false);
}

#[test]
fn request_netlink_handler_detached() {
    request_netlink_handler_one(true);
}

/// For a virtual machine: the kernel may load modules for what is asked here.
#[test]
fn enumerate() {
    if !sd_netlink::testing::may_change_kernel() {
        return;
    }
    let mut m = manager_new(true).unwrap();
    crate::networkd_manager::manager_setup(&mut m).unwrap();
    crate::networkd_manager::manager_load_config(&mut m).unwrap();
    crate::networkd_manager::manager_enumerate(&mut m).unwrap();
    assert!(!m.links_by_index.is_empty());
}
