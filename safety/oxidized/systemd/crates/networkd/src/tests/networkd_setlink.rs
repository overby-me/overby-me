//! What is requested, and the messages for it.

use sd_basic::ether_addr_util::parse_hw_addr;
use sd_netlink::linux::ARPHRD_ETHER;

use super::*;
use crate::netdev::bridge::MulticastRouter;
use crate::networkd_network::network_new;
use crate::networkd_route::tests::{add_link, manager, received};

fn link_with(m: &mut Manager, change: impl FnOnce(&mut Network)) -> (Rc<Link>, Rc<Network>) {
    let mut network = network_new(m, "test.network", "test");
    network.arp = Some(false);
    change(&mut network);
    let network = Rc::new(network);
    (add_link(m, 5, "test0", Some(Rc::clone(&network))), network)
}

fn requested(m: &Manager) -> Vec<(RequestType, u32)> {
    m.request_queue
        .iter()
        .map(|req| (req.request_type, req.value.get()))
        .collect()
}

/// The message that the only request would send.
fn message(m: &Manager, link: &Rc<Link>, network: &Network) -> Message {
    let requests = m.request_queue.list();
    assert_eq!(requests.len(), 1);
    received(|nl| {
        let mut message = Message::new_link(nl, RTM_SETLINK, link.ifindex)?;
        link_configure_fill_message(link, network, &mut message, &requests[0])?;
        Ok(message)
    })
}

#[test]
fn only_what_is_set_is_requested() {
    let mut m = manager();
    let (link, _) = link_with(&mut m, |n| n.arp = None);
    link_request_to_set_bond(&mut m, &link).unwrap();
    link_request_to_set_bridge(&mut m, &link).unwrap();
    link_request_to_set_bridge_vlan(&mut m, &link).unwrap();
    link_request_to_set_can(&mut m, &link).unwrap();
    link_request_to_set_group(&mut m, &link).unwrap();
    link_request_to_set_mac(&mut m, &link, true).unwrap();
    link_request_to_set_ipoib(&mut m, &link).unwrap();
    link_request_to_set_master(&mut m, &link).unwrap();
    link_request_to_set_mtu(&mut m, &link, 0).unwrap();
    assert_eq!(requested(&m), []);
    assert!(link.master_set.get());
}

#[test]
fn the_last_mtu_counts() {
    let mut m = manager();
    let (link, network) = link_with(&mut m, |n| n.mtu = 1400);
    link_configure_mtu(&mut m, &link).unwrap();
    link_request_to_set_mtu(&mut m, &link, 1300).unwrap();
    assert_eq!(requested(&m), [(RequestType::SetLinkMtu, 1300)]);
    assert_eq!(link.set_link_messages.get(), 1);
    assert_eq!(message(&m, &link, &network).read_u32(IFLA_MTU), Ok(1300));
}

#[test]
fn a_new_mac_address_has_two_attempts() {
    let mut m = manager();
    let hw_addr = parse_hw_addr("02:00:00:00:00:01").unwrap();
    let (link, network) = link_with(&mut m, |n| n.hw_addr = Some(hw_addr.clone()));
    *link.hw_addr.borrow_mut() = parse_hw_addr("02:00:00:00:00:02").unwrap();
    link_request_to_set_mac(&mut m, &link, true).unwrap();
    assert_eq!(
        message(&m, &link, &network).read_hw_addr(IFLA_ADDRESS),
        Ok(hw_addr)
    );

    // As long as the first one is in the queue there is no second one.
    link_request_to_set_mac(&mut m, &link, false).unwrap();
    assert_eq!(requested(&m), [(RequestType::SetLinkMac, 0)]);
    let first = m.request_queue.list().remove(0);
    request_detach(&mut m, &first);
    link_request_to_set_mac(&mut m, &link, false).unwrap();
    assert_eq!(
        requested(&m),
        [(RequestType::SetLinkMac, MAC_SECOND_ATTEMPT)]
    );
}

