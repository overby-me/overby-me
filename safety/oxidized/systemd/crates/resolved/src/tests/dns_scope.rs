//! `src/resolve/test-dns-scope.c`

use std::os::fd::RawFd;

use sd_basic::bitmap::Bitmap;
use sd_basic::socket_address::RawSockaddr;
use sd_basic::socket_util::socketpair;
use sd_dns::dns_answer::dns_answer_contains;
use sd_dns::dns_packet::dns_packet_new_from_data;
use sd_dns::dns_question::dns_question_contains_key;
use sd_dns::dns_rr::Nsec;

use super::*;
use crate::dns_cache::{DEFAULT_CACHE_MAX, dns_cache_put, dns_cache_size};
use crate::dns_transaction::dns_transaction_new;
use crate::dns_zone::dns_zone_get;

/// Where a packet was sent to, and in how many pieces.
type Sent = (Sockaddr, usize);

thread_local! {
    static OUR_SOCKET: Cell<RawFd> = const { Cell::new(-1) };
    static SENT: RefCell<Vec<Sent>> = const { RefCell::new(Vec::new()) };
}

/// Takes the place of libc's function in this program, for which C needs `--wrap`. The bytes for the multicast group arrive at
/// the other end of a socket pair instead, and the test gets to know the destination. All other sockets work as usual.
#[unsafe(no_mangle)]
extern "C" fn sendmsg(
    fd: libc::c_int,
    message: *const libc::msghdr,
    flags: libc::c_int,
) -> libc::ssize_t {
    if fd != OUR_SOCKET.get() {
        // SAFETY: passes on what the caller answers for.
        return unsafe { libc::syscall(libc::SYS_sendmsg, fd, message, flags) } as libc::ssize_t;
    }

    // SAFETY: the caller has a valid message with an address and at least one piece.
    unsafe {
        let destination = RawSockaddr::fill(|sa, size| {
            let n = (*message).msg_namelen;
            std::ptr::copy_nonoverlapping((*message).msg_name.cast::<u8>(), sa.cast(), n as usize);
            *size = n;
            0
        });
        SENT.with_borrow_mut(|s| s.extend(destination.map(|d| (d, (*message).msg_iovlen))));
        let iov = &*(*message).msg_iov;
        libc::send(fd, iov.iov_base, iov.iov_len, flags)
    }
}

/// A multicast scope for IPv4 on a link that the manager does not know, whose packets the test receives.
pub(crate) struct ScopeEnv {
    pub(crate) m: Manager,
    pub(crate) scope: Rc<DnsScope>,
    peer: OwnedFd,
}

impl ScopeEnv {
    fn new(protocol: DnsProtocol) -> Self {
        let mut m = Manager::new_for_test();
        m.enable_cache = DnsCacheMode::Yes;

        let type_ = libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
        let (fd, peer) = socketpair(libc::AF_UNIX, type_, 0).unwrap();
        OUR_SOCKET.set(fd.as_raw_fd());
        let fd = Rc::new(fd);
        m.llmnr_ipv4_udp_fd = Some(fd.clone());
        m.mdns_ipv4_fd = Some(fd);

        // Not by dns_scope_new(), which would join the multicast groups on real sockets.
        let link = Rc::new(Link::with_defaults(1));
        let scope =
            DnsScope::with_defaults(DnsScopeOrigin::Link, Some(&link), None, protocol, AF_INET);
        scope.cache.borrow_mut().cache_max = DEFAULT_CACHE_MAX;

        Self {
            m,
            scope: Rc::new(scope),
            peer,
        }
    }

    pub(crate) fn add_address(&self, address: Ipv4Addr, prefixlen: u8) {
        let link = self.scope.link.as_ref().unwrap();
        let hosts = u32::MAX.checked_shr(prefixlen.into()).unwrap_or(0);
        link.addresses.append(&Rc::new(LinkAddress {
            link: link.clone(),
            in_addr: address.into(),
            in_addr_broadcast: Cell::new(Some(Ipv4Addr::from(u32::from(address) | hosts).into())),
            prefixlen: Cell::new(prefixlen),
            scope: Cell::new(0),
            flags: Cell::new(0),
            llmnr_address_rr: Ptr::default(),
            llmnr_ptr_rr: Ptr::default(),
            mdns_address_rr: Ptr::default(),
            mdns_ptr_rr: Ptr::default(),
        }));
    }

