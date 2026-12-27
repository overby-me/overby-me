use super::*;
use crate::networkd_manager::manager_new;
use crate::test_util::{
    MAC, in_own_network, ip, manager_with_dummy, new_link, parse_network, run_until,
};

#[test]
fn sections() {
    let m = manager_new(true).unwrap();
    let mut network = parse_network(
        &m,
        "[Neighbor]
Address=10.0.0.22
LinkLayerAddress=10.65.223.239

[Neighbor]
Address=2001:db8:0:f102::17
LinkLayerAddress=2a00:ffde:4567:edde::4988

[Neighbor]
Address=10.0.0.23
MACAddress=00:00:00:00:00:01

[Neighbor]
LinkLayerAddress=00:00:00:00:00:02

[Neighbor]
Address=10.0.0.24

[Neighbor]
Address=10.0.0.25
LinkLayerAddress=foo
LinkLayerAddress=00:00:00:00:00:03

[Neighbor]
Address=10.0.0.23
LinkLayerAddress=00:00:00:00:00:04
",
    );
    network_drop_invalid_neighbors(&mut network).unwrap();
    let neighbors = network.neighbors_by_section.values();
    let neighbors = neighbors.map(|n| {
        (
            n.dst_addr_to_string(),
            hw_addr_to_string(&n.ll_addr.borrow()),
        )
    });
    let expected = [
        ("10.0.0.22", "0a:41:df:ef"),
        (
            "2001:db8:0:f102::17",
            "2a:00:ff:de:45:67:ed:de:00:00:00:00:00:00:49:88",
        ),
        // The last one for this address.
        ("10.0.0.23", "00:00:00:00:00:04"),
    ];
    assert_eq!(
        neighbors.collect::<Vec<_>>(),
        expected.map(|(a, l)| (a.to_owned(), l.to_owned()))
    );
}

#[test]
fn notifications() {
    let mut m = manager_new(true).unwrap();
    let network = parse_network(&m, "");
    let link = new_link(&mut m, 99, "dummy98", network);
    let nl = Netlink::open().unwrap();
    let message = |message_type, state, mac: Option<EtherAddr>| {
        let mut message = Message::new_neigh(&nl, message_type, 99, AF_INET).unwrap();
        message.neigh_set_state(state).unwrap();
        message
            .append_in_addr(NDA_DST, Ipv4Addr::new(10, 0, 0, 1).into())
            .unwrap();
        if let Some(mac) = mac {
            message.append_ether_addr(NDA_LLADDR, &mac).unwrap();
        }
        message.rewind(&nl).unwrap();
        message
    };

    // Those that the kernel found out itself are none of our business.
    assert_eq!(
        manager_rtnl_process_neighbor(&mut m, &mut message(RTM_NEWNEIGH, 2, Some(MAC))),
        Ok(false)
    );
    assert!(link.neighbors().is_empty());

    assert_eq!(
        manager_rtnl_process_neighbor(&mut m, &mut message(RTM_NEWNEIGH, NUD_PERMANENT, Some(MAC))),
        Ok(true)
    );
    let neighbors = link.neighbors();
    let [n] = &neighbors[..] else {
        panic!("one neighbor expected")
    };
    assert!(n.exists() && n.source.get() == NetworkConfigSource::Foreign);
    assert_eq!(n.ll_addr.borrow().ether(), Some(MAC));

    // The object stays the same.
    let other_mac = [2; 6];
    let mut update = message(RTM_NEWNEIGH, NUD_PERMANENT, Some(other_mac));
    assert_eq!(manager_rtnl_process_neighbor(&mut m, &mut update), Ok(true));
    assert_eq!(
        (link.neighbors().len(), n.ll_addr.borrow().ether()),
        (1, Some(other_mac))
    );

    assert_eq!(
        manager_rtnl_process_neighbor(&mut m, &mut message(RTM_DELNEIGH, NUD_PERMANENT, None)),
        Ok(false)
    );
    assert!(link.neighbors().is_empty() && !n.exists());
}

#[test]
fn static_neighbors() {
    if !in_own_network("networkd_neighbor::tests::static_neighbors") {
        return;
    }
    let (mut m, link) = manager_with_dummy(
        "[Neighbor]
Address=192.168.10.1
LinkLayerAddress=00:00:5e:00:02:65

[Neighbor]
Address=2004:da8:1::1
LinkLayerAddress=00:00:5e:00:02:66

[Neighbor]
# It is no ethernet address.
Address=10.0.0.22
LinkLayerAddress=10.65.223.239
",
    );
    link_request_static_neighbors(&mut m, &link).unwrap();
    assert_eq!(link.static_neighbor_messages.get(), 2);
    let l = Rc::clone(&link);
    run_until(&mut m, |_| {
        l.static_neighbors_configured.get() && l.neighbors().len() == 2
    });
    assert!(
        link.neighbors()
            .iter()
            .all(|n| n.source.get() == NetworkConfigSource::Static && n.exists())
    );

    let output = ip(&["neighbor", "show", "dev", "dummy98"]);
    println!("{output}");
    assert!(output.contains("192.168.10.1 lladdr 00:00:5e:00:02:65 PERMANENT"));
    assert!(output.contains("2004:da8:1::1 lladdr 00:00:5e:00:02:66 PERMANENT"));

    link_drop_static_neighbors(&mut m, &link).unwrap();
    run_until(&mut m, |_| {
        !ip(&["neighbor", "show", "dev", "dummy98"]).contains("PERMANENT")
    });
    // The kernel announces them as failed, not as permanent, so that they stay, as in C.
    assert!(link.neighbors().iter().all(|n| !n.exists()));
}
