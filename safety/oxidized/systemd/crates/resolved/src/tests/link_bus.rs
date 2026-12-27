//! The settings of links, changed over a direct connection.

use sd_basic::tmpfile_util::mkdtemp_malloc;
use sd_bus::names::{BUS_ERROR_NO_SUCH_LINK, SD_BUS_ERROR_INVALID_ARGS};

use super::*;
use crate::bus::tests::{Peer, add_link, manager_with_peer};
use crate::dns_scope::{DnsScopeOrigin, dns_scope_new};

const LINK_INTERFACE: &str = "org.freedesktop.resolve1.Link";

struct Settings {
    m: Manager,
    peer: Peer,
    link: Rc<Link>,
    dir: String,
}

impl Drop for Settings {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A link that saves its settings in a directory of the test. `None` for root, who would write a `resolv.conf` for the system, too.
fn settings() -> Option<Settings> {
    if nix::unistd::getuid().is_root() {
        eprintln!("skipped: root would write to /run/systemd/resolve/");
        return None;
    }
    let (mut m, peer) = manager_with_peer();
    let dir = mkdtemp_malloc(None).unwrap();
    let mut link = Link::with_defaults(2);
    link.ifname = RefCell::new(Some("eth0".into()));
    link.state_file = format!("{dir}/2");
    let link = Rc::new(link);
    m.links.insert(2, link.clone());
    Some(Settings { m, peer, link, dir })
}

impl Settings {
    /// Of the object of the link.
    fn call<T: sd_bus::EncodeArgs>(&mut self, member: &str, args: &T) -> (String, String) {
        let path = link_bus_path(&self.link);
        let r = self
            .peer
            .call(&mut self.m, &path, LINK_INTERFACE, member, args);
        r.map_or_else(|e| (e.name, e.message), |_| ok())
    }

    /// The method of the manager for the link.
    fn call_manager<T: sd_bus::EncodeArgs>(&mut self, member: &str, args: &T) -> (String, String) {
        let r = self.peer.call_manager(&mut self.m, member, args);
        r.map_or_else(|e| (e.name, e.message), |_| ok())
    }

    fn get(&mut self, name: &str) -> String {
        let path = link_bus_path(&self.link);
        self.peer
            .get(&mut self.m, &path, LINK_INTERFACE, name)
            .unwrap()
    }

