//! The objects on the bus, called over a direct connection.

use nix::sys::socket::{AddressFamily as SocketFamily, SockFlag, SockType, socketpair};
use sd_basic::id128::Id128;
use sd_bus::names::{SD_BUS_ERROR_INVALID_ARGS, SD_BUS_ERROR_UNKNOWN_PROPERTY};
use sd_bus::{Bus, DecodeArgs, EncodeArgs, Processed, Value};
use sd_daemon_shared::bus_event::bus_attach_event;
use sd_daemon_shared::bus_object::bus_add_implementation;
use sd_netlink::linux::{ARPHRD_ETHER, IFF_LOOPBACK};

use super::*;
use crate::networkd_dhcp_server_bus::dhcp_server_callback;
use crate::networkd_link::link_alloc;
use crate::networkd_manager::{BUS_OBJECTS, manager_new};
use crate::networkd_network::network_new;

/// Whoever is at the other end of the only connection that the manager has.
pub struct Peer {
    pub bus: Bus,
    /// Calls and signals from the manager.
    pub messages: Vec<BusMessage>,
}

/// A manager without interfaces.
pub fn manager_with_peer() -> (Manager, Peer) {
    let flags = SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK;
    let (ours, theirs) = socketpair(SocketFamily::Unix, SockType::Stream, None, flags).unwrap();
    let mut m = manager_new(true).unwrap();
    let bus = Bus::new();
    bus.set_fd(ours).unwrap();
    bus.start().unwrap();
    let objects = Rc::clone(&m.daemon.bus_event.objects);
    BUS_OBJECTS
        .iter()
        .try_for_each(|i| bus_add_implementation(&objects, i, &BusObject::Manager))
        .unwrap();
    bus_attach_event(&mut m, &bus, 0).unwrap();

    let peer = Bus::new();
    peer.set_fd(theirs).unwrap();
    peer.set_server(Id128::make("0123456789abcdef0123456789abcdef"))
        .unwrap();
    peer.start().unwrap();
    let mut peer = Peer {
        bus: peer,
        messages: Vec::new(),
    };
    peer.pump(&mut m);
    assert!(bus.is_ready() && peer.bus.is_ready());
    (m, peer)
}

pub fn add_link(m: &mut Manager, ifindex: i32, ifname: &str) -> Rc<Link> {
    let link = Rc::new(link_alloc(
        ifindex,
        ARPHRD_ETHER,
        ifname,
        None,
        String::new(),
    ));
    m.links_by_index.insert(ifindex, Rc::clone(&link));
    m.links_by_name.insert(ifname.into(), Rc::clone(&link));
    link
}

impl Peer {
    /// Lets both sides work until neither has anything to do.
    pub fn pump(&mut self, m: &mut Manager) {
        let mut idle = 0;
        while idle < 2 {
            idle = if sd_event::run(m, 0).unwrap() {
                0
            } else {
                idle + 1
            };
            loop {
                match self.bus.process().unwrap() {
                    Processed::Idle => break,
                    Processed::Progress => idle = 0,
                    Processed::Message(message) => {
                        self.messages.push(message);
                        idle = 0;
                    }
                }
            }
        }
    }

    pub fn call<T: EncodeArgs>(
        &mut self,
        m: &mut Manager,
        path: &str,
        interface: &str,
        member: &str,
        args: &T,
    ) -> BusResult<BusMessage> {
        let mut message = self
            .bus
            .new_method_call(None, path, Some(interface), member)
            .unwrap();
        message.append_args(args).unwrap();
        let cookie = self.bus.send_with_reply(message, 0).unwrap();
        self.pump(m);
        let i = self
            .messages
            .iter()
            .position(|r| r.reply_cookie() == cookie)
            .expect("there is a reply");
        self.messages.remove(i).into_result()
    }

    fn call_manager<T: EncodeArgs>(
        &mut self,
        m: &mut Manager,
        member: &str,
        args: &T,
    ) -> BusResult<BusMessage> {
        self.call(m, MANAGER_PATH, MANAGER_INTERFACE, member, args)
    }

    fn get(
        &mut self,
        m: &mut Manager,
        path: &str,
        interface: &str,
        name: &str,
    ) -> BusResult<String> {
        let args = (interface, name);
        let reply = self.call(m, path, "org.freedesktop.DBus.Properties", "Get", &args)?;
        Ok(format!("{:?}", reply.read::<Value>().unwrap()))
    }
}

