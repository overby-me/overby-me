//! The objects on the bus, called over a direct connection. That has no names, so what a client is tracked for (lookups that take
//! a while, registering a service) ends with EINVAL.

use nix::sys::socket::{AddressFamily as SocketFamily, SockFlag, SockType, socketpair};
use sd_basic::id128::Id128;
use sd_bus::names::SD_BUS_ERROR_UNKNOWN_OBJECT;
use sd_bus::{Bus, DecodeArgs, DictEntry, EncodeArgs, Processed, Value};
use sd_daemon_shared::bus_event::bus_add_match_async;
use sd_daemon_shared::bus_object::bus_introspect_implementations;
use sd_dns::dns_answer::{DnsAnswerFlags, dns_answer_add};
use sd_dns::dns_packet::{DNS_EDE_RCODE_DNSSEC_BOGUS, DNS_EDE_RCODE_INVALID, DNS_RCODE_SERVFAIL};
use sd_dns::dns_rr::{DnsRData, Srv, dns_resource_record_new, dns_resource_record_new_address};
use sd_dns::dns_type::{DNS_CLASS_IN, DNS_TYPE_A, DNS_TYPE_AAAA, DNS_TYPE_PTR, DNS_TYPE_TXT};
use sd_dns::resolved_def::{SD_RESOLVED_AUTHENTICATED, SD_RESOLVED_CONFIDENTIAL, SD_RESOLVED_DNS};

use super::*;

/// Whoever is at the other end of the only connection that the manager has.
pub struct Peer {
    pub bus: Bus,
    /// Calls and signals from the manager.
    pub messages: Vec<BusMessage>,
}

