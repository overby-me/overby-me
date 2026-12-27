use super::*;
use crate::networkd_address::address_section_verify;
use crate::networkd_dhcp_server::tests::{add_link, settings};
use crate::networkd_manager::manager_new;

fn adjust(m: &Manager, text: &str) -> Network {
    let mut network = settings(m, text);
    network
        .addresses_by_section
        .values_mut()
        .for_each(|a| address_section_verify(Rc::get_mut(a).unwrap()).unwrap());
    network_adjust_dhcp_relay(m, &mut network);
    network
}

#[test]
fn agent_address() {
    let m = &mut manager_new(true).unwrap();
    let text = "[Network]\nDHCPRelay=downstream\nAddress=127.0.0.2/8\nAddress=169.254.1.1/16\nAddress=192.0.2.1/24\n";

    // There is no server yet.
    assert_eq!(adjust(m, text).dhcp_relay_interface_mode, None);
    m.dhcp_relay_server_address = Some("198.51.100.1".parse().unwrap());

    let network = adjust(m, text);
    assert_eq!(
        network.dhcp_relay_interface_mode,
        Some(DhcpRelayInterfaceMode::Downstream)
    );
    assert_eq!(
        network.dhcp_relay_agent_address.unwrap().in_addr,
        Ipv4Addr::new(192, 0, 2, 1)
    );

    let network = adjust(m, &format!("{text}[DHCPRelay]\nAgentAddress=169.254.1.1\n"));
    assert_eq!(
        network.dhcp_relay_agent_address.unwrap().in_addr,
        Ipv4Addr::new(169, 254, 1, 1)
    );

    for bad in [
        "[Network]\nDHCPRelay=upstream\n",
        "[Network]\nDHCPRelay=compat\nAddress=192.0.2.1/24\n",
        "[Network]\nDHCPRelay=upstream\nDHCPRelay=\nAddress=192.0.2.1/24\n",
        "[Network]\nDHCPRelay=upstream\nDHCP=ipv4\nAddress=192.0.2.1/24\n",
        "[Network]\nDHCPRelay=upstream\nDHCPServer=yes\nAddress=192.0.2.1/24\n",
        "[Network]\nDHCPRelay=upstream\nAddress=192.0.2.1/24\n[DHCPRelay]\nAgentAddress=192.0.2.2\n",
    ] {
        assert_eq!(adjust(m, bad).dhcp_relay_interface_mode, None, "{bad}");
    }
}

#[test]
fn configure() {
    let m = &mut manager_new(true).unwrap();
    m.state.set(ManagerState::Running);
    m.dhcp_relay_server_address = Some("198.51.100.1".parse().unwrap());

    let upstream = adjust(
        m,
        "[Network]\nDHCPRelay=upstream\nAddress=198.51.100.2/24\n",
    );
    let upstream = add_link(m, 1, "up", upstream);
    let downstream = "[Network]\nDHCPRelay=downstream\nAddress=192.0.2.1/24\n[DHCPRelay]\nGatewayAddress=192.0.2.9\n";
    let downstream = adjust(m, downstream);
    let downstream = add_link(m, 2, "down", downstream);
    let mut compat = adjust(
        m,
        "[Network]\nDHCPRelay=downstream\nAddress=203.0.113.1/24\n",
    );
    compat.dhcp_relay_interface_mode = Some(DhcpRelayInterfaceMode::Compat);
    let compat = add_link(m, 3, "compat", compat);

    for link in [&upstream, &downstream, &compat] {
        link_configure_dhcp_relay(m, link).unwrap();
        link_start_dhcp_relay(m, link).unwrap();
        assert!(
            !link
                .dhcp_relay_interface
                .borrow()
                .as_ref()
                .unwrap()
                .is_running()
        );
    }
    assert!(compat.dhcp_relay_interface_compat.borrow().is_some());
    assert!(downstream.dhcp_relay_interface_compat.borrow().is_none());

    // Addresses other than that of the agent do not matter. The interface comes back along with that one.
    let drop_address = |m: &mut Manager, a: [u8; 4], prefixlen| {
        let address = Address::new(Ipv4Addr::from(a).into(), prefixlen);
        link_dhcp_relay_address_dropped(m, &downstream, &address).unwrap();
        (
            downstream.dhcp_relay_interface.borrow().is_some(),
            m.request_queue.list().len(),
        )
    };
    assert_eq!(drop_address(m, [192, 0, 2, 2], 24), (true, 0));
    assert_eq!(drop_address(m, [192, 0, 2, 1], 25), (true, 0));
    assert_eq!(drop_address(m, [192, 0, 2, 1], 24), (false, 1));
    assert_eq!(drop_address(m, [192, 0, 2, 1], 24), (false, 1));
    link_configure_dhcp_relay(m, &downstream).unwrap();
}
