//! Upstream has no unit test for this. What is sent has to be what the other side understands.

use sd_basic::Errno;
use sd_basic::id128::Id128;
use sd_basic::time::TripleTimestamp;
use sd_event::{EventLoop, HasEventLoop};
use std::rc::Rc;

use crate::lldp_neighbor::LldpNeighbor;
use crate::sd_lldp::*;
use crate::sd_lldp_tx::{LldpMulticastMode, LldpTx};

const MACHINE_ID: Id128 = Id128::make("0123456789abcdef0123456789abcdef");

struct State(EventLoop<State>);

impl HasEventLoop for State {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.0
    }
}

fn new_lldp_tx() -> Rc<LldpTx<State>> {
    let lldp_tx = LldpTx::new();
    lldp_tx.set_ifindex(42).unwrap();
    lldp_tx.set_ifname("test0").unwrap();
    lldp_tx.set_hwaddr(*b"ABC123").unwrap();
    lldp_tx.set_multicast_mode(LldpMulticastMode::NonTpmrBridge);
    lldp_tx.set_hostname(Some("host")).unwrap();
    lldp_tx.set_pretty_hostname(Some("A \"host\"")).unwrap();
    lldp_tx
}

#[test]
fn create_packet() {
    let lldp_tx = new_lldp_tx();
    let bridge = SD_LLDP_SYSTEM_CAPABILITIES_BRIDGE;
    lldp_tx
        .set_capabilities(bridge | SD_LLDP_SYSTEM_CAPABILITIES_ROUTER, bridge)
        .unwrap();
    let packet = |lldp_tx: &LldpTx<State>| {
        lldp_tx.create_packet(LldpMulticastMode::NonTpmrBridge, MACHINE_ID)
    };
    let expected = [
        &b"\x01\x80\xc2\0\0\x03ABC123\x88\xcc"[..],
        b"\x02\x21\x070123456789abcdef0123456789abcdef",
        b"\x04\x06\x05test0",
        b"\x06\x02\0\x78",
        b"\x0a\x04host",
        b"\x0c\x08A \"host\"",
        b"\x0e\x04\0\x14\0\x04",
        b"\0\0",
    ]
    .concat();
    assert_eq!(packet(&lldp_tx), Ok(expected));

    let description = "x".repeat(511);
    lldp_tx.set_port_description(Some(&description)).unwrap();
    lldp_tx
        .set_mud_url(Some("https://example.com/mud"))
        .unwrap();
    lldp_tx.set_vlan_id(0x123);
    let n = LldpNeighbor::parse(packet(&lldp_tx).unwrap(), TripleTimestamp::NULL).unwrap();
    assert_eq!(n.get_chassis_id_as_string(), MACHINE_ID.to_string());
    assert_eq!(n.get_port_id_as_string(), "test0");
    assert_eq!(n.get_port_description(), Ok(description.as_str()));
    assert_eq!(n.get_system_name(), Ok("host"));
    assert_eq!(n.get_system_description(), Ok("A \\\"host\\\""));
    assert_eq!(n.get_mud_url(), Ok("https://example.com/mud"));
    assert_eq!(n.get_port_vlan_id(), Ok(0x123));
    assert_eq!(n.get_ttl(), 120);
}

#[test]
fn setters() {
    let lldp_tx = new_lldp_tx();
    assert_eq!(lldp_tx.set_ifindex(0), Err(Errno::EINVAL));
    assert_eq!(lldp_tx.set_ifname("a/b"), Err(Errno::EINVAL));
    assert_eq!(lldp_tx.set_hwaddr([0; 6]), Err(Errno::EINVAL));
    assert_eq!(lldp_tx.set_capabilities(1, 2), Err(Errno::EINVAL));
    let long = "x".repeat(512);
    assert_eq!(
        lldp_tx.set_port_description(Some(&long)),
        Err(Errno::EINVAL)
    );
    assert_eq!(lldp_tx.set_pretty_hostname(Some(&long)), Err(Errno::EINVAL));
    assert_eq!(lldp_tx.set_hostname(Some("a..b")), Err(Errno::EINVAL));
    assert_eq!(lldp_tx.set_mud_url(Some("mailto:x")), Err(Errno::EINVAL));
    assert_eq!(
        lldp_tx.set_mud_url(Some(&format!("http://{}", "x".repeat(249)))),
        Err(Errno::EINVAL)
    );
    lldp_tx.set_mud_url(Some("")).unwrap();
    lldp_tx.set_hostname(None).unwrap();
}

#[test]
fn start_and_stop() {
    let mut m = State(EventLoop::new().unwrap());
    let lldp_tx = new_lldp_tx();
    assert_eq!(lldp_tx.start(&mut m), Err(Errno::EINVAL));
    lldp_tx.attach_event(0).unwrap();
    assert_eq!(lldp_tx.attach_event(0), Err(Errno::EBUSY));
    lldp_tx.start(&mut m).unwrap();
    lldp_tx.start(&mut m).unwrap();
    assert!(lldp_tx.is_running());
    // The first one comes within 0.8 to 1.2 seconds.
    sd_event::run(&mut m, 0).unwrap();
    assert!(lldp_tx.is_running());
    lldp_tx.stop(&mut m);
    assert!(!lldp_tx.is_running());
}
