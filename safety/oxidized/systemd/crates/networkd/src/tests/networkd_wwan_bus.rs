//! ModemManager as far as upstream's test-modem-manager-mock.c has it, with a modem that can fail to connect.

use sd_basic::conf_parser::{ConfigParseFlags, config_item_perf_lookup, config_parse_stream};
use sd_bus::{Error, Value};

use super::*;
use crate::networkd_manager_bus::tests::{Peer, add_link, manager_with_peer};
use crate::networkd_network::network_new;

const MODEM: &str = "/org/freedesktop/ModemManager1/Modem/0";
const BEARER: &str = "/org/freedesktop/ModemManager1/Bearer/0";

type Properties = Vec<DictEntry<&'static str, Value>>;

fn string(s: &str) -> Value {
    s.into()
}

fn config(l: Vec<(&str, Value)>) -> Value {
    let entry = |(k, v)| Value::DictEntry(Box::new((string(k), Value::Variant(Box::new(v)))));
    Value::Array("{sv}".into(), l.into_iter().map(entry).collect())
}

fn modem_properties(state: i32) -> Properties {
    let port = |name: &str, port_type: u32| Value::Struct(vec![string(name), port_type.into()]);
    vec![
        DictEntry(
            "Bearers",
            Value::Array("o".into(), vec![ObjectPath::from(BEARER).into()]),
        ),
        DictEntry("State", state.into()),
        DictEntry("StateFailedReason", 0u32.into()),
        DictEntry("Manufacturer", string("MockModem")),
        DictEntry("Model", string("Virtual")),
        DictEntry(
            "Ports",
            Value::Array("(su)".into(), vec![port("cdc-wdm0", 6), port("wwan0", 2)]),
        ),
    ]
}

fn bearer_properties(connected: bool) -> Properties {
    let ip4 = config(vec![
        ("method", 2u32.into()),
        ("address", string("10.0.0.2")),
        ("prefix", 24u32.into()),
        ("dns1", string("10.0.0.53")),
        ("dns2", string("10.0.0.54")),
        ("gateway", string("10.0.0.1")),
        ("mtu", 1500u32.into()),
    ]);
    let ip6 = config(vec![
        ("method", 2u32.into()),
        ("address", string("2001:db8::2")),
        ("prefix", 64u32.into()),
        ("gateway", string("2001:db8::1")),
    ]);
    vec![
        DictEntry("Interface", string("wwan0")),
        DictEntry("Connected", connected.into()),
        DictEntry("Ip4Config", ip4),
        DictEntry("Ip6Config", ip6),
        DictEntry("Properties", config(vec![("apn", string("internet.test"))])),
    ]
}

/// Answers all calls so far. Returns the arguments of those to connect.
fn serve(m: &mut Manager, peer: &mut Peer, state: i32) -> Vec<String> {
    let mut connects = Vec::new();
    loop {
        peer.pump(m);
        let calls = std::mem::take(&mut peer.messages);
        if calls.is_empty() {
            return connects;
        }
        for call in calls {
            match call.member().unwrap() {
                "ListNames" => call
                    .reply_method_return(&(vec!["org.freedesktop.DBus", MODEM_MANAGER],))
                    .unwrap(),
                "GetManagedObjects" => {
                    let other = DictEntry(
                        "org.freedesktop.ModemManager1.Modem.Simple",
                        Properties::new(),
                    );
                    let interfaces =
                        vec![other, DictEntry(MODEM_INTERFACE, modem_properties(state))];
                    let objects = vec![DictEntry(ObjectPath::from(MODEM), interfaces)];
                    call.reply_method_return(&(objects,)).unwrap();
                }
                "GetAll" => {
                    assert_eq!(call.path(), Some(BEARER));
                    let properties = bearer_properties(state == MM_MODEM_STATE_CONNECTED);
                    call.reply_method_return(&("org.freedesktop.ModemManager1.Bearer", properties))
                        .unwrap();
                }
                "Connect" => {
                    connects.push(format!(
                        "{:?}",
                        call.read::<Vec<DictEntry<&str, Value>>>().unwrap()
                    ));
                    call.reply_method_error(&Error::new(
                        "org.freedesktop.DBus.Error.Failed",
                        "no signal",
                    ))
                    .unwrap();
                }
                "Disconnect" => assert!(!call.expect_reply()),
                other => panic!("unexpected {other}"),
            }
        }
    }
}