fn read<'a, T: DecodeArgs<'a>>(message: &'a BusMessage) -> T {
    message.read_args().unwrap()
}

#[test]
fn links() {
    let (mut m, mut peer) = manager_with_peer();
    let reply = peer.call_manager(&mut m, "ListLinks", &()).unwrap();
    assert_eq!(reply.signature(true), "a(iso)");
    assert!(
        reply
            .read::<Vec<(i32, &str, ObjectPath<'_>)>>()
            .unwrap()
            .is_empty()
    );

    add_link(&mut m, 1, "lo").flags.set(IFF_LOOPBACK);
    add_link(&mut m, 12, "eth0");
    let reply = peer.call_manager(&mut m, "ListLinks", &()).unwrap();
    let paths = [
        "/org/freedesktop/network1/link/_31",
        "/org/freedesktop/network1/link/_312",
    ];
    let links: Vec<(i32, &str, ObjectPath<'_>)> = reply.read().unwrap();
    assert_eq!(
        links,
        [(1, "lo", paths[0].into()), (12, "eth0", paths[1].into())]
    );

    let reply = peer
        .call_manager(&mut m, "GetLinkByName", &("eth0",))
        .unwrap();
    assert_eq!(read::<(i32, ObjectPath<'_>)>(&reply), (12, paths[1].into()));
    let reply = peer.call_manager(&mut m, "GetLinkByIndex", &(1,)).unwrap();
    assert_eq!(
        read::<(String, ObjectPath<'_>)>(&reply),
        ("lo".into(), paths[0].into())
    );

    let e = peer
        .call_manager(&mut m, "GetLinkByName", &("eth1",))
        .unwrap_err();
    assert_eq!(
        (&*e.name, &*e.message),
        (BUS_ERROR_NO_SUCH_LINK, "Link eth1 not known")
    );
    let e = peer.call_manager(&mut m, "RenewLink", &(2,)).unwrap_err();
    assert_eq!(
        (&*e.name, &*e.message),
        (BUS_ERROR_NO_SUCH_LINK, "Link 2 not known")
    );
    let e = peer.call_manager(&mut m, "RenewLink", &(0,)).unwrap_err();
    assert_eq!(
        (&*e.name, &*e.message),
        (SD_BUS_ERROR_INVALID_ARGS, "Invalid interface index")
    );
    let e = peer.call_manager(&mut m, "RenewLink", &(12,)).unwrap_err();
    assert_eq!(&*e.name, "org.freedesktop.network1.UnmanagedInterface");
    assert_eq!(
        e.message,
        "Interface eth0 is not managed by systemd-networkd"
    );

    let introspect = |m: &mut Manager, peer: &mut Peer, path| {
        let reply = peer
            .call(
                m,
                path,
                "org.freedesktop.DBus.Introspectable",
                "Introspect",
                &(),
            )
            .unwrap();
        reply.read::<String>().unwrap()
    };
    let xml = introspect(&mut m, &mut peer, LINK_PATH);
    assert_eq!(xml.matches("<node name=").count(), 2, "{xml}");
    let xml = introspect(&mut m, &mut peer, paths[0]);
    assert!(
        xml.contains(LINK_INTERFACE) && !xml.contains("DHCPv4Client"),
        "{xml}"
    );
}

#[test]
fn link_settings() {
    let (mut m, mut peer) = manager_with_peer();
    add_link(&mut m, 1, "lo").flags.set(IFF_LOOPBACK);
    let link = add_link(&mut m, 2, "eth0");
    let path = link_bus_path(&link);

    let e = peer
        .call_manager(&mut m, "SetLinkLLMNR", &(1, "no"))
        .unwrap_err();
    assert_eq!(
        (&*e.name, &*e.message),
        (
            "org.freedesktop.resolve1.LinkBusy",
            "Link lo is loopback device."
        )
    );

    // By the manager or directly, with the same result.
    peer.call_manager(
        &mut m,
        "SetLinkNTP",
        &(2, vec!["ntp.example.com", "192.0.2.1"]),
    )
    .unwrap();
    assert_eq!(
        link.ntp.borrow().as_deref().unwrap(),
        ["ntp.example.com", "192.0.2.1"]
    );
    let e = peer
        .call(
            &mut m,
            &path,
            LINK_INTERFACE,
            "SetNTP",
            &(vec!["a", "b..c"],),
        )
        .unwrap_err();
    assert_eq!(
        (&*e.name, &*e.message),
        (SD_BUS_ERROR_INVALID_ARGS, "Invalid NTP server: b..c")
    );
    peer.call(
        &mut m,
        &path,
        LINK_INTERFACE,
        "SetNTP",
        &(Vec::<String>::new(),),
    )
    .unwrap();
    assert_eq!(*link.ntp.borrow(), None);

    let dns = vec![
        (AF_INET, vec![192u8, 0, 2, 1], 0u16, ""),
        (AF_INET6, vec![1u8; 16], 5353, "dns.example.com"),
    ];
    peer.call_manager(&mut m, "SetLinkDNSEx", &(2, dns))
        .unwrap();
    let servers = link.dns_settings.borrow().dns.clone().unwrap();
    assert_eq!(
        (servers[0].address, servers[0].port),
        ("192.0.2.1".parse().unwrap(), 0)
    );
    assert_eq!(
        (servers[1].port, servers[1].server_name.as_deref()),
        (5353, Some("dns.example.com"))
    );
    peer.call(
        &mut m,
        &path,
        LINK_INTERFACE,
        "SetDNS",
        &(Vec::<(i32, Vec<u8>)>::new(),),
    )
    .unwrap();
    assert_eq!(
        link.dns_settings.borrow().dns.as_ref().map(Vec::len),
        Some(0)
    );

    let domains = vec![
        ("Example.com", false),
        ("example.COM.", false),
        (".", true),
        ("example.com", true),
    ];
    peer.call_manager(&mut m, "SetLinkDomains", &(2, domains))
        .unwrap();
    let names = |set: &Option<crate::networkd_dns::DnsNameSet>| -> Vec<String> {
        set.iter().flatten().map(|d| d.0.clone()).collect()
    };
    assert_eq!(
        names(&link.dns_settings.borrow().search_domains),
        ["Example.com"]
    );
    assert_eq!(
        names(&link.dns_settings.borrow().route_domains),
        [".", "example.com"]
    );
    for (domain, route_only, message) in [
        ("", false, "Root domain is not suitable as search domain"),
        ("a..b", true, "Invalid search domain a..b"),
    ] {
        let e = peer
            .call_manager(&mut m, "SetLinkDomains", &(2, vec![(domain, route_only)]))
            .unwrap_err();
        assert_eq!(
            (&*e.name, &*e.message),
            (SD_BUS_ERROR_INVALID_ARGS, message)
        );
    }

    peer.call_manager(&mut m, "SetLinkDefaultRoute", &(2, false))
        .unwrap();
    assert_eq!(link.dns_settings.borrow().dns_default_route, Some(false));

    for (manager_method, link_method, name) in [
        ("SetLinkLLMNR", "SetLLMNR", "LLMNR"),
        ("SetLinkMulticastDNS", "SetMulticastDNS", "MulticastDNS"),
        ("SetLinkDNSOverTLS", "SetDNSOverTLS", "DNSOverTLS"),
        ("SetLinkDNSSEC", "SetDNSSEC", "DNSSEC"),
    ] {
        let mode = || {
            let s = link.dns_settings.borrow();
            match name {
                "LLMNR" => s.llmnr.map(|s| s.as_str()),
                "MulticastDNS" => s.mdns.map(|s| s.as_str()),
                "DNSOverTLS" => s.dns_over_tls_mode.map(|s| s.as_str()),
                _ => s.dnssec_mode.map(|s| s.as_str()),
            }
        };
        peer.call_manager(&mut m, manager_method, &(2, "true"))
            .unwrap();
        assert_eq!(mode(), Some("yes"), "{name}");
        peer.call(&mut m, &path, LINK_INTERFACE, link_method, &("",))
            .unwrap();
        let default = match name {
            "LLMNR" => Some("yes"),
            "MulticastDNS" => Some("no"),
            _ => None,
        };
        assert_eq!(mode(), default, "{name}");
        let e = peer
            .call_manager(&mut m, manager_method, &(2, "maybe"))
            .unwrap_err();
        assert_eq!(
            (&*e.name, e.message),
            (
                SD_BUS_ERROR_INVALID_ARGS,
                format!("Invalid {name} setting: maybe")
            )
        );
    }

    peer.call_manager(
        &mut m,
        "SetLinkDNSSECNegativeTrustAnchors",
        &(2, vec!["a.b", "A.b."]),
    )
    .unwrap();
    assert_eq!(
        names(&link.dns_settings.borrow().dnssec_negative_trust_anchors),
        ["a.b"]
    );

    peer.call_manager(&mut m, "RevertLinkDNS", &(2,)).unwrap();
    let settings = link.dns_settings.borrow();
    assert!(
        settings.dns.is_none() && settings.search_domains.is_none() && settings.llmnr.is_none()
    );
}

#[test]
fn properties() {
    let (mut m, mut peer) = manager_with_peer();
    let link = add_link(&mut m, 2, "eth0");
    let path = link_bus_path(&link);

    assert_eq!(
        peer.get(&mut m, MANAGER_PATH, MANAGER_INTERFACE, "OperationalState")
            .unwrap(),
        "String(\"missing\")"
    );
    // Not known yet.
    assert_eq!(
        peer.get(&mut m, MANAGER_PATH, MANAGER_INTERFACE, "OnlineState")
            .unwrap(),
        "String(\"\")"
    );
    assert_eq!(
        peer.get(&mut m, &path, LINK_INTERFACE, "AdministrativeState")
            .unwrap(),
        "String(\"pending\")"
    );
    let rates = peer.get(&mut m, &path, LINK_INTERFACE, "BitRates").unwrap();
    assert_eq!(rates.matches(&u64::MAX.to_string()).count(), 2, "{rates}");

    // There is no client.
    let e = peer
        .get(
            &mut m,
            &path,
            "org.freedesktop.network1.DHCPv4Client",
            "State",
        )
        .unwrap_err();
    assert_eq!(e.name, SD_BUS_ERROR_UNKNOWN_PROPERTY);

    let interface = "org.freedesktop.network1.DHCPServer";
    assert!(peer.get(&mut m, &path, interface, "PoolSize").is_err());
    let server = crate::forward::DhcpServer::new(2).unwrap();
    server
        .configure_pool(Ipv4Addr::new(192, 0, 2, 1), 24, 10, 20)
        .unwrap();
    link.dhcp_server.replace(Some(server));
    assert_eq!(
        peer.get(&mut m, &path, interface, "PoolSize").unwrap(),
        "Uint32(20)"
    );
    assert_eq!(
        peer.get(&mut m, &path, interface, "PoolOffset").unwrap(),
        "Uint32(10)"
    );
    let leases = peer.get(&mut m, &path, interface, "Leases").unwrap();
    assert_eq!(leases, "Array(\"(uayayayayt)\", [])");
    dhcp_server_callback(&mut m, &link);

    peer.pump(&mut m);
    assert_eq!(peer.messages.len(), 1);
    peer.messages.clear();
    link_send_changed(&mut m, &link, &["AdministrativeState"]).unwrap();
    manager_send_changed(&mut m, &["OnlineState"]).unwrap();
    peer.pump(&mut m);
    let signals: Vec<_> = peer
        .messages
        .iter()
        .map(|s| (s.path().unwrap(), s.member().unwrap()))
        .collect();
    assert_eq!(
        signals,
        [
            (&*path, "PropertiesChanged"),
            (MANAGER_PATH, "PropertiesChanged")
        ]
    );
}

#[test]
fn networks() {
    let (mut m, mut peer) = manager_with_peer();
    let mut network = network_new(&m, "/run/systemd/network/25-foo.network", "25-foo");
    network.match_.ifname = vec!["eth*".into()];
    m.networks.insert("25-foo".into(), Rc::new(network));
    let path = "/org/freedesktop/network1/network/_325_2dfoo";

    let get = |m: &mut Manager, peer: &mut Peer, name| {
        peer.get(m, path, "org.freedesktop.network1.Network", name)
            .unwrap()
    };
    assert_eq!(
        get(&mut m, &mut peer, "SourcePath"),
        "String(\"/run/systemd/network/25-foo.network\")"
    );
    assert_eq!(get(&mut m, &mut peer, "Description"), "String(\"\")");
    assert!(get(&mut m, &mut peer, "MatchName").contains("eth*"));
    assert!(
        peer.get(
            &mut m,
            &path[..path.len() - 1],
            "org.freedesktop.network1.Network",
            "SourcePath"
        )
        .is_err()
    );
}