    fn receive(&self) -> Result<Vec<u8>> {
        let mut data = vec![0; DNS_PACKET_SIZE_MAX];
        // SAFETY: the pointer goes with its size.
        let n = Errno::result(unsafe {
            libc::recv(
                self.peer.as_raw_fd(),
                data.as_mut_ptr().cast(),
                data.len(),
                libc::MSG_DONTWAIT,
            )
        })?;
        data.truncate(n as usize);
        Ok(data)
    }

    pub(crate) fn has_sent(&self) -> bool {
        SENT.with_borrow(|s| !s.is_empty())
    }

    /// The packet that was sent since the last call, and to whom. It is extracted.
    #[track_caller]
    pub(crate) fn take_sent(&self) -> (DnsPacket, Sockaddr) {
        let p = dns_packet_new_from_data(self.scope.protocol, self.receive().unwrap()).unwrap();
        dns_packet_extract(&p).unwrap();
        let [(destination, 1)] = &SENT.take()[..] else {
            panic!("not one packet in one piece");
        };
        (p, destination.clone())
    }

    #[track_caller]
    pub(crate) fn assert_no_packet(&self) {
        assert_eq!(self.receive(), Err(Errno::EAGAIN));
        assert_eq!(SENT.take(), []);
    }

    #[track_caller]
    fn assert_no_conflict_queued(&self) {
        assert!(self.scope.conflict_queue.borrow().is_empty());
        assert_eq!(self.scope.conflict_event_source.get(), None);
    }

    fn cache_put_from(&self, rr: &Rc<DnsResourceRecord>, owner: IpAddr) {
        let mut answer = dns_answer_new(1);
        dns_answer_add(&mut answer, rr, 0, DnsAnswerFlags::CACHEABLE, None).unwrap();

        dns_cache_put(
            &mut self.scope.cache.borrow_mut(),
            DnsCacheMode::Yes,
            self.scope.protocol,
            Some(&rr.key),
            DNS_RCODE_SUCCESS,
            &answer,
            None,
            0,
            Some(DnssecResult::Unsigned),
            u32::MAX,
            Some(owner),
            0,
        )
        .unwrap();
    }

    /// Two responders answer for the same name with different data: the first answer is cached, the second one is checked for
    /// conflicts against it.
    fn check_conflicts_between_two_responders(
        &mut self,
        cached: &Rc<DnsResourceRecord>,
        received: &Rc<DnsResourceRecord>,
    ) {
        let first = Ipv4Addr::new(192, 0, 2, 1).into();
        let second = Ipv4Addr::new(192, 0, 2, 2).into();

        self.cache_put_from(cached, first);
        assert_eq!(dns_cache_size(&self.scope.cache.borrow()), 1);
        assert_eq!(
            dns_cache_check_conflicts(&mut self.scope.cache.borrow_mut(), received, Some(second)),
            Ok(true)
        );

        let p = make_reply(self.scope.protocol, received, second);
        dns_scope_check_conflicts(&mut self.m, &self.scope, &p);
    }

    fn teardown(mut self) {
        let (m, scope) = (&mut self.m, &self.scope);
        scope.conflict_queue.take();
        event_source_disable_unref(m.event_loop(), &scope.conflict_event_source);
        dns_cache_flush(&mut scope.cache.borrow_mut());
        dns_zone_flush(m, &scope.zone);
        while let Some(t) = scope.transactions.first() {
            dns_transaction_free(m, &t);
        }
        OUR_SOCKET.set(-1);
    }
}

pub(crate) fn with_env(protocol: DnsProtocol, f: impl FnOnce(&mut ScopeEnv)) {
    let mut env = ScopeEnv::new(protocol);
    f(&mut env);
    env.teardown();
}

fn a_rr(name: &str, last: u8) -> Rc<DnsResourceRecord> {
    let rdata = DnsRData::A(Ipv4Addr::new(192, 0, 2, last));
    let rr = dns_resource_record_new_full(DNS_CLASS_IN, DNS_TYPE_A, name, rdata);
    rr.ttl.set(120);
    rr
}

