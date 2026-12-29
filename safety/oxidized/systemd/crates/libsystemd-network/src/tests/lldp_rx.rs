//! After upstream's test-lldp-rx.c.

use fuzz_harness::Target;
use std::cell::{Cell, RefCell};
use std::os::fd::OwnedFd;
use std::rc::Rc;

use sd_basic::socket_util::socketpair;
use sd_basic::time::{TripleTimestamp, USEC_INFINITY, USEC_PER_SEC, now};
use sd_basic::{Errno, Result};
use sd_event::{EventLoop, HasEventLoop};

use crate::lldp_neighbor::LldpNeighbor;
use crate::sd_lldp::*;
use crate::sd_lldp_rx::{LldpRx, LldpRxEvent};

thread_local! {
    static TEST_FD: RefCell<Option<OwnedFd>> = const { RefCell::new(None) };
}

pub fn lldp_network_bind_raw_socket(_ifindex: i32) -> Result<OwnedFd> {
    let socket_type = libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    let (ours, theirs) = socketpair(libc::AF_UNIX, socket_type, 0)?;
    TEST_FD.set(Some(theirs));
    Ok(ours)
}

struct State {
    event: EventLoop<State>,
    events: Vec<LldpRxEvent>,
}

impl HasEventLoop for State {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

fn start_lldp_rx() -> (State, Rc<LldpRx<State>>) {
    let mut m = State {
        event: EventLoop::new().unwrap(),
        events: Vec::new(),
    };
    let lldp_rx = LldpRx::new();
    lldp_rx.set_ifindex(42).unwrap();
    lldp_rx.set_callback(Some(Rc::new(|m: &mut State, _, event, _| {
        m.events.push(event)
    })));
    lldp_rx.attach_event(0).unwrap();
    assert_eq!(lldp_rx.start(&mut m), Ok(true));
    (m, lldp_rx)
}

fn send(m: &mut State, frame: &[u8]) {
    let n = TEST_FD.with_borrow(|fd| nix::unistd::write(fd.as_ref().unwrap(), frame));
    assert_eq!(n, Ok(frame.len()));
    sd_event::run(m, 0).unwrap();
}

/// Ethernet header: destination and source address, type.
const HEADER: &[u8] = b"\x01\x80\xc2\x00\x00\x03\x01\x02\x03\x04\x05\x06\x88\xcc";
/// Chassis: MAC address 00:01:02:03:04:05, port: interface name "1/3".
const IDS: &[u8] = b"\x02\x07\x04\x00\x01\x02\x03\x04\x05\x04\x04\x051/3";
/// 120 seconds.
const TTL: &[u8] = b"\x06\x02\x00\x78";
const END: &[u8] = b"\x00\x00";

#[rustfmt::skip]
const OUI: [u8; 60] = [
    // Port VLAN ID: 0x1234
    0xfe, 0x06, 0x00, 0x80, 0xc2, 0x01, 0x12, 0x34,
    // Port and protocol: flag 1, PPVID 0x7788
    0xfe, 0x07, 0x00, 0x80, 0xc2, 0x02, 0x01, 0x77, 0x88,
    // VLAN Name: ID 0x1234, name "Vlan51"
    0xfe, 0x0d, 0x00, 0x80, 0xc2, 0x03, 0x12, 0x34, 0x06, 0x56, 0x6c, 0x61, 0x6e, 0x35, 0x31,
    // Management VID: 0x0102
    0xfe, 0x06, 0x00, 0x80, 0xc2, 0x06, 0x01, 0x02,
    // Link aggregation: status 1, ID 0x00140012
    0xfe, 0x09, 0x00, 0x80, 0xc2, 0x07, 0x01, 0x00, 0x14, 0x00, 0x12,
    // 802.3 Power via MDI: PSE, MDI enabled
    0xfe, 0x07, 0x00, 0x12, 0x0f, 0x02, 0x07, 0x01, 0x00,
];

fn frame(parts: &[&[u8]]) -> Vec<u8> {
    [&[HEADER], parts, &[END]].concat().concat()
}

fn parse(parts: &[&[u8]]) -> Result<LldpNeighbor> {
    LldpNeighbor::parse(frame(parts), TripleTimestamp::now())
}

#[test]
fn receive_basic_packet() {
    let (mut m, lldp_rx) = start_lldp_rx();
    // Port description "Port", system name "SYS", system description "foo" with a NUL at the end.
    send(
        &mut m,
        &frame(&[IDS, TTL, b"\x08\x04Port", b"\x0a\x03SYS", b"\x0c\x04foo\0"]),
    );
    assert_eq!(m.events, [LldpRxEvent::Added]);
    let neighbors = lldp_rx.get_neighbors();
    assert_eq!(neighbors.len(), 1);

    let n = &neighbors[0];
    assert_eq!(
        n.get_chassis_id(),
        (SD_LLDP_CHASSIS_SUBTYPE_MAC_ADDRESS, &[0, 1, 2, 3, 4, 5][..])
    );
    assert_eq!(n.get_chassis_id_as_string(), "00:01:02:03:04:05");
    assert_eq!(
        n.get_port_id(),
        (SD_LLDP_PORT_SUBTYPE_INTERFACE_NAME, &b"1/3"[..])
    );
    assert_eq!(n.get_port_id_as_string(), "1/3");
    assert_eq!(n.get_port_description(), Ok("Port"));
    assert_eq!(n.get_system_name(), Ok("SYS"));
    assert_eq!(n.get_system_description(), Ok("foo"));
    assert_eq!(n.get_ttl(), 120);
    assert_eq!(n.get_source_address(), [1, 2, 3, 4, 5, 6]);
    assert_eq!(n.get_destination_address(), [1, 0x80, 0xc2, 0, 0, 3]);
    assert_eq!(n.get_system_capabilities(), Err(Errno::ENODATA));
    assert_eq!(n.get_mud_url(), Err(Errno::ENODATA));

    assert!(lldp_rx.stop(&mut m) && !lldp_rx.stop(&mut m));
    lldp_rx.detach_event(&mut m).unwrap();
}

#[test]
fn receive_incomplete_packet() {
    let (mut m, lldp_rx) = start_lldp_rx();
    send(&mut m, &frame(&[IDS]));
    assert!(m.events.is_empty() && lldp_rx.get_neighbors().is_empty());
    lldp_rx.stop(&mut m);
}

#[test]
fn receive_oui_packet() {
    let (mut m, lldp_rx) = start_lldp_rx();
    send(&mut m, &frame(&[IDS, TTL, &OUI]));
    assert_eq!(m.events, [LldpRxEvent::Added]);
    let neighbors = lldp_rx.get_neighbors();
    assert_eq!(neighbors.len(), 1);

    let n = &neighbors[0];
    assert!(n.tlv_rewind());
    for tlv_type in [
        SD_LLDP_TYPE_CHASSIS_ID,
        SD_LLDP_TYPE_PORT_ID,
        SD_LLDP_TYPE_TTL,
    ] {
        assert_eq!(n.tlv_is_type(tlv_type), Ok(true));
        assert_eq!(n.tlv_get_oui(), Err(Errno::ENXIO));
        assert_eq!(n.tlv_next(), Ok(true));
    }
    for (oui, subtype) in [
        (SD_LLDP_OUI_802_1, SD_LLDP_OUI_802_1_SUBTYPE_PORT_VLAN_ID),
        (
            SD_LLDP_OUI_802_1,
            SD_LLDP_OUI_802_1_SUBTYPE_PORT_PROTOCOL_VLAN_ID,
        ),
        (SD_LLDP_OUI_802_1, SD_LLDP_OUI_802_1_SUBTYPE_VLAN_NAME),
        (SD_LLDP_OUI_802_1, SD_LLDP_OUI_802_1_SUBTYPE_MANAGEMENT_VID),
        (
            SD_LLDP_OUI_802_1,
            SD_LLDP_OUI_802_1_SUBTYPE_LINK_AGGREGATION,
        ),
        (SD_LLDP_OUI_802_3, SD_LLDP_OUI_802_3_SUBTYPE_POWER_VIA_MDI),
    ] {
        assert_eq!(n.tlv_is_oui(oui, subtype), Ok(true));
        assert_eq!(n.tlv_is_oui(SD_LLDP_OUI_IANA, subtype), Ok(false));
        assert_eq!(n.tlv_next(), Ok(true));
    }
    assert_eq!(n.tlv_is_type(SD_LLDP_TYPE_END), Ok(true));
    assert_eq!(n.tlv_get_raw(), Ok(END));
    assert_eq!(n.tlv_next(), Ok(false));
    assert_eq!(n.tlv_next(), Err(Errno::ESPIPE));
    lldp_rx.stop(&mut m);
}

#[test]
fn multiple_neighbors_sorted() {
    let (mut m, lldp_rx) = start_lldp_rx();
    // Chassis component and port component.
    for ids in [
        &b"\x02\x04\x011/2\x04\x04\x022/3"[..],
        b"\x02\x04\x012/1\x04\x04\x021/3",
        b"\x02\x05\x012/10\x04\x04\x021/0",
        b"\x02\x05\x012/19\x04\x04\x021/0",
        b"\x02\x04\x011/2\x04\x05\x022/10",
        b"\x02\x04\x011/2\x04\x05\x022/39",
    ] {
        send(&mut m, &frame(&[ids, TTL]));
    }
    assert_eq!(m.events, [LldpRxEvent::Added; 6]);

    let expected = [
        ("1/2", "2/10"),
        ("1/2", "2/3"),
        ("1/2", "2/39"),
        ("2/1", "1/3"),
        ("2/10", "1/0"),
        ("2/19", "1/0"),
    ];
    let neighbors = lldp_rx.get_neighbors();
    assert_eq!(neighbors.len(), expected.len());
    for (n, (chassis_id, port_id)) in neighbors.iter().zip(expected) {
        assert_eq!(
            n.get_chassis_id(),
            (
                SD_LLDP_CHASSIS_SUBTYPE_CHASSIS_COMPONENT,
                chassis_id.as_bytes()
            )
        );
        assert_eq!(
            n.get_port_id(),
            (SD_LLDP_PORT_SUBTYPE_PORT_COMPONENT, port_id.as_bytes())
        );
        assert_eq!(n.get_ttl(), 120);
    }
    lldp_rx.stop(&mut m);
}

#[test]
fn receive_oui_vlanid_packet() {
    let (mut m, lldp_rx) = start_lldp_rx();
    send(&mut m, &frame(&[IDS, TTL, &OUI]));
    assert_eq!(m.events, [LldpRxEvent::Added]);
    let neighbors = lldp_rx.get_neighbors();
    assert_eq!(neighbors[0].get_port_vlan_id(), Ok(0x1234));
    assert_eq!(neighbors[0].build_json()["VlanID"], 0x1234);
    let json = lldp_rx.build_neighbors_json();
    assert_eq!(json.as_array().map(Vec::len), Some(1));
    lldp_rx.stop(&mut m);
    assert_eq!(
        lldp_rx.build_neighbors_json().as_array().map(Vec::len),
        Some(0)
    );
}

/// A callback can give up the last reference.
#[test]
fn receive_reentrant_unref() {
    let mut m = State {
        event: EventLoop::new().unwrap(),
        events: Vec::new(),
    };
    let lldp_rx = LldpRx::new();
    let weak = Rc::downgrade(&lldp_rx);
    let last = Rc::new(Cell::new(Some(Rc::clone(&lldp_rx))));
    lldp_rx.set_ifindex(42).unwrap();
    lldp_rx.attach_event(0).unwrap();
    lldp_rx.set_callback(Some(Rc::new(move |m: &mut State, _, event, _| {
        m.events.push(event);
        last.take();
    })));
    lldp_rx.start(&mut m).unwrap();
    drop(lldp_rx);

    send(&mut m, &frame(&[IDS, TTL]));
    assert_eq!(m.events, [LldpRxEvent::Added]);
    assert!(weak.upgrade().is_none());
    // The source is removed when there is something for it again.
    send(&mut m, &frame(&[IDS, TTL]));
    assert_eq!(m.events.len(), 1);
}

#[test]
fn updates_and_removes_neighbors() {
    let (mut m, lldp_rx) = start_lldp_rx();
    let basic = frame(&[IDS, TTL]);
    send(&mut m, &basic);
    let first = lldp_rx.get_neighbors().remove(0);
    let received = first.get_timestamp(libc::CLOCK_BOOTTIME).unwrap();
    assert_eq!(first.until.get(), received + 120 * USEC_PER_SEC);

    send(&mut m, &basic);
    assert!(first.get_timestamp(libc::CLOCK_BOOTTIME).unwrap() > received);
    assert!(Rc::ptr_eq(&first, &lldp_rx.get_neighbors()[0]));

    send(&mut m, &frame(&[IDS, TTL, b"\x0a\x03SYS"]));
    assert_eq!(lldp_rx.get_neighbors()[0].get_system_name(), Ok("SYS"));
    // A lifetime of 0 is a farewell, also of somebody who is not known.
    let farewell = frame(&[IDS, b"\x06\x02\x00\x00"]);
    send(&mut m, &farewell);
    send(&mut m, &farewell);
    use LldpRxEvent::{Added, Refreshed, Removed, Updated};
    assert_eq!(m.events, [Added, Refreshed, Updated, Removed]);
    assert!(lldp_rx.get_neighbors().is_empty());
    lldp_rx.stop(&mut m);
}

#[test]
fn neighbors_expire() {
    let (mut m, lldp_rx) = start_lldp_rx();
    send(&mut m, &frame(&[IDS, b"\x06\x02\x00\x01"]));
    let start = now(libc::CLOCK_BOOTTIME);
    while m.events.len() < 2 {
        sd_event::run(&mut m, USEC_INFINITY).unwrap();
    }
    assert_eq!(m.events, [LldpRxEvent::Added, LldpRxEvent::Removed]);
    assert!(now(libc::CLOCK_BOOTTIME) - start > USEC_PER_SEC / 2);
    assert!(lldp_rx.get_neighbors().is_empty());
}

#[test]
fn limits_the_neighbors() {
    let (mut m, lldp_rx) = start_lldp_rx();
    assert_eq!(lldp_rx.set_neighbors_max(&mut m, 0), Err(Errno::EINVAL));
    lldp_rx.set_neighbors_max(&mut m, 2).unwrap();
    for (port, ttl) in [(b'1', 9), (b'2', 7), (b'3', 8)] {
        send(
            &mut m,
            &frame(&[b"\x02\x02\x01x", &[4, 2, 2, port], &[6, 2, 0, ttl]]),
        );
    }
    let ports = |lldp_rx: &LldpRx<State>| -> Vec<String> {
        lldp_rx
            .get_neighbors()
            .iter()
            .map(|n| n.get_port_id_as_string())
            .collect()
    };
    // The one that would expire first goes.
    assert_eq!(ports(&lldp_rx), ["1", "3"]);
    lldp_rx.set_neighbors_max(&mut m, 1).unwrap();
    assert_eq!(ports(&lldp_rx), ["1"]);
    use LldpRxEvent::{Added, Removed};
    assert_eq!(m.events, [Added, Added, Removed, Added, Removed]);
}

#[test]
fn filters_neighbors() {
    let (mut m, lldp_rx) = start_lldp_rx();
    let router = frame(&[IDS, TTL, b"\x0e\x04\x00\x14\x00\x10"]);
    let station = frame(&[IDS, TTL, b"\x0e\x04\x00\x94\x00\x80"]);

    assert_eq!(lldp_rx.match_capabilities(0), Err(Errno::EINVAL));
    lldp_rx
        .match_capabilities(SD_LLDP_SYSTEM_CAPABILITIES_ALL_ROUTERS)
        .unwrap();
    send(&mut m, &station);
    assert!(m.events.is_empty());
    send(&mut m, &router);
    assert_eq!(m.events, [LldpRxEvent::Added]);
    assert_eq!(
        lldp_rx.get_neighbors()[0].get_system_capabilities(),
        Ok(0x14)
    );
    assert_eq!(
        lldp_rx.get_neighbors()[0].get_enabled_capabilities(),
        Ok(0x10)
    );

    lldp_rx.set_filter_address(Some([1, 2, 3, 4, 5, 6]));
    send(&mut m, &router);
    assert_eq!(m.events, [LldpRxEvent::Added, LldpRxEvent::Removed]);
    lldp_rx.stop(&mut m);
}

#[test]
fn parse_rejects() {
    assert!(parse(&[IDS, TTL]).is_ok());
    let mut wrong_type = frame(&[IDS, TTL]);
    wrong_type[13] = 0xcd;
    let mut wrong_destination = frame(&[IDS, TTL]);
    wrong_destination[5] = 1;
    let mut no_end = frame(&[IDS, TTL]);
    no_end.truncate(no_end.len() - 2);
    let mut truncated = frame(&[IDS, TTL]);
    truncated.truncate(truncated.len() - 3);
    for raw in [
        HEADER[1..].to_vec(),
        wrong_type,
        wrong_destination,
        no_end,
        truncated,
    ] {
        assert_eq!(
            LldpNeighbor::parse(raw, TripleTimestamp::NULL).err(),
            Some(Errno::EBADMSG)
        );
    }
    for parts in [
        &[IDS, IDS, TTL][..],
        &[IDS, TTL, TTL],
        &[&b"\x02\x01\x04"[..], &IDS[9..], TTL],
        &[&IDS[..9], b"\x04\x01\x05", TTL],
        &[IDS, b"\x06\x01\x78"],
        // An end marker with contents, capabilities of the wrong size, a private TLV that is too short, and a VLAN ID.
        &[IDS, TTL, b"\x00\x01\x00"],
        &[IDS, TTL, b"\x0e\x03\x00\x14\x00"],
        &[IDS, TTL, b"\xfe\x03\x00\x80\xc2"],
        &[IDS, TTL, b"\xfe\x05\x00\x80\xc2\x01\x12"],
    ] {
        assert_eq!(parse(parts).err(), Some(Errno::EBADMSG), "{parts:x?}");
    }
}

/// What follows the end marker is not checked, so the TLVs there can be anything.
#[test]
fn tlvs_in_padding() {
    let mut raw = frame(&[IDS, TTL]);
    raw.extend(b"\xfe\x03\x00\x80\xc2\xfe\x07\x00\x80\xc2\x01");
    let n = LldpNeighbor::parse(raw, TripleTimestamp::now()).unwrap();
    assert!(n.tlv_rewind());
    while !n.tlv_is_type(SD_LLDP_TYPE_PRIVATE).unwrap() {
        n.tlv_next().unwrap();
    }
    assert_eq!(n.tlv_get_oui(), Err(Errno::EBADMSG));
    assert_eq!(n.tlv_next(), Ok(true));
    assert_eq!(n.tlv_get_type(), Ok(SD_LLDP_TYPE_PRIVATE));
    assert_eq!(n.tlv_get_oui(), Err(Errno::EBADMSG));
    assert_eq!(n.tlv_get_raw(), Err(Errno::EBADMSG));
    assert_eq!(n.tlv_next(), Err(Errno::EBADMSG));
}

#[test]
fn strings() {
    let system_name = |tlvs: &[u8]| {
        parse(&[IDS, TTL, tlvs])
            .unwrap()
            .get_system_name()
            .map(ToString::to_string)
    };
    assert_eq!(system_name(b"\x0a\x02a\n").as_deref(), Ok("a\\n"));
    assert_eq!(system_name(b"\x0a\x03a\0b"), Err(Errno::ENODATA));
    assert_eq!(
        system_name(b"\x0a\x02\0\0\x0a\x01b\x0a\x01c").as_deref(),
        Ok("b")
    );
    let n = parse(&[IDS, TTL, b"\xfe\x0c\x00\x00\x5e\x01http://x"]).unwrap();
    assert_eq!(n.get_mud_url(), Ok("http://x"));
}

#[test]
fn ids_as_string() {
    let ids = |chassis: &[u8], port: &[u8]| {
        let chassis = [&[2, chassis.len() as u8], chassis].concat();
        let port = [&[4, port.len() as u8], port].concat();
        let n = parse(&[&chassis, &port, TTL]).unwrap();
        (n.get_chassis_id_as_string(), n.get_port_id_as_string())
    };
    let expected = |a: &str, b: &str| (a.to_string(), b.to_string());
    assert_eq!(ids(b"\x07a\x01", b"\x07b\""), expected("a\\001", "b\\\""));
    assert_eq!(
        ids(b"\x05\x01\x0a\0\0\x01", b"\x03ABC123"),
        expected("10.0.0.1", "41:42:43:31:32:33")
    );
    let v6 = [&[4, 2, 0xfe, 0x80], &[0; 13][..], &[1]].concat();
    assert_eq!(ids(b"\x04ABC12", &v6), expected("044142433132", "fe80::1"));
    assert_eq!(
        ids(b"\x05\x02\x0a\0\0\x01", b"\x06xyz"),
        expected("05020a000001", "0678797a")
    );
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_lldp_rx() {
    sd_basic::log::fuzz_setup_logging();
    Target::new("fuzz-lldp-rx").run(|data| {
        let (mut m, lldp_rx) = start_lldp_rx();
        send(&mut m, data);
        lldp_rx.build_neighbors_json();
        for n in lldp_rx.get_neighbors() {
            n.tlv_rewind();
            while n.tlv_get_raw().is_ok() {
                let _ = n.tlv_get_oui();
                let _ = n.tlv_next();
            }
        }
        lldp_rx.stop(&mut m);
    });
}
