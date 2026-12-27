//! The configurations and expectations about the kernel are those of test/test-network/systemd-networkd-tests.py.

use super::*;
use crate::networkd_bridge_fdb::link_request_static_bridge_fdb;
use crate::networkd_bridge_mdb::link_request_static_bridge_mdb;
use crate::networkd_link::{link_alloc, link_get_by_name, manager_rtnl_process_link};
use crate::networkd_manager::manager_new;
use crate::networkd_queue::manager_process_requests;
use crate::networkd_setlink::link_request_to_set_bridge_vlan;
use crate::tc::tests::namespace::{Namespace, link, network, settle, wait_until};

const VLAN_SLAVE: &str = "\
[Network]
KeepMaster=yes

[BridgeVLAN]
PVID=1010
VLAN=1008-1013
VLAN=1100-1110
EgressUntagged=1012-1015
EgressUntagged=1103-1108
";

const VLAN_MASTER: &str = "\
[BridgeVLAN]
PVID=1020
VLAN=1018-1023
VLAN=1200-1210
EgressUntagged=1022-1025
EgressUntagged=1203-1208
";

const MDB_MASTER: &str = "\
[BridgeMDB]
VLANId=4066
MulticastGroupAddress=ff02:aaaa:fee5:0000:0000:0000:0001:0004

[BridgeMDB]
VLANId=4067
MulticastGroupAddress=224.0.1.2

[BridgeMDB]
VLANId=4069
MulticastGroupAddress=01:80:c2:00:00:0e
";

const MDB_SLAVE: &str = "\
[BridgeMDB]
VLANId=4064
MulticastGroupAddress=ff02:aaaa:fee5:0000:0000:0000:0001:0003

[BridgeMDB]
VLANId=4065
MulticastGroupAddress=224.0.1.1
";

const PVID: u16 = BRIDGE_VLAN_INFO_PVID;
const UNTAGGED: u16 = BRIDGE_VLAN_INFO_UNTAGGED;
const BEGIN: u16 = BRIDGE_VLAN_INFO_RANGE_BEGIN;
const END: u16 = BRIDGE_VLAN_INFO_RANGE_END;

fn vlans(numbers: impl IntoIterator<Item = u16>) -> BridgeVlanBitmap {
    let mut bitmap = [0; BRIDGE_VLAN_BITMAP_LEN];
    numbers.into_iter().for_each(|n| set_bit(n, &mut bitmap));
    bitmap
}

/// The VLANs with their flags in a message for the link, and whether it has `BRIDGE_FLAGS_SELF`.
fn vlan_message(link: &Rc<Link>, is_set: bool) -> (Vec<(u16, u16)>, bool) {
    let nl = Netlink::open().unwrap();
    let mut message = Message::new_link(&nl, RTM_SETLINK, 1).unwrap();
    bridge_vlan_set_message(link, &mut message, is_set).unwrap();
    message.rewind(&nl).unwrap();
    let mut infos = Vec::new();
    let mut is_self = false;
    for (attr_type, data) in rtattr_iter(message.read_data(IFLA_AF_SPEC).unwrap()) {
        match attr_type {
            IFLA_BRIDGE_VLAN_INFO => {
                let [f0, f1, v0, v1] = *data else {
                    panic!("{data:?}")
                };
                infos.push((u16::from_ne_bytes([v0, v1]), u16::from_ne_bytes([f0, f1])));
            }
            IFLA_BRIDGE_FLAGS => is_self = data == BRIDGE_FLAGS_SELF.to_ne_bytes(),
            other => panic!("{other}"),
        }
    }
    (infos, is_self)
}