fn nsec_rr(name: &str, types: &[u16]) -> Rc<DnsResourceRecord> {
    let mut bitmap = Bitmap::default();
    for t in types {
        bitmap.set((*t).into()).unwrap();
    }
    let rdata = DnsRData::Nsec(Nsec {
        next_domain_name: name.into(),
        types: bitmap,
    });
    let rr = dns_resource_record_new_full(DNS_CLASS_IN, DNS_TYPE_NSEC, name, rdata);
    rr.ttl.set(120);
    rr
}

/// Builds a reply carrying the specified record, as received from the specified sender.
fn make_reply(protocol: DnsProtocol, rr: &DnsResourceRecord, sender: IpAddr) -> Rc<DnsPacket> {
    let mut p = dns_packet_new(protocol, 0, DNS_PACKET_SIZE_MAX).unwrap();

    // mDNS replies are authoritative, LLMNR replies must not carry the "C" bit (which is the AA bit)
    let aa = protocol == DnsProtocol::Mdns;
    p.set_flags(dns_packet_make_flags(
        true,
        0,
        aa,
        false,
        false,
        false,
        false,
        false,
        DNS_RCODE_SUCCESS,
    ));
    dns_packet_append_rr(&mut p, rr, DnsAnswerFlags::empty()).unwrap();
    p.set_ancount(1);

    p.family = AF_INET;
    p.sender = Some(sender);

    Rc::new(p)
}

#[test]
fn dns_scope_check_conflicts_llmnr_sends_advisory() {
    with_env(DnsProtocol::Llmnr, |env| {
        env.check_conflicts_between_two_responders(
            &a_rr("host.local", 100),
            &a_rr("host.local", 101),
        );

        // LLMNR announces the conflict with a query that has the "C" bit set
        assert_eq!(env.scope.conflict_queue.borrow().len(), 1);
        let source = env.scope.conflict_event_source.get().unwrap();

        env.m.event_loop().set_time(source, 0).unwrap();
        assert_eq!(sd_event::run(&mut env.m, 0), Ok(true));

        let (sent, destination) = env.take_sent();
        let group = Sockaddr::from_in_addr(Ipv4Addr::new(224, 0, 0, 252).into(), 5355);
        assert_eq!(destination, group);
        env.assert_no_packet();

        assert!(!sent.qr());
        assert!(sent.llmnr_c());
        assert_eq!(sent.qdcount(), 1);
        assert_eq!(sent.ancount(), 0);
        assert_eq!(sent.nscount(), 0);
        assert_eq!(sent.arcount(), 1);
        let expected = a_rr("host.local", 101);
        assert_eq!(sent.question().len(), 1);
        assert_eq!(
            dns_question_contains_key(&sent.question(), &expected.key),
            Ok(true)
        );
        assert_eq!(sent.answer().len(), 1);
        assert!(dns_answer_contains(&sent.answer(), &expected));
        env.assert_no_conflict_queued();
    });
}

#[test]
fn dns_scope_check_conflicts_mdns_no_advisory() {
    with_env(DnsProtocol::Mdns, |env| {
        env.check_conflicts_between_two_responders(
            &a_rr("host.local", 100),
            &a_rr("host.local", 101),
        );

        // mDNS has no such advisory, differing answers from several responders are not our business
        env.assert_no_conflict_queued();
        sd_event::run(&mut env.m, 0).unwrap();
        env.assert_no_packet();
    });
}

#[test]
fn dns_scope_check_conflicts_mdns_nsec_no_advisory() {
    with_env(DnsProtocol::Mdns, |env| {
        env.check_conflicts_between_two_responders(
            &nsec_rr("host.local", &[DNS_TYPE_AAAA]),
            &nsec_rr("host.local", &[DNS_TYPE_AAAA, DNS_TYPE_A]),
        );

        env.assert_no_conflict_queued();
        sd_event::run(&mut env.m, 0).unwrap();
        env.assert_no_packet();
    });
}