    /// Empty if the link has no settings to be saved.
    fn saved(&self) -> String {
        std::fs::read_to_string(&self.link.state_file).unwrap_or_default()
    }
}

fn ok() -> (String, String) {
    ("ok".into(), String::new())
}

fn invalid(message: &str) -> (String, String) {
    (SD_BUS_ERROR_INVALID_ARGS.into(), message.into())
}

fn limits(message: &str) -> (String, String) {
    (SD_BUS_ERROR_LIMITS_EXCEEDED.into(), message.into())
}

#[test]
fn busy() {
    let (mut m, mut peer) = manager_with_peer();
    add_link(&mut m, 1, "lo").flags.set(IFF_LOOPBACK);
    add_link(&mut m, 2, "eth0").is_managed.set(true);

    let dns: Vec<(i32, Vec<u8>)> = Vec::new();
    let dns_ex: Vec<(i32, Vec<u8>, u16, &str)> = Vec::new();
    let domains: Vec<(&str, bool)> = Vec::new();
    let names: Vec<&str> = Vec::new();
    for (ifindex, message) in [
        (1, "Link lo is loopback device."),
        (2, "Link eth0 is managed."),
    ] {
        let mut check =
            |member: &str, args: &dyn Fn(&mut Peer, &mut Manager) -> (String, String)| {
                assert_eq!(
                    args(&mut peer, &mut m),
                    (BUS_ERROR_LINK_BUSY.into(), message.into()),
                    "{member}"
                );
            };
        check("DNS", &|p, m| {
            p.error(m, "SetLinkDNS", &(ifindex, dns.clone()))
        });
        check("DNSEx", &|p, m| {
            p.error(m, "SetLinkDNSEx", &(ifindex, dns_ex.clone()))
        });
        check("Domains", &|p, m| {
            p.error(m, "SetLinkDomains", &(ifindex, domains.clone()))
        });
        check("DefaultRoute", &|p, m| {
            p.error(m, "SetLinkDefaultRoute", &(ifindex, true))
        });
        for member in [
            "SetLinkLLMNR",
            "SetLinkMulticastDNS",
            "SetLinkDNSOverTLS",
            "SetLinkDNSSEC",
        ] {
            // Before anybody looks at the argument.
            check(member, &|p, m| p.error(m, member, &(ifindex, "maybe")));
        }
        check("NTAs", &|p, m| {
            p.error(
                m,
                "SetLinkDNSSECNegativeTrustAnchors",
                &(ifindex, names.clone()),
            )
        });
        check("RevertLink", &|p, m| p.error(m, "RevertLink", &(ifindex,)));
    }
    let unknown = (
        BUS_ERROR_NO_SUCH_LINK.into(),
        "Link 3 not known".to_string(),
    );
    assert_eq!(peer.error(&mut m, "SetLinkLLMNR", &(3, "yes")), unknown);
}

#[test]
fn objects() {
    let (mut m, mut peer) = manager_with_peer();
    add_link(&mut m, 1, "lo");
    add_link(&mut m, 12, "eth0");
    let mut introspect = |path: &str| {
        let interface = "org.freedesktop.DBus.Introspectable";
        let reply = peer.call(&mut m, path, interface, "Introspect", &());
        reply.map(|reply| reply.read::<String>().unwrap())
    };
    let xml = introspect(LINK_PATH).unwrap();
    for node in ["_31", "_312"] {
        assert!(xml.contains(&format!("<node name=\"{node}\"/>")), "{xml}");
    }
    let xml = introspect(&format!("{LINK_PATH}/_312")).unwrap();
    assert!(xml.contains(LINK_INTERFACE), "{xml}");
    for path in ["_32", "eth0", "_2d1"] {
        assert!(introspect(&format!("{LINK_PATH}/{path}")).is_err());
    }
}

#[test]
fn dns_servers() {
    let Some(mut s) = settings() else { return };
    let v4 = |last: u8| (AF_INET, vec![192u8, 0, 2, last]);
    assert_eq!(s.call_manager("SetLinkDNS", &(2, vec![v4(1), v4(2)])), ok());
    let addresses = |s: &Settings| -> Vec<String> {
        s.link
            .dns_servers
            .to_vec()
            .iter()
            .map(|s| s.address.to_string())
            .collect()
    };
    assert_eq!(addresses(&s), ["192.0.2.1", "192.0.2.2"]);
    assert!(s.saved().contains("SERVERS="), "{}", s.saved());

    // Servers that stay are the same objects, with what was learnt about them.
    let first = s.link.dns_servers.first().unwrap();
    assert_eq!(s.call("SetDNS", &(vec![v4(3), v4(1)],)), ok());
    assert_eq!(addresses(&s), ["192.0.2.3", "192.0.2.1"]);
    assert!(Rc::ptr_eq(&first, &s.link.dns_servers.last().unwrap()));

    let v6: Ipv6Addr = "2001:db8::1".parse().unwrap();
    let servers = vec![
        (AF_INET, vec![192u8, 0, 2, 1], 853u16, "dns.example.com"),
        (AF_INET6, v6.octets().to_vec(), 5353, ""),
    ];
    assert_eq!(s.call("SetDNSEx", &(servers,)), ok());
    let list = s.link.dns_servers.to_vec();
    assert_eq!(
        (list[0].port, list[0].server_name.as_deref()),
        (0, Some("dns.example.com"))
    );
    assert_eq!((list[1].port, &list[1].server_name), (5353, &None));
    let bytes = "Byte(192), Byte(0), Byte(2), Byte(1)";
    let first = format!("Int32(2), Array(\"y\", [{bytes}])");
    let property = s.get("DNSEx");
    assert!(
        property.contains(&format!(
            "Struct([{first}, Uint16(0), String(\"dns.example.com\")])"
        )),
        "{property}"
    );
    let property = s.get("DNS");
    assert!(
        property.contains(&format!("Struct([{first}])")),
        "{property}"
    );
    // That of the manager tells the link as well.
    let path = "/org/freedesktop/resolve1";
    let interface = "org.freedesktop.resolve1.Manager";
    let property = s.peer.get(&mut s.m, path, interface, "DNS").unwrap();
    assert!(
        property.contains(&format!("Struct([Int32(2), {first}])")),
        "{property}"
    );

    for address in [[0u8, 0, 0, 0], [127, 0, 0, 53], [127, 0, 0, 54]] {
        assert_eq!(
            s.call("SetDNS", &(vec![(AF_INET, address.to_vec())],)),
            invalid("Invalid DNS server address")
        );
    }
    assert_eq!(
        s.call("SetDNS", &(vec![(AF_INET, vec![1u8])],)),
        invalid("Invalid address size")
    );
    assert_eq!(s.link.dns_servers.len(), 2);

    assert_eq!(s.call("SetDNS", &(Vec::<(i32, Vec<u8>)>::new(),)), ok());
    assert!(s.link.dns_servers.is_empty());
    assert_eq!(s.saved(), "");
}

#[test]
fn search_domains() {
    let Some(mut s) = settings() else { return };
    let domains = |s: &Settings| -> Vec<(String, bool)> {
        s.link
            .search_domains
            .to_vec()
            .iter()
            .map(|d| (d.name.clone(), d.route_only.get()))
            .collect()
    };
    assert_eq!(
        s.call_manager(
            "SetLinkDomains",
            &(2, vec![("example.com", false), (".", true)])
        ),
        ok()
    );
    assert_eq!(
        domains(&s),
        [("example.com".into(), false), (".".into(), true)]
    );
    let expect = "Array(\"(sb)\", [Struct([String(\"example.com\"), Boolean(false)]), Struct([String(\".\"), Boolean(true)])])";
    assert_eq!(s.get("Domains"), expect);

    // The same name for routing only.
    assert_eq!(
        s.call(
            "SetDomains",
            &(vec![("a.b", false), ("example.com", true)],)
        ),
        ok()
    );
    assert_eq!(
        domains(&s),
        [("a.b".into(), false), ("example.com".into(), true)]
    );

    assert_eq!(
        s.call("SetDomains", &(vec![("a..b", false)],)),
        invalid("Invalid search domain a..b")
    );
    assert_eq!(
        s.call("SetDomains", &(vec![(".", false)],)),
        invalid("Root domain is not suitable as search domain")
    );
    let many: Vec<(String, bool)> = (0..LINK_SEARCH_DOMAINS_MAX)
        .map(|i| (format!("d{i}.example"), false))
        .collect();
    let more: Vec<(String, bool)> = many.iter().cloned().chain([("e".into(), false)]).collect();
    assert_eq!(
        s.call("SetDomains", &(more,)),
        limits("Too many search domains per link")
    );
    assert_eq!(s.link.search_domains.len(), 2);
    // There is only room for them if the previous ones go first.
    assert_eq!(s.call("SetDomains", &(many,)), ok());
    assert_eq!(s.link.search_domains.len(), LINK_SEARCH_DOMAINS_MAX);

    assert_eq!(s.call("SetDomains", &(Vec::<(&str, bool)>::new(),)), ok());
    assert!(s.link.search_domains.is_empty());
}

#[test]
fn modes() {
    let Some(mut s) = settings() else { return };
    assert_eq!(s.call("SetDefaultRoute", &(false,)), ok());
    assert_eq!(s.link.default_route.get(), Some(false));
    assert_eq!(s.get("DefaultRoute"), "Boolean(false)");
    assert!(s.saved().contains("DEFAULT_ROUTE=no"), "{}", s.saved());
    assert_eq!(s.call_manager("SetLinkDefaultRoute", &(2, true)), ok());
    assert_eq!(s.link.default_route.get(), Some(true));

    for (manager_method, link_method, name) in [
        ("SetLinkLLMNR", "SetLLMNR", "LLMNR"),
        ("SetLinkMulticastDNS", "SetMulticastDNS", "MulticastDNS"),
        ("SetLinkDNSOverTLS", "SetDNSOverTLS", "DNSOverTLS"),
        ("SetLinkDNSSEC", "SetDNSSEC", "DNSSEC"),
    ] {
        let mode = |l: &Link| match name {
            "LLMNR" => Some(l.llmnr_support.get().as_str()),
            "MulticastDNS" => Some(l.mdns_support.get().as_str()),
            "DNSOverTLS" => l.dns_over_tls_mode.get().map(|mode| mode.as_str()),
            _ => l.dnssec_mode.get().map(|mode| mode.as_str()),
        };
        assert_eq!(s.call_manager(manager_method, &(2, "off")), ok());
        assert_eq!(mode(&s.link), Some("no"), "{name}");
        assert_eq!(s.get(name), "String(\"no\")");
        assert_eq!(
            s.call(link_method, &("maybe",)),
            invalid(&format!("Invalid {name} setting: maybe"))
        );
        // An empty string stands for the default.
        assert_eq!(s.call(link_method, &("",)), ok());
        let default = matches!(name, "LLMNR" | "MulticastDNS").then_some("yes");
        assert_eq!(mode(&s.link), default, "{name}");
    }
}

#[test]
fn negative_trust_anchors() {
    let Some(mut s) = settings() else { return };
    let method = "SetDNSSECNegativeTrustAnchors";
    assert_eq!(
        s.call_manager(
            "SetLinkDNSSECNegativeTrustAnchors",
            &(2, vec!["a.b", "A.b.", "c"])
        ),
        ok()
    );
    let property = s.get("DNSSECNegativeTrustAnchors");
    assert_eq!(property, "Array(\"s\", [String(\"a.b\"), String(\"c\")])");
    assert!(s.saved().contains("NTAS="), "{}", s.saved());

    assert_eq!(
        s.call(method, &(vec!["a", "b..c"],)),
        invalid("Invalid negative trust anchor domain: b..c")
    );
    let many = vec!["a"; LINK_NEGATIVE_TRUST_ANCHORS_MAX + 1];
    assert_eq!(
        s.call(method, &(many,)),
        limits("Too many negative trust anchors per link")
    );
    assert_eq!(s.link.dnssec_negative_trust_anchors.borrow().len(), 2);
    assert_eq!(s.call(method, &(Vec::<&str>::new(),)), ok());
    assert!(s.link.dnssec_negative_trust_anchors.borrow().is_empty());
}

#[test]
fn revert() {
    let Some(mut s) = settings() else { return };
    let dns = vec![(AF_INET, vec![192u8, 0, 2, 1])];
    assert_eq!(s.call("SetDNS", &(dns,)), ok());
    assert_eq!(s.call("SetDomains", &(vec![("a.b", true)],)), ok());
    assert_eq!(s.call("SetLLMNR", &("no",)), ok());
    assert_eq!(s.call("SetDNSSEC", &("yes",)), ok());
    assert_ne!(s.saved(), "");

    s.peer.messages.clear();
    assert_eq!(s.call_manager("RevertLink", &(2,)), ok());
    let link = &s.link;
    assert!(link.dns_servers.is_empty() && link.search_domains.is_empty());
    assert_eq!(
        (link.llmnr_support.get(), link.dnssec_mode.get()),
        (ResolveSupport::Yes, None)
    );
    assert_eq!(s.saved(), "");
    let signals: Vec<_> = s
        .peer
        .messages
        .iter()
        .map(|message| (message.path().unwrap(), message.member().unwrap()))
        .collect();
    assert_eq!(
        signals,
        [("/org/freedesktop/resolve1", "PropertiesChanged")]
    );
}

#[test]
fn scopes() {
    let mut m = Manager::new_for_test();
    let l = Rc::new(Link::with_defaults(2));
    assert_eq!(scopes_mask(&l), 0);
    let mut new = |protocol, family| {
        let link = Some(&l);
        dns_scope_new(&mut m, DnsScopeOrigin::Link, link, None, protocol, family).ok()
    };
    l.unicast_scope.set(new(DnsProtocol::Dns, AF_UNSPEC));
    assert_eq!(scopes_mask(&l), SD_RESOLVED_DNS);
    l.llmnr_ipv6_scope.set(new(DnsProtocol::Llmnr, AF_INET6));
    l.mdns_ipv4_scope.set(new(DnsProtocol::Mdns, AF_INET));
    let mask = SD_RESOLVED_DNS | SD_RESOLVED_LLMNR_IPV6 | SD_RESOLVED_MDNS_IPV4;
    assert_eq!(scopes_mask(&l), mask);
}