#[test]
fn vlan_messages() {
    let m = manager_new(true).unwrap();
    let with = |kind: Option<&str>,
                master: i32,
                text: &str,
                current: BridgeVlanBitmap,
                pvid: (u16, bool)| {
        let link = Rc::new(link_alloc(
            1,
            1,
            "test1",
            kind.map(Into::into),
            String::new(),
        ));
        link.master_ifindex.set(master);
        *link.network_cell.borrow_mut() = Some(Rc::new(network(&m, text)));
        *link.bridge_vlan_bitmap.borrow_mut() = current;
        link.bridge_vlan_pvid.set(pvid.0);
        link.bridge_vlan_pvid_is_untagged.set(pvid.1);
        link
    };

    let link = with(
        None,
        2,
        VLAN_SLAVE,
        vlans([1, 1008, 1200, 1201, 1202, 4095]),
        (1, true),
    );
    assert_eq!(
        vlan_message(&link, true),
        (
            vec![
                (1008, BEGIN),
                (1009, END),
                (1010, PVID),
                (1011, 0),
                (1012, UNTAGGED | BEGIN),
                (1015, UNTAGGED | END),
                (1100, BEGIN),
                (1102, END),
                (1103, UNTAGGED | BEGIN),
                (1108, UNTAGGED | END),
                (1109, BEGIN),
                (1110, END),
            ],
            false
        )
    );
    assert_eq!(
        vlan_message(&link, false),
        (vec![(1, 0), (1200, BEGIN), (1202, END)], false)
    );

    // The one that is there is kept, unless it is to be removed.
    let link = with(
        Some("bridge"),
        0,
        "[BridgeVLAN]\nVLAN=0-2\n",
        vlans([1, 7]),
        (1, true),
    );
    assert_eq!(
        vlan_message(&link, true),
        (vec![(0, 0), (1, PVID | UNTAGGED), (2, 0)], true)
    );
    assert_eq!(vlan_message(&link, false), (vec![(7, 0)], true));
    let link = with(
        None,
        2,
        "[BridgeVLAN]\nPVID=no\nVLAN=4094\n",
        vlans([1, 7]),
        (1, true),
    );
    assert_eq!(vlan_message(&link, true), (vec![(4094, 0)], false));
    assert_eq!(vlan_message(&link, false), (vec![(1, 0), (7, 0)], false));

    // The PVID itself can be untagged, and ends the range before it.
    let link = with(
        None,
        2,
        "[BridgeVLAN]\nPVID=5\nEgressUntagged=3-7\n",
        vlans([]),
        (BRIDGE_VLAN_KEEP_PVID, false),
    );
    let expected = vec![
        (3, UNTAGGED | BEGIN),
        (4, UNTAGGED | END),
        (5, PVID | UNTAGGED),
        (6, UNTAGGED | BEGIN),
        (7, UNTAGGED | END),
    ];
    assert_eq!(vlan_message(&link, true), (expected, false));
}

#[test]
fn vlans_from_the_kernel() {
    let link = Rc::new(link_alloc(1, 1, "test1", None, String::new()));
    let nl = Netlink::open().unwrap();
    let update = |family: i32, infos: &[(u16, u16)]| {
        let mut message = Message::new_link(&nl, RTM_NEWLINK, 1).unwrap();
        message.link_set_family(libc::AF_BRIDGE).unwrap();
        message.open_container(IFLA_AF_SPEC).unwrap();
        // Attributes of other sizes are skipped.
        message.append_data(IFLA_BRIDGE_VLAN_INFO, &[1; 8]).unwrap();
        for (vid, flags) in infos {
            let info = [*flags, *vid].map(u16::to_ne_bytes);
            message
                .append_data(IFLA_BRIDGE_VLAN_INFO, info.as_flattened())
                .unwrap();
        }
        message.close_container().unwrap();
        message.link_set_family(family).unwrap();
        message.rewind(&nl).unwrap();
        link_update_bridge_vlan(&link, &mut message).unwrap();
    };

    update(
        libc::AF_BRIDGE,
        &[(1, PVID | UNTAGGED), (10, BEGIN), (12, END), (20, 0)],
    );
    assert_eq!(
        *link.bridge_vlan_bitmap.borrow(),
        vlans([1, 10, 11, 12, 20])
    );
    assert_eq!(
        (
            link.bridge_vlan_pvid.get(),
            link.bridge_vlan_pvid_is_untagged.get()
        ),
        (1, true)
    );

    // Other families do not say anything about VLANs.
    update(libc::AF_UNSPEC, &[(30, 0)]);
    assert_eq!(
        *link.bridge_vlan_bitmap.borrow(),
        vlans([1, 10, 11, 12, 20])
    );

    // Nonsense is no reason to crash: an end without a beginning, a range that goes backwards, and too high numbers.
    update(
        libc::AF_BRIDGE,
        &[
            (5, END),
            (9, BEGIN),
            (3, END),
            (4094, BEGIN),
            (u16::MAX, END),
            (u16::MAX, PVID),
        ],
    );
    assert_eq!(*link.bridge_vlan_bitmap.borrow(), vlans([4094, 4095]));
    assert_eq!(
        (
            link.bridge_vlan_pvid.get(),
            link.bridge_vlan_pvid_is_untagged.get()
        ),
        (u16::MAX, false)
    );
}