fn setup() -> (Manager, Peer, Rc<Link>) {
    let (mut m, peer) = manager_with_peer();
    peer.bus.set_sender(Some(MODEM_MANAGER)).unwrap();
    let mut network = network_new(&m, "/run/systemd/network/25-wwan.network", "25-wwan");
    let text = "[MobileNetwork]\nAPN=internet.test\nAllowedAuthenticationMechanisms=pap chap bogus\nIPFamily=both\n\
                User=me\nPIN=0000\nAllowRoaming=no\nRouteMetric=30\nUseGateway=yes\n";
    let lookup = config_item_perf_lookup(network_items);
    let flags = ConfigParseFlags::WARN;
    config_parse_stream(
        None,
        "",
        &mut text.as_bytes(),
        Some(&["MobileNetwork"]),
        &lookup,
        flags,
        &mut network,
    )
    .unwrap();
    assert_eq!((network.mm_allowed_auth, network.mm_ip_family), (6, 4));
    assert_eq!(
        (
            network.mm_route_metric,
            network.mm_route_metric_set,
            network.mm_use_gateway
        ),
        (30, true, Some(true))
    );

    let link = add_link(&mut m, 5, "wwan0");
    link.network_cell.replace(Some(Rc::new(network)));
    link.state.set(LinkState::Configuring);
    (m, peer, link)
}

fn signal(peer: &Peer, path: &str, interface: &str, properties: Properties) {
    let mut message = peer
        .bus
        .new_signal(path, PROPERTIES, "PropertiesChanged")
        .unwrap();
    message
        .append_args(&(interface, properties, Vec::<String>::new()))
        .unwrap();
    peer.bus.send(message).unwrap();
}

#[test]
fn connected_modem() {
    let (mut m, mut peer, link) = setup();
    manager_match_mm_signals(&mut m).unwrap();
    manager_notify_mm_bus_connected(&mut m).unwrap();
    assert!(serve(&mut m, &mut peer, MM_MODEM_STATE_CONNECTED).is_empty());

    let modem = link_get_modem(&m, &link).unwrap();
    assert_eq!(
        (&*modem.path, &*modem_name(&modem)),
        (MODEM, "MockModem Virtual")
    );
    let b = link_get_bearer(&m, &link).unwrap();
    assert!(b.connected.get() && b.slot_getall.borrow().is_none());
    assert_eq!(
        (b.ip4.address.get(), b.ip4.prefixlen.get()),
        (Ipv4Addr::new(10, 0, 0, 2), 24)
    );
    assert_eq!(
        b.ip6.gateway.get(),
        "2001:db8::1".parse::<Ipv6Addr>().unwrap()
    );
    assert_eq!(
        b.dns
            .borrow()
            .iter()
            .map(|a| a.address.to_string())
            .collect::<Vec<_>>(),
        ["10.0.0.53", "10.0.0.54"]
    );
    // The addresses are static.
    assert!(!link_dhcp_enabled_by_bearer(&m, &link, AF_INET));

    let count = |m: &Manager, t| {
        m.request_queue
            .iter()
            .filter(|r| r.request_type == t)
            .count()
    };
    assert_eq!(
        (
            count(&m, RequestType::Address),
            count(&m, RequestType::Route)
        ),
        (2, 2)
    );
    assert_eq!(link.bearer_messages.get(), 4);
    assert!(!link.bearer_configured.get());

    // The bearer is gone when it does not reply anymore, the modem when a signal says so.
    signal(
        &peer,
        BEARER,
        "org.freedesktop.ModemManager1.Bearer",
        vec![DictEntry("Connected", false.into())],
    );
    peer.pump(&mut m);
    assert!(!b.connected.get() && link_get_bearer(&m, &link).is_some());
    let manager = "org.freedesktop.DBus.ObjectManager";
    let mut message = peer
        .bus
        .new_signal(MODEM_MANAGER_PATH, manager, "InterfacesRemoved")
        .unwrap();
    message
        .append_args(&(ObjectPath::from(MODEM), vec![MODEM_INTERFACE]))
        .unwrap();
    peer.bus.send(message).unwrap();
    peer.pump(&mut m);
    assert!(m.modems_by_path.is_empty() && link_get_bearer(&m, &link).is_none());
    assert!(link_dhcp_enabled_by_bearer(&m, &link, AF_INET));
}