#[test]
fn dns_scope_check_conflicts_mdns_own_record() {
    with_env(DnsProtocol::Mdns, |env| {
        let scope = env.scope.clone();
        let m = &mut env.m;
        let own = a_rr("host.local", 100);
        let received = a_rr("host.local", 101);
        dns_zone_put(m, &scope.zone, &scope, &own, false).unwrap();
        let item = dns_zone_get(&scope.zone, &own).unwrap();
        assert_eq!(item.state.get(), DnsZoneItemState::Established);

        // Reuse a pending probe so verification does not need real sockets or multicast membership.
        let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_ANY, "host.local");
        let flags = SD_RESOLVED_NO_CACHE | SD_RESOLVED_NO_ZONE;
        let t = dns_transaction_new(m, &scope, Some(&key), None, flags).unwrap();
        t.state.set(DnsTransactionState::Pending);

        let sender = Ipv4Addr::new(192, 0, 2, 2).into();
        let p = make_reply(DnsProtocol::Mdns, &own, sender);
        dns_scope_check_conflicts(m, &scope, &p);
        assert_eq!(item.state.get(), DnsZoneItemState::Established);
        assert!(item.probe_transaction.is_none());

        let p = make_reply(DnsProtocol::Mdns, &received, sender);
        dns_scope_check_conflicts(m, &scope, &p);
        assert_eq!(item.state.get(), DnsZoneItemState::Verifying);
        assert!(item.probe_transaction.is(&t));
        assert!(t.probing.get());
        env.assert_no_conflict_queued();
    });
}

// What follows is not in upstream's test.

/// A query as it arrives from `sender` by UDP.
pub(crate) fn make_query(
    protocol: DnsProtocol,
    key: &DnsResourceKey,
    sender: (Ipv4Addr, u16),
    destination: Ipv4Addr,
) -> DnsPacket {
    let mut p = dns_packet_new(protocol, 0, DNS_PACKET_SIZE_MAX).unwrap();
    p.set_id(4711);
    dns_packet_append_key(&mut p, key, DnsAnswerFlags::empty()).unwrap();
    p.set_qdcount(1);

    p.family = AF_INET;
    p.ipproto = libc::IPPROTO_UDP;
    p.ifindex = 1;
    p.sender = Some(sender.0.into());
    p.sender_port = sender.1;
    p.destination = Some(destination.into());
    p
}

#[test]
fn llmnr_queries_are_answered_from_the_zone() {
    with_env(DnsProtocol::Llmnr, |env| {
        let scope = env.scope.clone();
        let own = a_rr("host", 100);
        dns_zone_put(&mut env.m, &scope.zone, &scope, &own, false).unwrap();
        let sender = (Ipv4Addr::new(192, 0, 2, 2), 40000);
        let mut query = |type_, name, destination| {
            let key = dns_resource_key_new(DNS_CLASS_IN, type_, name);
            let p = make_query(DnsProtocol::Llmnr, &key, sender, destination);
            dns_scope_process_query(&mut env.m, &scope, None, &Rc::new(p));
        };

        query(DNS_TYPE_A, "host", LLMNR_MULTICAST_IPV4_ADDRESS);
        let (reply, destination) = env.take_sent();
        assert_eq!(
            destination,
            Sockaddr::from_in_addr(sender.0.into(), sender.1)
        );
        assert_eq!(reply.id(), 4711);
        assert!(reply.qr() && !reply.llmnr_c() && !reply.llmnr_t());
        assert_eq!(
            (reply.qdcount(), reply.ancount(), reply.arcount()),
            (1, 1, 0)
        );
        assert!(dns_answer_contains(&reply.answer(), &own));
    });
}