#[test]
fn vlan_settings() {
    let m = manager_new(true).unwrap();
    let parsed = |text: &str| {
        let n = network(&m, text);
        (
            n.bridge_vlan_pvid,
            n.bridge_vlan_bitmap,
            n.bridge_vlan_untagged_bitmap,
        )
    };
    let slave = parsed(VLAN_SLAVE);
    assert_eq!(slave.0, 1010);
    // What is untagged and the PVID belong to the set, too.
    assert_eq!(slave.1, vlans((1008..=1015).chain(1100..=1110)));
    assert_eq!(slave.2, vlans((1012..=1015).chain(1103..=1108)));

    let nothing = (BRIDGE_VLAN_KEEP_PVID, vlans([]), vlans([]));
    assert_eq!(
        parsed(&format!("{VLAN_SLAVE}PVID=\nVLAN=\nEgressUntagged=\n")),
        nothing
    );
    assert_eq!(
        parsed("[BridgeVLAN]\nPVID=4095\nVLAN=4095\nVLAN=7-5\nEgressUntagged=x\n"),
        nothing
    );
    assert_eq!(parsed("[BridgeVLAN]\nPVID=no\n").0, BRIDGE_VLAN_REMOVE_PVID);
    // 0 is a boolean before it is a number, but 1 is not.
    assert_eq!(parsed("[BridgeVLAN]\nPVID=0\n").0, BRIDGE_VLAN_REMOVE_PVID);
    assert_eq!(parsed("[BridgeVLAN]\nPVID=1\n").0, 1);
}

#[test]
fn fdb_and_mdb_settings() {
    let m = manager_new(true).unwrap();
    let fdb = |text: &str| {
        let n = network(&m, &format!("[BridgeFDB]\n{text}"));
        n.bridge_fdb_entries_by_section.values().next().map(|e| {
            let out = (e.outgoing_ifname.clone(), e.outgoing_ifindex.get());
            (
                e.mac_addr,
                e.vlan_id,
                e.destination_addr,
                e.vni,
                e.ntf_flags,
                out,
            )
        })
    };
    let mac = [0, 0x11, 0x22, 0x33, 0x44, 0x55];
    let default = ([0; 6], 0, None, None, NTF_SELF, (None, 0));
    assert_eq!(
        fdb(
            "MACAddress=00:11:22:33:44:55\nDestination=10.0.0.5\nVNI=16777215\nVLANId=5\nAssociatedWith=master\nOutgoingInterface=test1\n"
        ),
        Some((
            mac,
            5,
            "10.0.0.5".parse().ok(),
            Some(0xff_ffff),
            NTF_MASTER,
            (Some("test1".into()), 0)
        ))
    );
    assert_eq!(
        fdb("OutgoingInterface=test1\nOutgoingInterface=7\n")
            .unwrap()
            .5,
        (None, 7)
    );
    assert_eq!(
        fdb("OutgoingInterface=7\nOutgoingInterface=\n"),
        Some(default.clone())
    );
    // Of all settings only this does not invalidate the section.
    assert_eq!(fdb("VLANId=4095\n"), Some(default));
    for invalid in [
        "MACAddress=x\n",
        "Destination=x\n",
        "VNI=16777216\n",
        "VNI=\n",
        "AssociatedWith=x\n",
        "OutgoingInterface=a/b\n",
    ] {
        assert_eq!(fdb(invalid), None, "{invalid}");
    }

    let mdb = |text: &str| {
        let n = network(&m, &format!("[BridgeMDB]\n{text}"));
        n.bridge_mdb_entries_by_section
            .values()
            .next()
            .map(|e| (e.group.as_ref().unwrap().to_string(), e.vlan_id))
    };
    assert_eq!(
        mdb("MulticastGroupAddress=224.0.1.1\nVLANId=4065\n"),
        Some(("224.0.1.1".into(), 4065))
    );
    assert_eq!(
        mdb("MulticastGroupAddress=ff02:aaaa:fee5::1:3\n"),
        Some(("ff02:aaaa:fee5::1:3".into(), 0))
    );
    assert_eq!(
        mdb("MulticastGroupAddress=01:80:c2:00:00:0e\n"),
        Some(("01:80:c2:00:00:0e".into(), 0))
    );
    for invalid in [
        "VLANId=1\n",
        "MulticastGroupAddress=x\n",
        "MulticastGroupAddress=10.0.0.1\n",
        "MulticastGroupAddress=224.0.0.5\n",
        "MulticastGroupAddress=ff02::1\n",
        "MulticastGroupAddress=fe80::1\n",
        "MulticastGroupAddress=00:80:c2:00:00:0e\n",
    ] {
        assert_eq!(mdb(invalid), None, "{invalid}");
    }
}

