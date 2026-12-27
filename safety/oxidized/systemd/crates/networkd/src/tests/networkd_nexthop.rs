//! Messages about nexthops, what is remembered of them, and the sections of files.

use super::*;
use crate::networkd_route::tests::{add_link, gateway, manager, parse_network, received};
use crate::networkd_route::{manager_rtnl_process_route, route_get};

fn message(message_type: u16, nexthop: &NextHop) -> Message {
    received(|nl| {
        let is_del = message_type == RTM_DELNEXTHOP;
        let (family, protocol) = if is_del {
            (AF_UNSPEC, RTPROT_UNSPEC)
        } else {
            (nexthop.family, nexthop.protocol)
        };
        let mut message = Message::new_nexthop(nl, message_type, family, protocol)?;
        message.append_u32(NHA_ID, nexthop.id)?;
        if !is_del {
            nexthop_fill_message(nexthop, nexthop.ifindex, &mut message)?;
        }
        Ok(message)
    })
}

fn simple(id: u32) -> NextHop {
    let gw = gateway("192.0.2.1", 0, 0);
    NextHop {
        id,
        family: gw.family,
        gw: gw.gw,
        ifindex: 5,
        protocol: RTPROT_STATIC,
        ..NextHop::default()
    }
}

fn process(m: &mut Manager, message_type: u16, nexthop: &NextHop) -> bool {
    manager_rtnl_process_nexthop(m, &mut message(message_type, nexthop)).unwrap()
}

#[test]
fn messages_can_be_read_back() {
    let nexthops = [
        NextHop {
            flags: RTNH_F_ONLINK,
            ..simple(1)
        },
        NextHop {
            gw: None,
            ..simple(2)
        },
        NextHop {
            blackhole: true,
            gw: None,
            ifindex: 0,
            ..simple(3)
        },
        NextHop {
            group: [(1, 0), (2, 254)].into(),
            family: AF_UNSPEC,
            gw: None,
            ifindex: 0,
            ..simple(4)
        },
    ];
    let mut m = manager();
    for nexthop in &nexthops {
        assert!(process(&mut m, RTM_NEWNEXTHOP, nexthop));
        let read = nexthop_get_by_id(&m, nexthop.id).unwrap();
        assert!(
            nexthop_equal_full(&read, nexthop) && read.ifindex == nexthop.ifindex,
            "{}",
            nexthop.id
        );
        assert!(read.exists());
    }
}

#[test]
fn groups_with_damage() {
    let read = |data: &[u8]| {
        let message = received(|nl| {
            let mut message = Message::new_nexthop(nl, RTM_NEWNEXTHOP, AF_UNSPEC, RTPROT_STATIC)?;
            message.append_data(NHA_GROUP, data)?;
            Ok(message)
        });
        nexthop_read_group(&message).map(|group| group.into_iter().collect::<Vec<_>>())
    };
    let entry = |id: u32, weight: u8| [&id.to_ne_bytes()[..], &[weight, 0, 0, 0]].concat();
    let data = [
        entry(1, 0),
        entry(0, 1),
        entry(2, 255),
        entry(1, 5),
        entry(3, 254),
    ]
    .concat();
    assert_eq!(read(&data), Ok(vec![(1, 0), (3, 254)]));
    assert_eq!(read(&data[1..]), Err(Errno::EINVAL));
    assert_eq!(read(&[]), Ok(vec![]));
}

