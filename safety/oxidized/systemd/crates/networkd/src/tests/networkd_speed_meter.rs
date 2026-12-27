use super::*;
use crate::networkd_route::tests::{add_link, manager};

/// Asks the kernel, which has the loopback interface and its statistics everywhere.
#[test]
fn bit_rates_of_the_loopback_interface() {
    let mut m = manager();
    m.rtnl = Some(EventNetlink::new(Netlink::open().unwrap()));
    m.use_speed_meter = true;
    m.speed_meter_interval_usec = 10 * USEC_PER_MSEC;
    let link = add_link(&mut m, 1, "lo", None);
    manager_start_speed_meter(&mut m).unwrap();

    assert!(sd_event::run(&mut m, USEC_PER_SEC).unwrap());
    assert!(link.stats_updated.get());
    // One measurement is not enough.
    assert_eq!(link_get_bit_rates(&m, &link), (u64::MAX, u64::MAX));

    // As if nothing had been sent before.
    link.stats_new.set(LinkStats::default());
    std::net::UdpSocket::bind("127.0.0.1:0")
        .and_then(|s| s.send_to(&[0; 1000], s.local_addr()?))
        .unwrap();
    assert!(sd_event::run(&mut m, USEC_PER_SEC).unwrap());
    let stats = link.stats_new.get();
    assert!(stats.rx_bytes >= 1000 && stats.tx_bytes >= 1000);
    let (tx, rx) = link_get_bit_rates(&m, &link);
    assert!(tx != u64::MAX && tx >= 1000 && rx != u64::MAX && rx >= 1000);
}
