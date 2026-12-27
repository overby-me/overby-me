use super::*;
use crate::networkd_manager::manager_new;
use crate::networkd_network::network_new;
use crate::test_util::{new_link, parse_network};
use sd_basic::in_addr_util::in_addr_prefix_covers;

fn covered(prefix: &str, prefixlen: u8, a: Option<IpAddr>) -> bool {
    a.is_some_and(|a| in_addr_prefix_covers(prefix.parse().unwrap(), prefixlen, a))
}

#[test]
fn acquire() {
    let mut m = manager_new(true).unwrap();
    assert_eq!(address_pool_acquire(&m, AF_INET, 24), Ok(None));
    address_pool_setup_default(&mut m);

    // The first pool that is large enough.
    assert!(covered(
        "192.168.0.0",
        16,
        address_pool_acquire(&m, AF_INET, 24).unwrap()
    ));
    assert!(covered(
        "172.16.0.0",
        12,
        address_pool_acquire(&m, AF_INET, 16).unwrap()
    ));
    assert!(covered(
        "10.0.0.0",
        8,
        address_pool_acquire(&m, AF_INET, 12).unwrap()
    ));
    assert_eq!(address_pool_acquire(&m, AF_INET, 8), Ok(None));
    assert!(covered(
        "fd00::",
        8,
        address_pool_acquire(&m, AF_INET6, 64).unwrap()
    ));

    // An interface has the first one, and a file wants half of the second.
    let network = parse_network(&m, "");
    let link = new_link(&mut m, 99, "dummy98", network);
    link.addresses_set
        .borrow_mut()
        .insert(Rc::new(Address::new("192.168.0.1".parse().unwrap(), 16)));
    let network = parse_network(&m, "[Address]\nAddress=172.16.0.1/13\n");
    m.networks.insert("25-test".into(), Rc::new(network));
    for _ in 0..20 {
        assert!(covered(
            "172.24.0.0",
            13,
            address_pool_acquire(&m, AF_INET, 24).unwrap()
        ));
    }
    let other = network_new(&m, "other.network", "other");
    m.networks.insert("25-test".into(), Rc::new(other));
}
