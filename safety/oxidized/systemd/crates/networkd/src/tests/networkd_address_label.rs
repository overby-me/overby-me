use super::*;
use crate::networkd_manager::manager_new;
use crate::test_util::parse_network;

/// 25-ipv6-address-label-section.network of upstream's integration tests.
#[test]
fn sections() {
    let m = manager_new(true).unwrap();
    let mut network = parse_network(
        &m,
        "[IPv6AddressLabel]
Label=4444
Prefix=2004:da8:1:0::/64

[IPv6AddressLabel]
Prefix=2004:da8:1:1::/64

[IPv6AddressLabel]
Label=4445

[IPv6AddressLabel]
Label=0xffffffff
Prefix=2004:da8:1:2::/64

[IPv6AddressLabel]
Label=4446
Prefix=::ffff:c0a8:0/120

[IPv6AddressLabel]
Label=4447
Prefix=192.168.1.0/24
",
    );
    assert_eq!(network.address_labels_by_section.len(), 6);
    network_drop_invalid_address_labels(&mut network);
    let labels = network
        .address_labels_by_section
        .values()
        .map(|l| (l.label, l.prefix));
    assert_eq!(
        labels.collect::<Vec<_>>(),
        [(Some(4444), Some(("2004:da8:1::".parse().unwrap(), 64)))]
    );
}
