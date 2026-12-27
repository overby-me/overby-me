//! `src/resolve/test-dns-browse-services.c`

use sd_basic::socket_util::socketpair;
use sd_daemon_shared::{AttachedServer, VarlinkServer};
use sd_dns::dns_answer::{DnsAnswerFlags, dns_answer_add, dns_answer_new};
use sd_dns::dns_rr::{DnsRData, dns_resource_key_new, dns_resource_record_new_full};
use sd_dns::dns_type::{DNS_CLASS_IN, DNS_TYPE_PTR};

use sd_varlink::{ServerFlags, Step, Varlink};

use super::*;
use crate::dns_cache::dns_cache_flush;
use crate::dns_scope::tests::with_env;

fn new_test_service_rr(ttl: u32) -> Rc<DnsResourceRecord> {
    let rr = dns_resource_record_new_full(
        DNS_CLASS_IN,
        DNS_TYPE_PTR,
        "_http._tcp.local",
        DnsRData::Ptr("Same Service._http._tcp.local".into()),
    );
    rr.ttl.set(ttl);
    rr
}

fn new_service(
    rr: &Rc<DnsResourceRecord>,
    ifindex: i32,
    until: Usec,
) -> Rc<DnssdDiscoveredService> {
    Rc::new(DnssdDiscoveredService {
        n_ref: Cell::new(1),
        service_browser: Ptr::default(),
        schedule_event: Cell::new(None),
        rr: Some(rr.clone()).into(),
        family: AF_INET,
        ifindex,
        until: Cell::new(until),
        rr_ttl_state: Cell::new(DnsRecordTtlState::Percent80),
    })
}

fn new_browser(ifindex: i32) -> DnsServiceBrowser {
    DnsServiceBrowser {
        n_ref: Cell::new(1),
        link: RefCell::new(None),
        question_idna: DnsQuestion::default(),
        question_utf8: DnsQuestion::default(),
        flags: Cell::new(0),
        schedule_event: Cell::new(None),
        delay: Cell::new(0),
        key: dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_PTR, "_http._tcp.local"),
        ifindex,
        token: Cell::new(0),
        dns_services: List::default(),
    }
}

/// `dns_service_match_and_update()` for an address of IPv4.
fn match_and_update(
    services: &[&Rc<DnssdDiscoveredService>],
    rr: &DnsResourceRecord,
    ifindex: i32,
    until: Usec,
) -> Result<bool> {
    let list = List::default();
    services.iter().for_each(|s| list.append(s));
    let mut m = Manager::new_for_test();
    dns_service_match_and_update(&mut m, &list, rr, AF_INET, ifindex, until)
}

#[test]
fn dns_service_match_and_update_goodbye_and_expiry() {
    let rr = new_test_service_rr(120);
    let service = new_service(&rr, 2, 10);

    assert_eq!(match_and_update(&[&service], &rr, 2, 100), Ok(true));
    assert_eq!(service.until.get(), 100);

    assert_eq!(match_and_update(&[&service], &rr, 2, 75), Ok(true));
    assert_eq!(service.until.get(), 100);

    let rr = new_test_service_rr(1);
    service.rr.set(Some(rr.clone()));
    service.until.set(10);

    assert_eq!(match_and_update(&[&service], &rr, 2, 200), Ok(true));
    assert_eq!(service.until.get(), 10);
}

#[test]
fn dns_service_match_and_update_ifindex() {
    let rr = new_test_service_rr(120);
    let service = new_service(&rr, 2, 0);

    assert_eq!(match_and_update(&[&service], &rr, 3, 100), Ok(false));
    assert_eq!(service.until.get(), 0);

    assert_eq!(match_and_update(&[&service], &rr, 2, 100), Ok(true));
    assert_eq!(service.until.get(), 100);
}

#[test]
fn dns_service_match_and_update_ifindex_list() {
    let rr = new_test_service_rr(120);
    let service2 = new_service(&rr, 2, 10);
    let service3 = new_service(&rr, 3, 20);

    let services = [&service2, &service3];
    assert_eq!(match_and_update(&services, &rr, 3, 100), Ok(true));
    assert_eq!(service2.until.get(), 10);
    assert_eq!(service3.until.get(), 100);
}