#[test]
fn llmnr_queries_for_other_types_get_the_soa() {
    with_env(DnsProtocol::Llmnr, |env| {
        let scope = env.scope.clone();
        let own = a_rr("host", 100);
        dns_zone_put(&mut env.m, &scope.zone, &scope, &own, false).unwrap();
        let sender = (Ipv4Addr::new(192, 0, 2, 2), 40000);
        for (type_, name, destination) in [
            // By unicast, RFC 4795 section 2.5
            (DNS_TYPE_A, "host", sender.0),
            (DNS_TYPE_A, "other", LLMNR_MULTICAST_IPV4_ADDRESS),
        ] {
            let key = dns_resource_key_new(DNS_CLASS_IN, type_, name);
            let p = make_query(DnsProtocol::Llmnr, &key, sender, destination);
            dns_scope_process_query(&mut env.m, &scope, None, &Rc::new(p));
            env.assert_no_packet();
        }

        let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_AAAA, "host");
        let p = make_query(
            DnsProtocol::Llmnr,
            &key,
            sender,
            LLMNR_MULTICAST_IPV4_ADDRESS,
        );
        dns_scope_process_query(&mut env.m, &scope, None, &Rc::new(p));
        let (reply, _) = env.take_sent();
        assert_eq!((reply.ancount(), reply.arcount()), (0, 1));
        assert_eq!(
            reply.answer().iter().next().unwrap().rr.key.type_,
            DNS_TYPE_SOA
        );
    });
}

fn ptr_rr(name: &str, target: &str) -> Rc<DnsResourceRecord> {
    let rdata = DnsRData::Ptr(target.into());
    let rr = dns_resource_record_new_full(DNS_CLASS_IN, DNS_TYPE_PTR, name, rdata);
    rr.ttl.set(120);
    rr
}

#[test]
fn mdns_announcement_and_goodbye() {
    with_env(DnsProtocol::Mdns, |env| {
        let scope = env.scope.clone();
        let service = ptr_rr("_http._tcp.local", "Foo._http._tcp.local");
        let withdrawn = ptr_rr("_ftp._tcp.local", "Gone._ftp._tcp.local");
        let host = a_rr("host.local", 100);
        let rdata = DnsRData::Txt(vec![b"a=b".to_vec()]);
        let txt =
            dns_resource_record_new_full(DNS_CLASS_IN, DNS_TYPE_TXT, "Foo._http._tcp.local", rdata);
        for rr in [&service, &withdrawn, &host, &txt] {
            dns_zone_put(&mut env.m, &scope.zone, &scope, rr, false).unwrap();
        }

        dns_scope_announce(&mut env.m, Some(&scope), false).unwrap();
        let (p, destination) = env.take_sent();
        let group = Sockaddr::from_in_addr(MDNS_MULTICAST_IPV4_ADDRESS.into(), MDNS_PORT);
        assert_eq!(destination, group);
        assert!(p.qr() && p.aa());
        assert_eq!((p.id(), p.qdcount()), (0, 0));
        let types = ptr_rr("_services._dns-sd._udp.local", "_http._tcp.local");
        assert_eq!(p.answer().len(), 4);
        for (rr, shared) in [
            (&service, true),
            (&host, false),
            (&txt, false),
            (&types, true),
        ] {
            let answer = p.answer();
            let item = answer.iter().find(|i| i.rr == *rr).unwrap();
            assert_eq!(item.flags.contains(DnsAnswerFlags::SHARED_OWNER), shared);
            assert_eq!(
                item.rr.ttl.get(),
                if Rc::ptr_eq(rr, &txt) { 0 } else { 120 }
            );
        }

        // A second one follows, and is the last one.
        let source = scope.announce_event_source.get().unwrap();
        env.m.event_loop().set_time(source, 0).unwrap();
        assert_eq!(sd_event::run(&mut env.m, 0), Ok(true));
        assert_eq!(env.take_sent().0.answer().len(), 4);
        assert_eq!(scope.announce_event_source.get(), None);

        dns_scope_announce(&mut env.m, Some(&scope), true).unwrap();
        let (p, _) = env.take_sent();
        assert_eq!(p.answer().len(), 4);
        assert!(p.answer().iter().all(|i| i.rr.ttl.get() == 0));
    });
}

#[test]
fn types_suitable_for_protocols() {
    use DnsProtocol::{Dns, Llmnr, Mdns};

    for (type_, dns, llmnr, mdns) in [
        (DNS_TYPE_A, true, true, true),
        (DNS_TYPE_ANY, true, true, true),
        (DNS_TYPE_SRV, true, false, true),
        (DNS_TYPE_SOA, true, false, false),
        (DNS_TYPE_DNSKEY, true, false, false),
        (DNS_TYPE_OPT, false, false, false),
        (DNS_TYPE_MD, false, false, false),
    ] {
        assert_eq!(dns_type_suitable_for_protocol(type_, Dns), dns);
        assert_eq!(dns_type_suitable_for_protocol(type_, Llmnr), llmnr);
        assert_eq!(dns_type_suitable_for_protocol(type_, Mdns), mdns);
    }
}