pub fn manager_with_peer() -> (Manager, Peer) {
    let flags = SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK;
    let (ours, theirs) = socketpair(SocketFamily::Unix, SockType::Stream, None, flags).unwrap();
    let mut m = Manager::new_for_test();
    let bus = Bus::new();
    bus.set_fd(ours).unwrap();
    bus.start().unwrap();
    let objects = m.daemon.bus_event.objects.clone();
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
    let link = Rc::new(Link::with_defaults(ifindex));
    link.ifname.replace(Some(ifname.into()));
    m.links.insert(ifindex, link.clone());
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

    fn send<T: EncodeArgs>(&self, path: &str, interface: &str, member: &str, args: &T) -> u64 {
        let mut message = self
            .bus
            .new_method_call(None, path, Some(interface), member)
            .unwrap();
        message.append_args(args).unwrap();
        self.bus.send_with_reply(message, 0).unwrap()
    }

    fn reply(&mut self, m: &mut Manager, cookie: u64) -> BusResult<BusMessage> {
        self.pump(m);
        let i = self
            .messages
            .iter()
            .position(|r| r.reply_cookie() == cookie)
            .expect("there is a reply");
        self.messages.remove(i).into_result()
    }

    pub fn call<T: EncodeArgs>(
        &mut self,
        m: &mut Manager,
        path: &str,
        interface: &str,
        member: &str,
        args: &T,
    ) -> BusResult<BusMessage> {
        let cookie = self.send(path, interface, member, args);
        self.reply(m, cookie)
    }

    pub fn call_manager<T: EncodeArgs>(
        &mut self,
        m: &mut Manager,
        member: &str,
        args: &T,
    ) -> BusResult<BusMessage> {
        self.call(m, MANAGER_PATH, MANAGER_INTERFACE, member, args)
    }

    /// Name and message.
    pub fn error<T: EncodeArgs>(
        &mut self,
        m: &mut Manager,
        member: &str,
        args: &T,
    ) -> (String, String) {
        let e = self.call_manager(m, member, args).unwrap_err();
        (e.name, e.message)
    }

    pub fn get(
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

    /// A call as the manager got it, which nobody replied to yet.
    fn request(&mut self, m: &mut Manager) -> (BusMessage, u64) {
        let got: Rc<RefCell<Option<BusMessage>>> = Rc::default();
        let (bus, keep) = (m.daemon.bus().unwrap(), got.clone());
        let handler: BusMatchHandler<Manager> = Rc::new(move |_, message| {
            keep.replace(Some(message.clone()));
            true
        });
        let rule = "type='method_call',member='Lookup'";
        let _slot = bus_add_match_async(m, &bus, rule, handler, None).unwrap();
        let cookie = self.send(MANAGER_PATH, MANAGER_INTERFACE, "Lookup", &());
        self.pump(m);
        (got.take().unwrap(), cookie)
    }
}

pub fn read<'a, T: DecodeArgs<'a>>(message: &'a BusMessage) -> T {
    message.read_args().unwrap()
}

fn invalid(message: &str) -> (String, String) {
    (SD_BUS_ERROR_INVALID_ARGS.into(), message.into())
}

fn error(name: &str, message: &str) -> (String, String) {
    (name.into(), message.into())
}

/// What the program of C prints for `--bus-introspect=`, for the path as well as for the interface.
#[test]
fn introspection() {
    let introspect = |pattern| bus_introspect_implementations(pattern, &BUS_OBJECTS).unwrap();
    let interfaces = [
        (
            "/org/freedesktop/resolve1",
            "org.freedesktop.resolve1.Manager",
            include_str!("introspect/manager.xml"),
        ),
        (
            "/org/freedesktop/resolve1/link",
            "org.freedesktop.resolve1.Link",
            include_str!("introspect/link.xml"),
        ),
        (
            "/org/freedesktop/resolve1/dnssd",
            "org.freedesktop.resolve1.DnssdService",
            include_str!("introspect/dnssd.xml"),
        ),
        (
            "/org/freedesktop/resolve1/dns_delegate",
            "org.freedesktop.resolve1.DnsDelegate",
            include_str!("introspect/dns_delegate.xml"),
        ),
        (
            "/org/freedesktop/LogControl1",
            "org.freedesktop.LogControl1",
            include_str!("introspect/log_control.xml"),
        ),
    ];
    let mut list = String::new();
    for (path, interface, expect) in interfaces {
        assert_eq!(introspect(path), expect, "{path}");
        assert_eq!(introspect(interface), expect, "{interface}");
        list += &format!("{path}\t{interface}\n");
    }
    assert_eq!(introspect("list"), list);
}

#[test]
fn resolve_hostname_arguments() {
    let (mut m, mut peer) = manager_with_peer();
    let mut lookup = |ifindex: i32, name: &str, family: i32, flags: u64| {
        peer.error(&mut m, "ResolveHostname", &(ifindex, name, family, flags))
    };
    assert_eq!(
        lookup(-1, "example.com", 0, 0),
        invalid("Invalid interface index")
    );
    assert_eq!(
        lookup(0, "example.com", 1, 0),
        invalid("Unknown address family 1")
    );
    for flags in [SD_RESOLVED_AUTHENTICATED, SD_RESOLVED_NO_TXT, 1 << 63] {
        assert_eq!(
            lookup(0, "example.com", 0, flags),
            invalid("Invalid flags parameter")
        );
    }
    assert_eq!(lookup(0, "a..b", 0, 0), invalid("Invalid hostname 'a..b'"));

    assert_eq!(
        lookup(0, "192.0.2.1", AF_INET6, 0),
        error(
            BUS_ERROR_NO_SUCH_RR,
            "The specified address is not of the requested family."
        )
    );
    assert_eq!(
        lookup(2, "fe80::1%1", AF_INET6, 0),
        error(
            BUS_ERROR_NO_SUCH_RR,
            "The specified address interface index does not match requested interface."
        )
    );

    m.refuse_record_types.extend([DNS_TYPE_A, DNS_TYPE_AAAA]);
    let args = (0, "example.com", 0, 0u64);
    assert_eq!(
        peer.error(&mut m, "ResolveHostname", &args),
        error(BUS_ERROR_DNS_REFUSED, "DNS query type refused.")
    );
}

#[test]
fn resolve_hostname_address() {
    type Reply = (Vec<(i32, i32, Vec<u8>)>, String, u64);

    let (mut m, mut peer) = manager_with_peer();
    let made_up = SD_RESOLVED_SYNTHETIC | SD_RESOLVED_AUTHENTICATED | SD_RESOLVED_CONFIDENTIAL;
    let mut lookup = |ifindex: i32, name: &str, family: i32| -> Reply {
        let args = (ifindex, name, family, 0u64);
        read(&peer.call_manager(&mut m, "ResolveHostname", &args).unwrap())
    };

    let (addresses, canonical, flags) = lookup(0, "192.0.2.1", AF_UNSPEC);
    assert_eq!(addresses, [(0, AF_INET, vec![192, 0, 2, 1])]);
    assert_eq!(
        (&*canonical, flags),
        ("192.0.2.1", made_up | SD_RESOLVED_DNS)
    );

    let address: Ipv6Addr = "2001:db8::1".parse().unwrap();
    let (addresses, canonical, _) = lookup(7, "2001:DB8:0::1", AF_INET6);
    assert_eq!(addresses, [(7, AF_INET6, address.octets().to_vec())]);
    assert_eq!(canonical, "2001:db8::1");

    // The index of the address is as good as one of its own.
    let (addresses, canonical, _) = lookup(0, "fe80::1%1", AF_INET6);
    assert_eq!(addresses[0].0, 1);
    assert_eq!(canonical, "fe80::1%1");
}

#[test]
fn resolve_address_arguments() {
    let (mut m, mut peer) = manager_with_peer();
    let mut lookup = |ifindex: i32, family: i32, address: &[u8], flags: u64| {
        peer.error(&mut m, "ResolveAddress", &(ifindex, family, address, flags))
    };
    let address = [192, 0, 2, 1];
    assert_eq!(
        lookup(-1, AF_INET, &address, 0),
        invalid("Invalid interface index")
    );
    assert_eq!(
        lookup(0, AF_UNSPEC, &address, 0),
        invalid("Unknown address family 0")
    );
    assert_eq!(
        lookup(0, AF_INET6, &address, 0),
        invalid("Invalid address size")
    );
    // There is nothing to search for.
    assert_eq!(
        lookup(0, AF_INET, &address, SD_RESOLVED_NO_SEARCH),
        invalid("Invalid flags parameter")
    );
}

#[test]
fn resolve_record_arguments() {
    let (mut m, mut peer) = manager_with_peer();
    let mut lookup = |ifindex: i32, name: &str, type_: u16, flags: u64| {
        let args = (ifindex, name, DNS_CLASS_IN, type_, flags);
        peer.error(&mut m, "ResolveRecord", &args)
    };
    assert_eq!(
        lookup(-1, "example.com", 1, 0),
        invalid("Invalid interface index")
    );
    assert_eq!(lookup(0, "a..b", 1, 0), invalid("Invalid name 'a..b'"));
    // OPT, AXFR and MD
    assert_eq!(
        lookup(0, "example.com", 41, 0),
        invalid("Specified resource record type 41 may not be used in a query.")
    );
    assert_eq!(
        lookup(0, "example.com", 252, 0),
        error(
            SD_BUS_ERROR_NOT_SUPPORTED,
            "Zone transfers not permitted via this programming interface."
        )
    );
    assert_eq!(
        lookup(0, "example.com", 3, 0),
        error(
            SD_BUS_ERROR_NOT_SUPPORTED,
            "Specified DNS resource record type 3 is obsolete."
        )
    );
    assert_eq!(
        lookup(0, "example.com", 1, SD_RESOLVED_NO_ADDRESS),
        invalid("Invalid flags parameter")
    );
}

#[test]
fn resolve_service_arguments() {
    let (mut m, mut peer) = manager_with_peer();
    fn lookup(
        m: &mut Manager,
        peer: &mut Peer,
        name: &str,
        type_: &str,
        domain: &str,
    ) -> (String, String) {
        peer.error(m, "ResolveService", &(0, name, type_, domain, 0, 0u64))
    }
    let long = "x".repeat(64);
    let args = (-1, "", "_ipp._tcp", "local", 0, 0u64);
    assert_eq!(
        peer.error(&mut m, "ResolveService", &args),
        invalid("Invalid interface index")
    );
    let args = (0, "", "_ipp._tcp", "local", 16, 0u64);
    assert_eq!(
        peer.error(&mut m, "ResolveService", &args),
        invalid("Unknown address family 16")
    );
    let args = (0, "", "_ipp._tcp", "local", 0, SD_RESOLVED_NO_SEARCH);
    assert_eq!(
        peer.error(&mut m, "ResolveService", &args),
        invalid("Invalid flags parameter")
    );
    assert_eq!(
        lookup(&mut m, &mut peer, &long, "_ipp._tcp", "local"),
        invalid(&format!("Invalid service name '{long}'"))
    );
    assert_eq!(
        lookup(&mut m, &mut peer, "Printer", "ipp", "local"),
        invalid("Invalid SRV service type 'ipp'")
    );
    assert_eq!(
        lookup(&mut m, &mut peer, "Printer", "_ipp._tcp", "a..b"),
        invalid("Invalid domain 'a..b'")
    );
    assert_eq!(
        lookup(&mut m, &mut peer, "Printer", "", "local"),
        invalid("Service name cannot be specified without service type.")
    );

    m.refuse_record_types.insert(DNS_TYPE_SRV);
    assert_eq!(
        lookup(&mut m, &mut peer, "Printer", "_ipp._tcp", "local"),
        error(BUS_ERROR_DNS_REFUSED, "DNS query type refused.")
    );
}

#[test]
fn unknown_objects() {
    let (mut m, mut peer) = manager_with_peer();
    add_link(&mut m, 12, "eth0");
    let delegate = DnsDelegate {
        id: "corp-1".into(),
        ..DnsDelegate::default()
    };
    m.delegates.insert("corp-1".into(), Rc::new(delegate));

    let reply = peer.call_manager(&mut m, "GetLink", &(12,)).unwrap();
    let link = "/org/freedesktop/resolve1/link/_312";
    assert_eq!(read::<(ObjectPath<'_>,)>(&reply), (link.into(),));
    for method in ["GetLink", "RevertLink"] {
        assert_eq!(
            peer.error(&mut m, method, &(3,)),
            error(BUS_ERROR_NO_SUCH_LINK, "Link 3 not known")
        );
        assert_eq!(
            peer.error(&mut m, method, &(0,)),
            invalid("Invalid interface index")
        );
    }

    let reply = peer
        .call_manager(&mut m, "GetDelegate", &("corp-1",))
        .unwrap();
    let path = "/org/freedesktop/resolve1/dns_delegate/corp_2d1";
    assert_eq!(read::<(ObjectPath<'_>,)>(&reply), (path.into(),));
    assert_eq!(
        peer.error(&mut m, "GetDelegate", &("corp",)),
        error(BUS_ERROR_NO_SUCH_DELEGATE, "Delegate 'corp' not known")
    );
    let reply = peer.call_manager(&mut m, "ListDelegates", &()).unwrap();
    assert_eq!(
        reply.read::<Vec<(&str, ObjectPath<'_>)>>().unwrap(),
        [("corp-1", path.into())]
    );

    for (path, message) in [
        (
            "/org/freedesktop/resolve1/dnssd/a_2db",
            "DNS-SD service 'a-b' not known",
        ),
        (
            "/org/freedesktop/resolve1/link/_31",
            "DNS-SD service with object path '/org/freedesktop/resolve1/link/_31' does not exist",
        ),
    ] {
        assert_eq!(
            peer.error(&mut m, "UnregisterService", &(ObjectPath::from(path),)),
            error(BUS_ERROR_NO_SUCH_DNSSD_SERVICE, message)
        );
    }
}

#[test]
fn delegate_properties() {
    let (mut m, mut peer) = manager_with_peer();
    let delegate = Rc::new(DnsDelegate {
        id: "corp".into(),
        ..DnsDelegate::default()
    });
    m.delegates.insert("corp".into(), delegate.clone());
    let interface = "org.freedesktop.resolve1.DnsDelegate";
    let mut get = |id: &str, name: &str| {
        let path = format!("/org/freedesktop/resolve1/dns_delegate/{id}");
        peer.get(&mut m, &path, interface, name)
    };

    assert_eq!(get("corp", "DefaultRoute").unwrap(), "Boolean(false)");
    delegate.default_route.set(Some(true));
    assert_eq!(get("corp", "DefaultRoute").unwrap(), "Boolean(true)");
    assert_eq!(get("corp", "DNS").unwrap(), "Array(\"(iiayqs)\", [])");
    assert_eq!(get("corp", "Domains").unwrap(), "Array(\"(sb)\", [])");
    assert_eq!(
        get("corp", "CurrentDNSServer").unwrap(),
        "Struct([Int32(0), Int32(0), Array(\"y\", []), Uint16(0), String(\"\")])"
    );
    assert_eq!(
        get("other", "DNS").unwrap_err().name,
        SD_BUS_ERROR_UNKNOWN_OBJECT
    );
}

/// `txt_datas` as clients send it.
type TxtDatas = Vec<Vec<DictEntry<&'static str, Vec<u8>>>>;

fn service_args(
    id: &'static str,
    type_: &'static str,
    txt: TxtDatas,
) -> (
    &'static str,
    &'static str,
    &'static str,
    u16,
    u16,
    u16,
    TxtDatas,
) {
    (id, "%H", type_, 631, 1, 2, txt)
}

#[test]
fn register_service_arguments() {
    let (mut m, mut peer) = manager_with_peer();
    m.llmnr_hostname = Some("host".into());
    let args = service_args("printer", "_ipp._tcp", Vec::new());
    m.mdns_support = ResolveSupport::Resolve;
    assert_eq!(
        peer.error(&mut m, "RegisterService", &args),
        error(
            SD_BUS_ERROR_NOT_SUPPORTED,
            "Support for MulticastDNS is disabled"
        )
    );
    m.mdns_support = ResolveSupport::Yes;

    let mut register = |args| peer.error(&mut m, "RegisterService", &args);
    assert_eq!(
        register(service_args("a/b", "_ipp._tcp", Vec::new())),
        invalid("DNS-SD service identifier 'a/b' is invalid")
    );
    assert_eq!(
        register(service_args("printer", "ipp", Vec::new())),
        invalid("DNS-SD service type 'ipp' is invalid")
    );
    assert_eq!(
        register(service_args(
            "printer",
            "_ipp._tcp",
            vec![vec![DictEntry("", vec![1])]]
        )),
        invalid("Keys in DNS-SD TXT RRs can't be empty")
    );
    assert_eq!(
        register(service_args(
            "printer",
            "_ipp._tcp",
            vec![vec![DictEntry("ä", vec![1])]]
        )),
        invalid("TXT key 'ä' contains non-ASCII symbols")
    );

    let service = DnssdRegisteredService {
        id: "printer".into(),
        ..DnssdRegisteredService::default()
    };
    m.dnssd_registered_services
        .insert("printer".into(), Rc::new(service));
    assert_eq!(
        peer.error(&mut m, "RegisterService", &args),
        error(
            BUS_ERROR_DNSSD_SERVICE_EXISTS,
            "DNS-SD service 'printer' exists already"
        )
    );
}

#[test]
fn register_service_txt() {
    let read = |txt: TxtDatas| -> Vec<Vec<Vec<u8>>> {
        let mut message = BusMessage::new(sd_bus::MessageType::MethodCall);
        message.append(&txt).unwrap();
        message.seal(1, 0).unwrap();
        read_txt_datas(&message)
            .unwrap()
            .into_iter()
            .map(|t| t.txts)
            .collect()
    };
    assert!(read(Vec::new()).is_empty());
    // Records without any string are left out, and the last one comes first.
    let txts = read(vec![
        vec![
            DictEntry("a", b"1".to_vec()),
            DictEntry("b", b"\0\xff".to_vec()),
        ],
        Vec::new(),
        vec![DictEntry("c", Vec::new())],
    ]);
    assert_eq!(
        txts,
        [
            vec![b"c".to_vec()],
            vec![b"a=1".to_vec(), b"b=\0\xff".to_vec()]
        ]
    );
}

/// A query of a client that was answered with these records, and the cookie of the call.
fn answered_query(
    m: &mut Manager,
    peer: &mut Peer,
    question: &DnsQuestion,
    flags: u64,
    records: &[(i32, Rc<DnsResourceRecord>)],
) -> (Rc<DnsQuery>, u64) {
    let (request, cookie) = peer.request(m);
    let q = dns_query_new(m, question, question, None, 0, flags).unwrap();
    q.bus_request.replace(Some(request));
    q.request_family.set(AF_INET);
    q.state.set(DnsTransactionState::Success);
    q.answer_protocol.set(Some(DnsProtocol::Dns));
    q.answer_family.set(AF_INET);
    q.answer_query_flags.set(SD_RESOLVED_AUTHENTICATED);
    add_records(&q, records);
    (q, cookie)
}

fn add_records(q: &DnsQuery, records: &[(i32, Rc<DnsResourceRecord>)]) {
    let mut answer = q.answer.borrow_mut();
    for (ifindex, rr) in records {
        dns_answer_add(&mut answer, rr, *ifindex, DnsAnswerFlags::empty(), None).unwrap();
    }
}

fn address(address: &str, name: &str) -> Rc<DnsResourceRecord> {
    dns_resource_record_new_address(address.parse().unwrap(), name)
}

fn srv(service: &str, host: &str, port: u16) -> Rc<DnsResourceRecord> {
    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_SRV, service);
    let srv = Srv {
        name: host.into(),
        priority: 1,
        weight: 2,
        port,
    };
    dns_resource_record_new(&key, DnsRData::Srv(srv))
}

#[test]
fn reply_with_addresses() {
    let (mut m, mut peer) = manager_with_peer();
    let question = dns_question_new_address(AF_INET, "Foo.example.com", false).unwrap();
    let records = [
        (2, address("192.0.2.1", "foo.EXAMPLE.com")),
        (0, address("192.0.2.2", "foo.EXAMPLE.com")),
        (0, address("192.0.2.3", "bar.example.com")),
    ];
    let (q, cookie) = answered_query(&mut m, &mut peer, &question, SD_RESOLVED_DNS, &records);
    bus_method_resolve_hostname_complete(&mut m, &q);

    let reply = peer.reply(&mut m, cookie).unwrap();
    assert_eq!(reply.signature(true), "a(iiay)st");
    let (addresses, canonical, flags) = read::<(Vec<(i32, i32, Vec<u8>)>, String, u64)>(&reply);
    assert_eq!(
        addresses,
        [
            (2, AF_INET, vec![192, 0, 2, 1]),
            (0, AF_INET, vec![192, 0, 2, 2])
        ]
    );
    // In the spelling of the server.
    assert_eq!(canonical, "foo.EXAMPLE.com");
    assert_eq!(
        flags & (SD_RESOLVED_DNS | SD_RESOLVED_AUTHENTICATED),
        SD_RESOLVED_DNS | SD_RESOLVED_AUTHENTICATED
    );
    assert!(m.dns_queries.is_empty());
}

#[test]
fn reply_without_records() {
    let (mut m, mut peer) = manager_with_peer();
    let question = dns_question_new_address(AF_INET, "example.com", false).unwrap();
    let complete: [(DnsQueryComplete, &str); 3] = [
        (
            bus_method_resolve_hostname_complete,
            "'example.com' does not have any RR of the requested type",
        ),
        (
            bus_method_resolve_record_complete,
            "Name 'example.com' does not have any RR of the requested type",
        ),
        (
            bus_method_resolve_service_complete,
            "'example.com' does not have any RR of the requested type",
        ),
    ];
    for (complete, message) in complete {
        let (q, cookie) = answered_query(&mut m, &mut peer, &question, SD_RESOLVED_DNS, &[]);
        complete(&mut m, &q);
        let e = peer.reply(&mut m, cookie).unwrap_err();
        assert_eq!((e.name, e.message), error(BUS_ERROR_NO_SUCH_RR, message));
    }

    let a: IpAddr = "192.0.2.1".parse().unwrap();
    let question = dns_question_new_reverse(a).unwrap();
    let (q, cookie) = answered_query(&mut m, &mut peer, &question, SD_RESOLVED_DNS, &[]);
    q.request_address.set(Some(a));
    bus_method_resolve_address_complete(&mut m, &q);
    let e = peer.reply(&mut m, cookie).unwrap_err();
    let message = "Address 192.0.2.1 does not have any RR of requested type";
    assert_eq!((e.name, e.message), error(BUS_ERROR_NO_SUCH_RR, message));
    assert!(m.dns_queries.is_empty());
}

#[test]
fn reply_with_names() {
    let (mut m, mut peer) = manager_with_peer();
    let question = dns_question_new_reverse("192.0.2.1".parse().unwrap()).unwrap();
    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_PTR, "1.2.0.192.in-addr.arpa");
    let rr = dns_resource_record_new(&key, DnsRData::Ptr("foo.example.com.".into()));
    let (q, cookie) = answered_query(&mut m, &mut peer, &question, SD_RESOLVED_DNS, &[(3, rr)]);
    bus_method_resolve_address_complete(&mut m, &q);

    let reply = peer.reply(&mut m, cookie).unwrap();
    assert_eq!(reply.signature(true), "a(is)t");
    let (names, _) = read::<(Vec<(i32, String)>, u64)>(&reply);
    assert_eq!(names, [(3, "foo.example.com".into())]);
}

#[test]
fn reply_with_records() {
    let (mut m, mut peer) = manager_with_peer();
    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "a.b");
    let mut question = dns_question_new(1);
    dns_question_add(&mut question, &key, DnsQuestionFlags::empty()).unwrap();
    let rr = address("192.0.2.1", "a.b");
    rr.ttl.set(258);
    let (q, cookie) = answered_query(&mut m, &mut peer, &question, SD_RESOLVED_DNS, &[(1, rr)]);
    bus_method_resolve_record_complete(&mut m, &q);

    let reply = peer.reply(&mut m, cookie).unwrap();
    assert_eq!(reply.signature(true), "a(iqqay)t");
    let (records, _) = read::<(Vec<(i32, u16, u16, Vec<u8>)>, u64)>(&reply);
    let wire = [
        1, b'a', 1, b'b', 0, 0, 1, 0, 1, 0, 0, 1, 2, 0, 4, 192, 0, 2, 1,
    ];
    assert_eq!(records, [(1, 1, 1, wire.to_vec())]);
}

type SrvData = Vec<(u16, u16, u16, String, Vec<(i32, i32, Vec<u8>)>, String)>;

#[test]
fn reply_with_service() {
    let (mut m, mut peer) = manager_with_peer();
    let (name, type_, domain) = ("Printer", "_ipp._tcp", "example.com");
    let question =
        dns_question_new_service(Some(name), Some(type_), Some(domain), true, false).unwrap();
    let service = "Printer._ipp._tcp.example.com";
    let txt_key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_TXT, service);
    let txt = DnsRData::Txt(vec![b"a=1".to_vec(), Vec::new(), b"b".to_vec()]);
    let records = [
        (0, srv(service, "host.example.com", 631)),
        (0, dns_resource_record_new(&txt_key, txt)),
        (0, srv(service, ".", 0)),
    ];

    // Without looking for addresses.
    let flags = SD_RESOLVED_DNS | SD_RESOLVED_NO_ADDRESS;
    let (q, cookie) = answered_query(&mut m, &mut peer, &question, flags, &records);
    bus_method_resolve_service_complete(&mut m, &q);
    let reply = peer.reply(&mut m, cookie).unwrap();
    assert_eq!(reply.signature(true), "a(qqqsa(iiay)s)aayssst");
    let (srv_data, txt_data, name, type_, domain, _) =
        read::<(SrvData, Vec<Vec<u8>>, String, String, String, u64)>(&reply);
    let host = || "host.example.com".to_string();
    assert_eq!(srv_data[0], (1, 2, 631, host(), Vec::new(), host()));
    assert_eq!(txt_data, [b"a=1".to_vec(), b"b".to_vec()]);
    assert_eq!(
        (&*name, &*type_, &*domain),
        ("Printer", "_ipp._tcp", "example.com")
    );

    // With them, once the query for the host is complete.
    let (q, cookie) = answered_query(&mut m, &mut peer, &question, SD_RESOLVED_DNS, &records);
    let host_question = dns_question_new_address(AF_INET, "host.example.com", false).unwrap();
    let aux = dns_query_new(&mut m, &host_question, &host_question, None, 0, 0).unwrap();
    dns_query_make_auxiliary(&aux, &q).unwrap();
    aux.state.set(DnsTransactionState::Pending);
    resolve_service_all_complete(&mut m, &q);
    peer.pump(&mut m);
    assert!(peer.messages.is_empty() && m.dns_queries.len() == 2);

    aux.state.set(DnsTransactionState::Success);
    aux.answer_protocol.set(Some(DnsProtocol::Dns));
    add_records(&aux, &[(2, address("192.0.2.1", "HOST.example.com"))]);
    resolve_service_hostname_complete(&mut m, &aux);
    let reply = peer.reply(&mut m, cookie).unwrap();
    let (srv_data, ..) = read::<(SrvData, Vec<Vec<u8>>, String, String, String, u64)>(&reply);
    let addresses = vec![(2, AF_INET, vec![192, 0, 2, 1])];
    let canonical = "HOST.example.com".to_string();
    assert_eq!(srv_data, [(1, 2, 631, host(), addresses, canonical)]);
    assert!(m.dns_queries.is_empty());

    // If that fails there is nothing to reply but its error.
    let (q, cookie) = answered_query(&mut m, &mut peer, &question, SD_RESOLVED_DNS, &records);
    let aux = dns_query_new(&mut m, &host_question, &host_question, None, 0, 0).unwrap();
    dns_query_make_auxiliary(&aux, &q).unwrap();
    aux.state.set(DnsTransactionState::Timeout);
    resolve_service_hostname_complete(&mut m, &aux);
    let e = peer.reply(&mut m, cookie).unwrap_err();
    assert_eq!(
        (e.name, e.message),
        error(SD_BUS_ERROR_TIMEOUT, "Query timed out")
    );

    let (q, cookie) = answered_query(&mut m, &mut peer, &question, SD_RESOLVED_DNS, &records);
    let aux = dns_query_new(&mut m, &host_question, &host_question, None, 0, 0).unwrap();
    dns_query_make_auxiliary(&aux, &q).unwrap();
    aux.state.set(DnsTransactionState::Success);
    aux.auxiliary_result.set(Some(Errno::ELOOP));
    resolve_service_all_complete(&mut m, &q);
    let e = peer.reply(&mut m, cookie).unwrap_err();
    let message = "CNAME loop detected, or CNAME resolving disabled on 'host.example.com'";
    assert_eq!((e.name, e.message), error(BUS_ERROR_CNAME_LOOP, message));

    // RFC 2782
    let records = [(0, srv(service, ".", 0))];
    let (q, cookie) = answered_query(&mut m, &mut peer, &question, SD_RESOLVED_DNS, &records);
    bus_method_resolve_service_complete(&mut m, &q);
    let e = peer.reply(&mut m, cookie).unwrap_err();
    let message = format!("'{service}' does not provide the requested service");
    assert_eq!(
        (e.name, e.message),
        error(BUS_ERROR_NO_SUCH_SERVICE, &message)
    );
    assert!(m.dns_queries.is_empty());
}

#[test]
fn reply_with_state() {
    use DnsTransactionState as State;

    let (mut m, mut peer) = manager_with_peer();
    let question = dns_question_new_address(AF_INET, "example.com", false).unwrap();
    let mut reply = |state, set: fn(&DnsQuery)| {
        let (request, cookie) = peer.request(&mut m);
        let q = dns_query_new(&mut m, &question, &question, None, 0, 0).unwrap();
        q.bus_request.replace(Some(request));
        q.state.set(state);
        q.answer_ede_rcode.set(DNS_EDE_RCODE_INVALID);
        set(&q);
        bus_method_resolve_hostname_complete(&mut m, &q);
        let e = peer.reply(&mut m, cookie).unwrap_err();
        (e.name, e.message)
    };
    let nothing = |_: &DnsQuery| ();

    for (state, name, message) in [
        (
            State::NoServers,
            BUS_ERROR_NO_NAME_SERVERS,
            "No appropriate name servers or networks for name found",
        ),
        (State::Timeout, SD_BUS_ERROR_TIMEOUT, "Query timed out"),
        (
            State::AttemptsMaxReached,
            SD_BUS_ERROR_TIMEOUT,
            "All attempts to contact name servers or networks failed",
        ),
        (
            State::InvalidReply,
            BUS_ERROR_INVALID_REPLY,
            "Received invalid reply",
        ),
        (State::Aborted, BUS_ERROR_ABORTED, "Query aborted"),
        (
            State::NoTrustAnchor,
            BUS_ERROR_NO_TRUST_ANCHOR,
            "No suitable trust anchor known",
        ),
        (
            State::RrTypeUnsupported,
            BUS_ERROR_RR_TYPE_UNSUPPORTED,
            "Server does not support requested resource record type",
        ),
        (
            State::NetworkDown,
            BUS_ERROR_NETWORK_DOWN,
            "Network is down",
        ),
        (
            State::NotFound,
            BUS_ERROR_DNS_NXDOMAIN,
            "'example.com' not found",
        ),
        (
            State::NoSource,
            BUS_ERROR_NO_SOURCE,
            "All suitable resolution sources turned off",
        ),
        (
            State::StubLoop,
            BUS_ERROR_STUB_LOOP,
            "Configured DNS server loops back to us",
        ),
    ] {
        assert_eq!(reply(state, nothing), error(name, message));
    }

    assert_eq!(
        reply(State::Errno, |q| q
            .answer_errno
            .set(Some(Errno::ENETUNREACH))),
        error(
            "System.Error.ENETUNREACH",
            "Lookup failed due to system error: Network is unreachable"
        )
    );
    assert_eq!(
        reply(State::DnssecFailed, |q| {
            q.answer_dnssec_result.set(Some(DnssecResult::NoSignature));
        }),
        error(
            BUS_ERROR_DNSSEC_FAILED,
            "DNSSEC validation failed: no-signature"
        )
    );
    assert_eq!(
        reply(State::DnssecFailed, |q| {
            q.answer_dnssec_result
                .set(Some(DnssecResult::UpstreamFailure));
            q.answer_ede_rcode.set(DNS_EDE_RCODE_DNSSEC_BOGUS);
            q.answer_ede_msg.replace(Some("bad key".into()));
        }),
        error(
            BUS_ERROR_DNSSEC_FAILED,
            "DNSSEC validation failed: upstream-failure (DNSSEC Bogus: bad key)"
        )
    );
    assert_eq!(
        reply(State::RcodeFailure, |q| q
            .answer_rcode
            .set(DNS_RCODE_NXDOMAIN)),
        error(BUS_ERROR_DNS_NXDOMAIN, "Name 'example.com' not found")
    );
    assert_eq!(
        reply(State::RcodeFailure, |q| q
            .answer_rcode
            .set(DNS_RCODE_SERVFAIL)),
        error(
            "org.freedesktop.resolve1.DnsError.SERVFAIL",
            "Could not resolve 'example.com', server or network returned error: SERVFAIL"
        )
    );
    assert_eq!(
        reply(State::RcodeFailure, |q| {
            q.answer_rcode.set(DNS_RCODE_SERVFAIL);
            q.answer_ede_rcode.set(DNS_EDE_RCODE_DNSSEC_BOGUS);
        }),
        error(
            "org.freedesktop.resolve1.DnsError.SERVFAIL",
            "Could not resolve 'example.com', server or network returned error: SERVFAIL (DNSSEC Bogus)"
        )
    );
    assert!(m.dns_queries.is_empty());
}

#[test]
fn manager_properties() {
    let (mut m, mut peer) = manager_with_peer();
    m.llmnr_hostname = Some("host".into());
    m.mdns_support = ResolveSupport::Resolve;
    m.n_transactions_total = 7;
    m.n_dnssec_verdict = [1, 2, 3, 4];
    m.trust_anchor
        .negative_by_name
        .insert(DnsName::from("example.com"));
    let mut get = |name: &str| {
        peer.get(&mut m, MANAGER_PATH, MANAGER_INTERFACE, name)
            .unwrap()
    };
    for (name, expect) in [
        ("LLMNRHostname", "String(\"host\")"),
        ("LLMNR", "String(\"no\")"),
        ("MulticastDNS", "String(\"resolve\")"),
        ("DNS", "Array(\"(iiay)\", [])"),
        ("DNSEx", "Array(\"(iiayqs)\", [])"),
        ("FallbackDNS", "Array(\"(iiay)\", [])"),
        ("FallbackDNSEx", "Array(\"(iiayqs)\", [])"),
        (
            "CurrentDNSServer",
            "Struct([Int32(0), Int32(0), Array(\"y\", [])])",
        ),
        ("Domains", "Array(\"(isb)\", [])"),
        ("TransactionStatistics", "Struct([Uint64(0), Uint64(7)])"),
        (
            "CacheStatistics",
            "Struct([Uint64(0), Uint64(0), Uint64(0)])",
        ),
        (
            "DNSSECStatistics",
            "Struct([Uint64(1), Uint64(2), Uint64(3), Uint64(4)])",
        ),
        (
            "DNSSECNegativeTrustAnchors",
            "Array(\"s\", [String(\"example.com\")])",
        ),
        ("DNSStubListener", "String(\"no\")"),
    ] {
        assert_eq!(get(name), expect, "{name}");
    }

    m.llmnr_hostname = None;
    let hostname = peer
        .get(&mut m, MANAGER_PATH, MANAGER_INTERFACE, "LLMNRHostname")
        .unwrap();
    assert_eq!(hostname, "String(\"\")");
}

#[test]
fn properties_changed() {
    let (mut m, mut peer) = manager_with_peer();
    m.llmnr_hostname = Some("host".into());
    manager_send_changed(&mut m, &["LLMNRHostname"]).unwrap();
    peer.pump(&mut m);
    let signal = peer.messages.pop().unwrap();
    assert_eq!(
        (signal.path().unwrap(), signal.member().unwrap()),
        (MANAGER_PATH, "PropertiesChanged")
    );
    let (interface, changed, invalidated) = read::<(
        String,
        Vec<DictEntry<String, sd_bus::Variant<String>>>,
        Vec<String>,
    )>(&signal);
    assert_eq!(interface, MANAGER_INTERFACE);
    assert_eq!(
        (&*changed[0].0, &*changed[0].1.0),
        ("LLMNRHostname", "host")
    );
    assert!(invalidated.is_empty());

    // Nobody to be told.
    let mut m = Manager::new_for_test();
    manager_send_changed(&mut m, &["DNS"]).unwrap();
}