#[test]
fn flags() {
    let mut m = manager();
    let (link, network) = link_with(&mut m, |n| {
        n.multicast = Some(true);
        n.promiscuous = Some(false);
    });
    link_request_to_set_flags(&mut m, &link).unwrap();
    let message = message(&m, &link, &network);
    assert_eq!(message.link_get_flags(), Ok(IFF_NOARP | IFF_MULTICAST));
    // ifi_change, behind the header and three other fields
    assert_eq!(
        message.data()[28..32],
        (IFF_NOARP | IFF_MULTICAST | IFF_PROMISC).to_ne_bytes()
    );
}

#[test]
fn bridge_port() {
    let mut m = manager();
    let (link, network) = link_with(&mut m, |n| {
        n.keep_master = true;
        n.use_bpdu = Some(true);
        n.allow_port_to_be_root = Some(false);
        n.hairpin = Some(true);
        n.cost = 7;
        n.multicast_router = Some(MulticastRouter::Permanent);
    });
    // The master is a bridge that is not ours.
    let bridge = crate::networkd_link::link_alloc(
        6,
        ARPHRD_ETHER,
        "br0",
        Some("bridge".into()),
        String::new(),
    );
    m.links_by_index.insert(6, Rc::new(bridge));
    link_request_to_set_bridge(&mut m, &link).unwrap();
    assert_eq!(requested(&m), []);
    link.master_ifindex.set(6);
    link_request_to_set_bridge(&mut m, &link).unwrap();

    let mut message = message(&m, &link, &network);
    assert_eq!(message.link_get_family(), Ok(libc::AF_BRIDGE));
    message.enter_container(IFLA_PROTINFO).unwrap();
    assert_eq!(message.read_u8(IFLA_BRPORT_GUARD), Ok(0));
    assert_eq!(message.read_u8(IFLA_BRPORT_PROTECT), Ok(1));
    assert_eq!(message.read_u8(IFLA_BRPORT_MODE), Ok(1));
    assert_eq!(message.read_u32(IFLA_BRPORT_COST), Ok(7));
    assert_eq!(message.read_u8(IFLA_BRPORT_MULTICAST_ROUTER), Ok(2));
    assert_eq!(message.read_u16(IFLA_BRPORT_PRIORITY), Err(Errno::ENODATA));
    assert_eq!(message.read_u8(IFLA_BRPORT_ISOLATED), Err(Errno::ENODATA));
}

#[test]
fn unsetting_the_master() {
    let mut m = manager();
    let (link, network) = link_with(&mut m, |_| {});
    link.master_ifindex.set(6);
    link_request_to_set_master(&mut m, &link).unwrap();
    assert!(!link.master_set.get());
    let req = m.request_queue.list().remove(0);
    assert_eq!(
        link_is_ready_to_set_link(&mut m, &link, &network, &req),
        Ok(true)
    );
    assert_eq!(message(&m, &link, &network).read_u32(IFLA_MASTER), Ok(0));

    // Somebody else did it meanwhile.
    link.master_ifindex.set(0);
    assert_eq!(link_process_set_link(&mut m, &req, &link), Ok(true));
    assert!(link.master_set.get() && !req.waiting_reply());
}

#[test]
fn activation_waits_for_what_is_set_before() {
    let mut m = manager();
    let (link, _) = link_with(&mut m, |n| n.group = Some(1));
    link_request_to_set_group(&mut m, &link).unwrap();
    link_request_to_activate(&mut m, &link).unwrap();
    assert_eq!(
        requested(&m).iter().map(|r| r.0).collect::<Vec<_>>(),
        [RequestType::SetLinkGroup, RequestType::ActivateLink]
    );
    assert!(!link.activated.get() && !link_is_ready_to_activate(&m, &link, false));
    let first = m.request_queue.list().remove(0);
    request_detach(&mut m, &first);
    drop(first);
    assert!(link_is_ready_to_activate(&m, &link, false));
}
