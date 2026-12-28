use super::*;
use crate::networkd_address::{link_request_static_addresses, network_drop_invalid_addresses};
use crate::networkd_manager::manager_new;
use crate::test_util::{
    MAC, in_own_network, ip, manager_with_dummy, new_link, parse_network, run_until,
};

#[test]
fn enabled() {
    let mut m = manager_new(true).unwrap();
    let network = parse_network(&m, "");
    let link = new_link(&mut m, 99, "dummy98", network);
    let wanted = |source, family| {
        let a = Address {
            duplicate_address_detection: family,
            ..Address::new("10.0.0.1".parse().unwrap(), 24)
        };
        a.source.set(source);
        address_ipv4acd_enabled(&link, &a)
    };
    assert!(wanted(NetworkConfigSource::Static, AddressFamily::IPV4));
    assert!(wanted(NetworkConfigSource::Dhcp4, AddressFamily::YES));
    assert!(!wanted(NetworkConfigSource::Static, AddressFamily::IPV6));
    assert!(!wanted(NetworkConfigSource::Ipv4LL, AddressFamily::IPV4));

    link.hw_addr.replace(HwAddrData::new(&[0; 6]).unwrap());
    assert!(!wanted(NetworkConfigSource::Static, AddressFamily::IPV4));
    link.hw_addr.replace(HwAddrData::new(&MAC).unwrap());
    link.flags.set(link.flags.get() | IFF_LOOPBACK);
    assert!(!wanted(NetworkConfigSource::Static, AddressFamily::IPV4));
}

/// The address is only configured after nobody answered, and dropped if somebody does later.
#[test]
fn conflict() {
    if !in_own_network("networkd_ipv4acd::tests::conflict") {
        return;
    }
    let (mut m, link) = manager_with_dummy("");
    let text = "[Address]\nAddress=10.0.0.1/24\nDuplicateAddressDetection=ipv4\n";
    let mut network = parse_network(&m, text);
    network_drop_invalid_addresses(&mut m, &mut network).unwrap();
    link.network_cell.replace(Some(Rc::new(network)));
    assert!(link_ipv4acd_enabled(&link));

    link_request_static_addresses(&mut m, &link).unwrap();
    let l = Rc::clone(&link);
    run_until(&mut m, |_| !l.ipv4acd_by_address.borrow().is_empty());
    let acd = ipv4acds(&link).pop().unwrap();
    // On a busy machine the kernel is done with an address of its own for IPv6 before the test ends.
    let has_address = |link: &Link| link.addresses().iter().any(|a| a.in_addr.is_ipv4());
    assert!(!acd.is_bound() && !has_address(&link));

    let l = Rc::clone(&link);
    run_until(&mut m, |_| l.static_addresses_configured.get());
    assert!(acd.is_bound());
    assert!(ip(&["address", "show", "dev", "dummy98"]).contains("inet 10.0.0.1/24"));

    on_acd(&mut m, &acd, Ipv4AcdEvent::Conflict, &link);
    let l = Rc::clone(&link);
    run_until(&mut m, |_| !has_address(&l));
    assert!(link.ipv4acd_by_address.borrow().is_empty() && !acd.is_running());
    assert!(!ip(&["address", "show", "dev", "dummy98"]).contains("inet 10.0.0.1/24"));
}