#[test]
fn dns_service_match_and_update_error() {
    let new = || {
        let rdata = DnsRData::Ptr(String::new());
        dns_resource_record_new_full(DNS_CLASS_IN, DNS_TYPE_PTR, "..", rdata)
    };
    let service = new_service(&new(), 2, 0);

    assert_eq!(
        match_and_update(&[&service], &new(), 2, 100),
        Err(Errno::EINVAL)
    );
}

#[test]
fn mdns_answer_contains_service_ifindex() {
    let rr = new_test_service_rr(120);
    let service = new_service(&rr, 2, 0);
    let sb_all = new_browser(0);
    let sb_scoped = new_browser(2);
    let add = |answer: &mut DnsAnswer, ifindex| {
        dns_answer_add(answer, &rr, ifindex, DnsAnswerFlags::CACHEABLE, None)
    };
    let contains = |sb: &DnsServiceBrowser, answer: &DnsAnswer| {
        mdns_answer_contains_service(sb, answer, &service)
    };

    let mut answer = dns_answer_new(0);
    assert_eq!(add(&mut answer, 3), Ok(true));
    assert_eq!(contains(&sb_all, &answer), Ok(false));

    assert_eq!(add(&mut answer, 2), Ok(true));
    assert_eq!(contains(&sb_all, &answer), Ok(true));

    let mut answer2 = dns_answer_new(0);
    assert_eq!(add(&mut answer2, 0), Ok(true));
    assert_eq!(contains(&sb_scoped, &answer2), Ok(true));

    let mut answer3 = dns_answer_new(0);
    assert_eq!(add(&mut answer3, 3), Ok(true));
    assert_eq!(contains(&sb_scoped, &answer3), Ok(false));

    let sb_scoped = new_browser(3);
    assert_eq!(contains(&sb_scoped, &answer2), Ok(false));
}

// What follows is not in upstream's test.

/// A client that browses, connected by a socket pair.
struct Client {
    server: AttachedServer<Manager>,
    varlink: Varlink,
}

impl Client {
    fn new(m: &mut Manager) -> Self {
        let server = VarlinkServer::<Manager>::new(ServerFlags::empty());
        server
            .bind_method("io.systemd.Resolve.BrowseServices", |m, link, _, _| {
                let flags = SD_RESOLVED_MDNS;
                dns_subscribe_browse_service(m, link, None, Some("_http._tcp"), 0, flags)
            })
            .unwrap();
        let type_ = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
        let (ours, theirs) = socketpair(libc::AF_UNIX, type_, 0).unwrap();
        server.add_connection(ours).unwrap();
        let server = AttachedServer::new(server, 0, Some(disconnected));
        server.attach_connections(m).unwrap();

        let mut varlink = Varlink::connect_fd(theirs).unwrap();
        varlink
            .observe("io.systemd.Resolve.BrowseServices", Builder::new())
            .unwrap();
        Self { server, varlink }
    }

    /// The next notification. Each service is its flag, its name and its interface.
    #[track_caller]
    fn next(&mut self, m: &mut Manager) -> Vec<(String, String, i64)> {
        for _ in 0..100 {
            match self.varlink.process().unwrap() {
                Step::Reply(reply) => {
                    let parameters = reply.into_result().unwrap();
                    let services = parameters["browserServiceData"].as_array().unwrap();
                    return services.iter().map(Self::service).collect();
                }
                Step::Progress => (),
                Step::Idle => {
                    sd_event::run(m, 100 * USEC_PER_MSEC).unwrap();
                }
            }
        }
        panic!("no notification");
    }

    fn service(v: &Value) -> (String, String, i64) {
        assert_eq!(v["family"], AF_INET);
        assert_eq!(v["type"], "_http._tcp");
        assert_eq!(v["domain"], "local");
        let string = |name| v[name].as_str().unwrap().to_owned();
        let ifindex = v["ifindex"].as_i64().unwrap();
        (string("updateFlag"), string("name"), ifindex)
    }
}

fn disconnected(m: &mut Manager, link: &VarlinkLink) {
    if let Some(sb) = m.dns_service_browsers.get(&link.id()).cloned() {
        dns_service_browser_detach(m, &sb);
    }
}