#[test]
fn reconnect() {
    let (mut m, mut peer, link) = setup();
    manager_match_mm_signals(&mut m).unwrap();
    manager_notify_mm_bus_connected(&mut m).unwrap();
    let registered = 8;
    assert!(serve(&mut m, &mut peer, registered).is_empty());
    let modem = link_get_modem(&m, &link).unwrap();
    assert_eq!(modem.reconnect_state.get(), ModemReconnectState::Done);
    assert!(!link_get_bearer(&m, &link).unwrap().connected.get());

    // Without a bus in between there is no reply to AddMatch(), which is when we begin to connect otherwise. Here it takes a signal.
    signal(
        &peer,
        MODEM,
        MODEM_INTERFACE,
        vec![DictEntry("State", 9i32.into())],
    );
    let connects = serve(&mut m, &mut peer, registered);
    assert_eq!(connects.len(), 1);
    for word in [
        "apn",
        "internet.test",
        "allow-roaming",
        "allowed-auth",
        "ip-type",
        "user",
        "pin",
        "0000",
    ] {
        assert!(connects[0].contains(word), "{word} in {}", connects[0]);
    }
    assert!(
        !connects[0].contains("password") && !connects[0].contains("operator-id"),
        "{}",
        connects[0]
    );
    assert_eq!(modem.reconnect_state.get(), ModemReconnectState::Waiting);

    // It failed, so that only the timer or another .network file make it try again. That timer does not matter here.
    let timer = m.daemon.event.add_defer(Rc::new(|_, _, _| Ok(()))).unwrap();
    m.daemon.event.remove(timer);
    on_periodic_timer(&mut m, timer);
    assert_eq!(serve(&mut m, &mut peer, registered).len(), 1);
    link_modem_reconfigure(&mut m, &link).unwrap();
    assert_eq!(serve(&mut m, &mut peer, registered).len(), 1);

    // Not with a locked SIM, nor if the modem is out of order.
    modem.state.set(MM_MODEM_STATE_LOCKED);
    on_periodic_timer(&mut m, timer);
    modem.state.set(-1);
    modem.state_fail_reason.set(2);
    on_periodic_timer(&mut m, timer);
    link_modem_reconfigure(&mut m, &link).unwrap();
    assert!(serve(&mut m, &mut peer, registered).is_empty());

    // Traffic counters say nothing about the state.
    signal(
        &peer,
        MODEM,
        MODEM_INTERFACE,
        vec![DictEntry("SignalQuality", 5u32.into())],
    );
    assert!(serve(&mut m, &mut peer, registered).is_empty());
    signal(
        &peer,
        MODEM,
        MODEM_INTERFACE,
        vec![DictEntry("StateFailedReason", 0u32.into())],
    );
    assert_eq!(serve(&mut m, &mut peer, registered).len(), 1);

    let dbus = "org.freedesktop.DBus";
    peer.bus.set_sender(Some(dbus)).unwrap();
    let mut message = peer
        .bus
        .new_signal("/org/freedesktop/DBus", dbus, "NameOwnerChanged")
        .unwrap();
    message.append_args(&(MODEM_MANAGER, ":1.5", "")).unwrap();
    peer.bus.send(message).unwrap();
    peer.pump(&mut m);
    assert!(m.modems_by_path.is_empty());
}

#[test]
fn malformed_properties() {
    let (mut m, mut peer, link) = setup();
    manager_match_mm_signals(&mut m).unwrap();
    manager_notify_mm_bus_connected(&mut m).unwrap();
    serve(&mut m, &mut peer, MM_MODEM_STATE_CONNECTED);
    let b = link_get_bearer(&m, &link).unwrap();
    for (key, value) in [
        ("prefix", 33u32.into()),
        ("address", string("2001:db8::2")),
        ("address", string("")),
        ("gateway", string("foo")),
        ("dns1", string("")),
        // Another type is ignored.
        ("method", string("2")),
    ] {
        let ip4 = config(vec![(key, value)]);
        signal(
            &peer,
            BEARER,
            "org.freedesktop.ModemManager1.Bearer",
            vec![DictEntry("Ip4Config", ip4)],
        );
        peer.pump(&mut m);
    }
    assert_eq!(
        (b.ip4.address.get(), b.ip4.prefixlen.get()),
        (Ipv4Addr::new(10, 0, 0, 2), 24)
    );
    assert_eq!(
        (b.ip4.gateway.get(), b.ip4.method.get()),
        (Ipv4Addr::new(10, 0, 0, 1), 2)
    );
    assert_eq!(b.dns.borrow().len(), 2);
}