#[test]
fn reverse_lookups_of_subnets() {
    with_env(DnsProtocol::Mdns, |env| {
        env.add_address(Ipv4Addr::new(192, 0, 2, 100), 24);
        let good = |last, exclude_own| {
            let domain =
                sd_dns::dns_domain::dns_name_reverse(Ipv4Addr::new(192, 0, 2, last).into());
            match_subnet_reverse_lookups(&env.scope, &domain, exclude_own)
        };

        assert_eq!(good(1, true), Some(DnsScopeMatch::Yes(0)));
        assert_eq!(good(100, false), Some(DnsScopeMatch::Yes(0)));
        assert_eq!(good(100, true), Some(DnsScopeMatch::No));
        assert_eq!(good(255, true), Some(DnsScopeMatch::No));

        let none = |domain| match_subnet_reverse_lookups(&env.scope, domain, true);
        assert_eq!(none("1.3.0.192.in-addr.arpa"), None);
        assert_eq!(none("www.example.com"), None);

        let link_local = match_link_local_reverse_lookups;
        assert_eq!(
            link_local("1.2.254.169.in-addr.arpa"),
            Some(DnsScopeMatch::Yes(4))
        );
        assert_eq!(link_local("0.8.e.f.ip6.arpa"), Some(DnsScopeMatch::Yes(5)));
        assert_eq!(link_local("0.c.e.f.ip6.arpa"), None);
    });
}

#[test]
fn transactions_are_shared_if_their_flags_allow_it() {
    with_env(DnsProtocol::Mdns, |env| {
        let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, "host.local");
        let scope = env.scope.clone();
        let mut new = |flags| {
            dns_transaction_new(&mut env.m, &scope, Some(&key), None, flags).unwrap();
        };
        new(SD_RESOLVED_NO_CACHE | SD_RESOLVED_NO_ZONE);
        new(SD_RESOLVED_REQUIRE_PRIMARY);

        let find = |flags| dns_scope_find_transaction(&scope, &key, flags).map(|t| t.query_flags);
        assert_eq!(find(0), Some(SD_RESOLVED_REQUIRE_PRIMARY));
        assert_eq!(
            find(SD_RESOLVED_REQUIRE_PRIMARY),
            Some(SD_RESOLVED_REQUIRE_PRIMARY)
        );
        assert_eq!(find(SD_RESOLVED_NO_CACHE), None);
        assert_eq!(find(SD_RESOLVED_CLAMP_TTL), None);
        assert_eq!(
            find(SD_RESOLVED_NO_ZONE),
            Some(SD_RESOLVED_NO_CACHE | SD_RESOLVED_NO_ZONE)
        );
        assert_eq!(find(SD_RESOLVED_NO_ZONE | SD_RESOLVED_NO_NETWORK), None);
    });
}

#[test]
fn json_and_dump() {
    with_env(DnsProtocol::Mdns, |env| {
        let s = &env.scope;
        s.link.as_ref().unwrap().ifname.replace(Some("eth0".into()));
        assert_eq!(
            dns_scope_to_json(s, false).unwrap().to_string(),
            r#"{"protocol":"mdns","family":2,"ifindex":1,"ifname":"eth0"}"#
        );
        dns_zone_put(&mut env.m, &s.zone, s, &a_rr("host.local", 100), false).unwrap();
        let mut out = Vec::new();
        dns_scope_dump(s, &mut out);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "[Scope protocol=mdns interface=eth0 family=AF_INET origin=link]\nZONE:\n\thost.local IN A 192.0.2.100\n"
        );
    });

    let s = DnsScope::with_defaults(DnsScopeOrigin::Global, None, None, DnsProtocol::Dns, 0);
    assert_eq!(
        dns_scope_to_json(&s, false).unwrap().to_string(),
        r#"{"protocol":"dns","dnssec":"no","dnsOverTLS":"no"}"#
    );
}