/// `test1` is a port of `bridge99`.
fn create_bridge(ns: &Namespace) -> Manager {
    ns.run("ip link add bridge99 type bridge");
    ns.run("ip link add test1 type dummy");
    ns.run("ip link set test1 master bridge99");
    ns.run("ip link set bridge99 up");
    ns.run("ip link set test1 up");
    // The bridge has a carrier only once its port forwards.
    for _ in 0..100 {
        if ns.run("ip link show bridge99").contains("LOWER_UP") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let m = ns.manager();
    // What VLANs there are is known by these.
    m.rtnl()
        .unwrap()
        .add_match(RTM_NEWLINK, Rc::new(manager_rtnl_process_link), "")
        .unwrap();
    m
}

#[test]
#[ignore = "changes the kernel, needs root in a virtual machine"]
fn kernel_has_the_vlans() {
    let Some(ns) = Namespace::enter() else { return };
    let mut m = create_bridge(&ns);
    let set = |m: &mut Manager, name: &str, text: &str| {
        let link = link(m, name, Rc::new(network(m, text)));
        link_request_to_set_bridge_vlan(m, &link).unwrap();
        wait_until(m, || {
            link.set_link_messages.get() == 0 || link.state.get() != LinkState::Configuring
        });
        assert_eq!(link.state.get(), LinkState::Configuring);
        settle(m);
    };
    let show = |name: &str| -> Vec<String> {
        let output = ns.run(&format!("bridge -compressvlans vlan show dev {name}"));
        let vlans = output.lines().skip(1).map(|l| {
            l.trim_start_matches(name)
                .split_whitespace()
                .collect::<Vec<_>>()
        });
        vlans.map(|words| words.join(" ")).collect()
    };
    assert_eq!(show("test1"), ["1 PVID Egress Untagged"]);

    set(&mut m, "test1", VLAN_SLAVE);
    set(&mut m, "bridge99", VLAN_MASTER);
    assert_eq!(
        show("test1"),
        [
            "1008-1009",
            "1010 PVID",
            "1011",
            "1012-1015 Egress Untagged",
            "1100-1102",
            "1103-1108 Egress Untagged",
            "1109-1110"
        ]
    );
    assert_eq!(
        show("bridge99"),
        [
            "1018-1019",
            "1020 PVID",
            "1021",
            "1022-1025 Egress Untagged",
            "1200-1202",
            "1203-1208 Egress Untagged",
            "1209-1210"
        ]
    );
    assert!(is_bit_set(
        1110,
        &link_get_by_name(&m, "test1")
            .unwrap()
            .bridge_vlan_bitmap
            .borrow()
    ));

    set(
        &mut m,
        "test1",
        "[Network]\nKeepMaster=yes\n[BridgeVLAN]\nPVID=2010\nVLAN=2008-2013\nEgressUntagged=2012-2015\n",
    );
    assert_eq!(
        show("test1"),
        [
            "2008-2009",
            "2010 PVID",
            "2011",
            "2012-2015 Egress Untagged"
        ]
    );

    set(
        &mut m,
        "test1",
        "[Network]\nKeepMaster=yes\n[BridgeVLAN]\nPVID=no\n",
    );
    assert_eq!(show("test1"), Vec::<String>::new());
}

#[test]
#[ignore = "changes the kernel, needs root in a virtual machine"]
fn kernel_has_the_groups() {
    let Some(ns) = Namespace::enter() else { return };
    let mut m = create_bridge(&ns);
    ns.run("bridge vlan add dev test1 vid 4060-4070");
    ns.run("bridge vlan add dev bridge99 vid 4060-4070 self");
    let port = link(&m, "test1", Rc::new(network(&m, MDB_SLAVE)));
    link_request_static_bridge_mdb(&mut m, &port).unwrap();
    // The entries of the port wait until its bridge is being configured.
    manager_process_requests(&mut m).unwrap();
    assert_eq!(port.static_bridge_mdb_messages.get(), 2);

    let bridge = link(&m, "bridge99", Rc::new(network(&m, MDB_MASTER)));
    link_request_static_bridge_mdb(&mut m, &bridge).unwrap();
    for link in [port, bridge] {
        wait_until(&mut m, || {
            link.static_bridge_mdb_configured.get() || link.state.get() != LinkState::Configuring
        });
        assert!(link.static_bridge_mdb_configured.get());
    }

    let output = ns.run("bridge mdb show dev bridge99");
    let entries: Vec<_> = output
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect();
    for expected in [
        "dev bridge99 port test1 grp ff02:aaaa:fee5::1:3 permanent vid 4064",
        "dev bridge99 port test1 grp 224.0.1.1 permanent vid 4065",
        "dev bridge99 port bridge99 grp ff02:aaaa:fee5::1:4 temp vid 4066",
        "dev bridge99 port bridge99 grp 224.0.1.2 temp vid 4067",
        "dev bridge99 port bridge99 grp 01:80:c2:00:00:0e permanent vid 4069",
    ] {
        assert!(entries.iter().any(|e| e == expected), "{expected}");
    }
}

#[test]
#[ignore = "changes the kernel, needs root in a virtual machine"]
fn kernel_has_the_forwarding_entries() {
    let Some(ns) = Namespace::enter() else { return };
    ns.run("ip link add test1 type dummy");
    ns.run("ip link add vxlan99 type vxlan id 999 dstport 5555");
    ns.run("ip link set test1 up");
    ns.run("ip link set vxlan99 up");
    let mut m = ns.manager();
    link(&m, "test1", Rc::new(network(&m, "")));

    let text = "\
[BridgeFDB]
MACAddress=00:11:22:33:44:55
Destination=10.0.0.5

[BridgeFDB]
MACAddress=00:11:22:33:44:77
Destination=10.0.0.7
OutgoingInterface=test1

[BridgeFDB]
MACAddress=00:11:22:33:44:88
Destination=10.0.0.8
VNI=4831583
";
    let link = link(&m, "vxlan99", Rc::new(network(&m, text)));
    link_request_static_bridge_fdb(&mut m, &link).unwrap();
    wait_until(&mut m, || {
        link.static_bridge_fdb_configured.get() || link.state.get() != LinkState::Configuring
    });
    assert!(link.static_bridge_fdb_configured.get());

    let output = ns.run("bridge fdb show dev vxlan99");
    for expected in [
        "00:11:22:33:44:55 dst 10.0.0.5 self permanent",
        "00:11:22:33:44:77 dst 10.0.0.7 via test1 self permanent",
        "00:11:22:33:44:88 dst 10.0.0.8 vni 4831583 self permanent",
    ] {
        assert!(output.contains(expected), "{expected}");
    }

    // As long as the other interface is not there nothing happens.
    let network = Rc::new(network(
        &m,
        "[BridgeFDB]\nMACAddress=00:11:22:33:44:99\nOutgoingInterface=test2\n",
    ));
    *link.network_cell.borrow_mut() = Some(network);
    link_request_static_bridge_fdb(&mut m, &link).unwrap();
    manager_process_requests(&mut m).unwrap();
    assert_eq!(link.static_bridge_fdb_messages.get(), 1);
    assert!(!link.static_bridge_fdb_configured.get());
}