#[test]
fn routes_go_with_their_nexthop() {
    let mut m = manager();
    process(&mut m, RTM_NEWNEXTHOP, &simple(7));
    let mut route = Route {
        family: AF_INET,
        dst_prefixlen: 24,
        nexthop_id: 7,
        ..Route::default()
    };
    route.dst = "198.51.100.0".parse().unwrap();
    let route_message = received(|nl| {
        let mut message = Message::new_route(nl, RTM_NEWROUTE, AF_INET, route.protocol)?;
        message.route_set_dst_prefixlen(24)?;
        message.route_set_type(route.route_type)?;
        message.route_set_table(254)?;
        message.append_in_addr(RTA_DST, route.dst)?;
        message.append_u32(RTA_NH_ID, 7)?;
        Ok(message)
    });
    assert_eq!(
        manager_rtnl_process_route(&mut m, &mut { route_message }),
        Ok(true)
    );
    let remembered = route_get(&m, &route).unwrap();
    assert_eq!(nexthop_get_by_id(&m, 7).unwrap().routes.borrow().len(), 1);

    // A change of the nexthop while somebody refers to it keeps its routes, and does not reach the old object.
    let old = nexthop_get_by_id(&m, 7).unwrap();
    process(
        &mut m,
        RTM_NEWNEXTHOP,
        &NextHop {
            gw: None,
            ..simple(7)
        },
    );
    assert!(old.gateway().is_some());
    let new = nexthop_get_by_id(&m, 7).unwrap();
    assert!(new.gateway().is_none() && new.routes.borrow().len() == 1);
    drop((old, new));

    process(&mut m, RTM_DELNEXTHOP, &simple(7));
    assert!(m.routes.is_empty() && m.nexthops_by_id.is_empty());
    assert!(!remembered.exists());
    assert_eq!(Rc::strong_count(&remembered), 1);
}

#[test]
fn foreign_nexthops_may_be_ignored() {
    let mut m = manager();
    m.manage_foreign_nexthops = false;
    assert!(!process(&mut m, RTM_NEWNEXTHOP, &simple(7)));
    assert!(m.nexthops_by_id.is_empty());
}

#[test]
fn when_an_interface_goes_down() {
    let mut m = manager();
    let link = add_link(&mut m, 5, "test0", None);
    let group = |id, members: &[u32]| NextHop {
        group: members.iter().map(|id| (*id, 0)).collect(),
        family: AF_UNSPEC,
        gw: None,
        ifindex: 0,
        ..simple(id)
    };
    let ipv6 = NextHop {
        family: AF_INET6,
        gw: Some("fe80::1".parse().unwrap()),
        ..simple(2)
    };
    for nexthop in [
        simple(1),
        ipv6,
        NextHop {
            ifindex: 6,
            ..simple(3)
        },
        group(10, &[1]),
        group(11, &[1, 2]),
    ] {
        process(&mut m, RTM_NEWNEXTHOP, &nexthop);
    }
    link_forget_nexthops(&mut m, &link);
    let mut left: Vec<_> = m.nexthops_by_id.keys().copied().collect();
    left.sort_unstable();
    assert_eq!(left, [2, 3, 11]);
    assert_eq!(nexthop_get_by_id(&m, 11).unwrap().group, [(2, 0)].into());
}

fn verified(m: &Manager, text: &str) -> Vec<Rc<NextHop>> {
    let mut network = parse_network(m, text);
    network_drop_invalid_nexthops(m, &mut network);
    network.nexthops_by_section.into_values().collect()
}

#[test]
fn nexthop_sections() {
    let mut m = manager();
    let text = "[NextHop]\nId=1\nGateway=192.0.2.1\n\
                [NextHop]\nId=2\nGateway=fe80::1\nOnLink=no\n\
                [NextHop]\nGroup=1:3 2 1:5 0 x 3:0 3:257 4:256\n\
                [NextHop]\nId=1\nBlackhole=yes\n\
                [NextHop]\nId=5\nGateway=192.0.2.1\nFamily=ipv6\n\
                [NextHop]\nId=6\nGroup=1\nBlackhole=yes\n\
                [NextHop]\nId=7\nBlackhole=maybe\n\
                [NextHop]\nId=8\nBlackhole=yes\nOnLink=yes\n";
    let nexthops = verified(&m, text);
    // The first one has the same ID as a later one.
    assert_eq!(
        nexthops.iter().map(|nh| nh.id).collect::<Vec<_>>(),
        [2, 0, 1]
    );
    assert_eq!((nexthops[0].family, nexthops[0].flags), (AF_INET6, 0));
    assert_eq!(nexthops[1].group, [(1, 2), (2, 0), (4, 255)].into());
    assert_eq!((nexthops[2].family, nexthops[2].blackhole), (AF_INET, true));
    assert_eq!(
        verified(&m, "[NextHop]\nGateway=192.0.2.1\n")[0].flags,
        RTNH_F_ONLINK
    );

    m.manage_foreign_nexthops = false;
    assert_eq!(verified(&m, text).len(), 2);
}