fn service_reply(name: &str, ttl: u32) -> Rc<DnsPacket> {
    let target = format!("{name}._http._tcp.local");
    let rr = dns_resource_record_new_full(
        DNS_CLASS_IN,
        DNS_TYPE_PTR,
        "_http._tcp.local",
        DnsRData::Ptr(target),
    );
    rr.ttl.set(ttl);
    crate::mdns::tests::make_reply(&rr, crate::mdns::MDNS_PORT)
}

fn service(flag: &str, name: &str) -> (String, String, i64) {
    (flag.into(), name.into(), 1)
}

#[test]
fn a_client_is_told_about_services() {
    let _ = crate::hook::USE_HOOKS.set(false);

    with_env(DnsProtocol::Mdns, |env| {
        let scope = env.scope.clone();
        env.m.dns_scopes.prepend(&scope);
        let receive = |m: &mut Manager, name, ttl| {
            let p = service_reply(name, ttl);
            crate::mdns::mdns_scope_process_reply(m, &scope, &p).unwrap();
        };

        // What is in the cache is there at once.
        receive(&mut env.m, "Cached", 120);
        let mut client = Client::new(&mut env.m);
        assert_eq!(client.next(&mut env.m), [service("added", "Cached")]);
        env.assert_no_packet();

        // Then the network is asked again and again, a second later for the first time, with the known answers.
        let sb = env.m.dns_service_browsers.values().next().unwrap().clone();
        assert_eq!(sb.delay.get(), USEC_PER_SEC);
        let source = sb.schedule_event.get().unwrap();
        env.m.event_loop().set_time(source, 0).unwrap();
        while !env.has_sent() {
            sd_event::run(&mut env.m, USEC_PER_SEC).unwrap();
        }
        let (query, _) = env.take_sent();
        assert!(!query.qr());
        assert_eq!(query.question().keys().next(), Some(&sb.key));
        assert_eq!(query.ancount(), 1);
        assert_eq!(sb.delay.get(), 2 * USEC_PER_SEC);

        // This completes the query.
        receive(&mut env.m, "Asked", 120);
        assert_eq!(client.next(&mut env.m), [service("added", "Asked")]);

        // Nobody asked for these.
        receive(&mut env.m, "Unsolicited", 120);
        assert_eq!(client.next(&mut env.m), [service("added", "Unsolicited")]);
        receive(&mut env.m, "Unsolicited", 120);
        receive(&mut env.m, "Cached", 0);
        assert_eq!(client.next(&mut env.m), [service("removed", "Cached")]);

        // The cache of the scope is flushed when it goes.
        dns_cache_flush(&mut scope.cache.borrow_mut());
        dns_browse_services_purge(&mut env.m, AF_INET);
        let mut gone = client.next(&mut env.m);
        gone.sort();
        let expected = ["Asked", "Unsolicited"].map(|name| service("removed", name));
        assert_eq!(gone, expected);

        // Nothing is left when the client goes.
        client.varlink.close();
        while !env.m.dns_service_browsers.is_empty() {
            sd_event::run(&mut env.m, USEC_PER_SEC).unwrap();
        }
        assert_eq!(sb.n_ref.get(), 0);
        assert!(sb.dns_services.is_empty() && sb.link().is_none());
        assert_eq!(sb.schedule_event.get(), None);
        assert!(env.m.dns_queries.is_empty());
        client.server.free(&mut env.m);
        env.m.dns_scopes.remove(&scope);
    });
}

#[test]
fn delays_and_maintenance_times() {
    let mut delay = 0;
    let mut delays = Vec::new();
    for _ in 0..14 {
        delay = mdns_calculate_next_query_delay(delay);
        delays.push(delay / USEC_PER_SEC);
    }
    let expected = [
        1, 2, 4, 8, 16, 32, 64, 128, 256, 512, 1024, 2048, 3600, 3600,
    ];
    assert_eq!(delays, expected);

    let until = 1000 * USEC_PER_SEC;
    let times = [80, 85, 90, 95, 100].map(|percent| (900 + percent) * USEC_PER_SEC);
    let mut state = Some(DnsRecordTtlState::Percent80);
    for expected in times {
        let next = mdns_maintenance_next_time(until, 100, state.unwrap());
        assert_eq!(next, expected);
        state = state.unwrap().next();
    }
    assert_eq!(state, None);
}
