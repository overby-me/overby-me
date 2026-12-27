//! Upstream has no unit test for this. These follow the RFC.

use sd_basic::socket_address::Sockaddr;
use sd_dns::dns_packet::{
    DNS_PACKET_SIZE_MAX, dns_packet_append_rr, dns_packet_make_flags, dns_packet_new,
};
use sd_dns::dns_rr::{DnsRData, dns_resource_key_new, dns_resource_record_new_full};
use sd_dns::dns_type::*;

use super::*;
use crate::dns_cache::dns_cache_size;
use crate::dns_scope::tests::{make_query, with_env};
use crate::dns_zone::{DnsZoneItemState, dns_zone_put};

const NAME: &str = "MyPrinter.local";
const REMOTE: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 2);

fn a_rr(address: [u8; 4]) -> Rc<DnsResourceRecord> {
    let rdata = DnsRData::A(address.into());
    let rr = dns_resource_record_new_full(DNS_CLASS_IN, DNS_TYPE_A, NAME, rdata);
    rr.ttl.set(120);
    rr
}

/// Asks for all records of the name, and proposes some.
fn make_probe(proposed: &[Rc<DnsResourceRecord>]) -> DnsPacket {
    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_ANY, NAME);
    let mut p = make_query(
        DnsProtocol::Mdns,
        &key,
        (REMOTE, MDNS_PORT),
        MDNS_MULTICAST_IPV4_ADDRESS,
    );
    for rr in proposed {
        dns_packet_append_rr(&mut p, rr, DnsAnswerFlags::empty()).unwrap();
    }
    p.set_nscount(proposed.len() as u16);
    p
}

/// RFC 6762, section 8.2 and 8.2.1
#[test]
fn tiebreak() {
    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_ANY, NAME);
    let (a, b) = (a_rr([169, 254, 99, 200]), a_rr([169, 254, 200, 50]));
    let c = a_rr([169, 254, 0, 1]);
    let remote_wins = |remote: &[&Rc<DnsResourceRecord>], our: &[&Rc<DnsResourceRecord>]| {
        let p = make_probe(&remote.iter().copied().cloned().collect::<Vec<_>>());
        dns_packet_extract(&p).unwrap();
        let mut answer = DnsAnswer::default();
        for rr in our {
            dns_answer_add(&mut answer, rr, 0, DnsAnswerFlags::CACHE_FLUSH, None).unwrap();
        }
        mdns_do_tiebreak(&key, &answer, &p).unwrap()
    };

    assert!(remote_wins(&[&b], &[&a]));
    assert!(!remote_wins(&[&a], &[&b]));
    assert!(!remote_wins(&[&a], &[&a]));
    // The order in the packet does not matter.
    assert!(remote_wins(&[&b, &c], &[&a, &c]));
    assert!(!remote_wins(&[&a, &c], &[&c, &b]));
    // All records are the same as far as there are any.
    assert!(remote_wins(&[&a, &b], &[&a]));
    assert!(!remote_wins(&[&a], &[&a, &b]));
}

#[test]
fn who_loses_a_tiebreak_withdraws() {
    for (last, state) in [
        (1, DnsZoneItemState::Withdrawn),
        (200, DnsZoneItemState::Probing),
    ] {
        with_env(DnsProtocol::Mdns, |env| {
            let scope = env.scope.clone();
            let rr = a_rr([192, 0, 2, last]);
            dns_zone_put(&mut env.m, &scope.zone, &scope, &rr, false).unwrap();
            let item = dns_zone_get(&scope.zone, &rr).unwrap();
            item.state.set(DnsZoneItemState::Probing);

            let p = Rc::new(make_probe(&[a_rr([192, 0, 2, 100])]));
            mdns_scope_process_query(&mut env.m, &scope, &p).unwrap();
            assert_eq!(item.state.get(), state);
            if state == DnsZoneItemState::Withdrawn {
                env.assert_no_packet();
            } else {
                assert_eq!(env.take_sent().0.answer().len(), 1);
            }
        });
    }
}

#[test]
fn replies_by_multicast_and_unicast() {
    let ephemeral = 40000;
    let group = MDNS_MULTICAST_IPV4_ADDRESS;
    let foreigner = Ipv4Addr::new(198, 51, 100, 1);
    let own = Ipv4Addr::new(192, 0, 2, 100);
    for (sender, port, destination, reply_to) in [
        (REMOTE, MDNS_PORT, group, Some((group, MDNS_PORT))),
        (foreigner, MDNS_PORT, group, Some((group, MDNS_PORT))),
        (REMOTE, MDNS_PORT, own, Some((REMOTE, MDNS_PORT))),
        (foreigner, MDNS_PORT, own, None),
        // Who asks from another port does not know mDNS, section 6.7.
        (REMOTE, ephemeral, group, Some((REMOTE, ephemeral))),
        (foreigner, ephemeral, group, None),
    ] {
        with_env(DnsProtocol::Mdns, |env| {
            env.add_address(own, 24);
            let scope = env.scope.clone();
            let rr = a_rr(own.octets());
            dns_zone_put(&mut env.m, &scope.zone, &scope, &rr, false).unwrap();

            let p = make_query(DnsProtocol::Mdns, &rr.key, (sender, port), destination);
            mdns_scope_process_query(&mut env.m, &scope, &Rc::new(p)).unwrap();

            let Some((address, port)) = reply_to else {
                env.assert_no_packet();
                return;
            };
            let (reply, destination) = env.take_sent();
            assert_eq!(destination, Sockaddr::from_in_addr(address.into(), port));
            assert_eq!(reply.id(), 4711);
            assert!(reply.qr() && reply.aa());
            assert_eq!(reply.ancount(), 1);

            let legacy = port == ephemeral;
            assert_eq!(reply.qdcount(), u16::from(legacy));
            let answer = reply.answer();
            let item = answer.iter().next().unwrap();
            assert_eq!(item.rr, rr);
            // Without the cache flush bit it would be a record that others may have, too.
            assert_eq!(item.flags.contains(DnsAnswerFlags::SHARED_OWNER), legacy);
        });
    }
}

/// From `REMOTE`, as it arrives by UDP.
pub(crate) fn make_reply(rr: &DnsResourceRecord, port: u16) -> Rc<DnsPacket> {
    let mut p = dns_packet_new(DnsProtocol::Mdns, 0, DNS_PACKET_SIZE_MAX).unwrap();
    p.set_flags(dns_packet_make_flags(
        true, 0, true, false, false, false, false, false, 0,
    ));
    dns_packet_append_rr(&mut p, rr, DnsAnswerFlags::empty()).unwrap();
    p.set_ancount(1);
    p.family = AF_INET;
    p.ifindex = 1;
    p.sender = Some(REMOTE.into());
    p.sender_port = port;
    Rc::new(p)
}

fn make_a_reply(name: &str, ttl: u32, port: u16) -> Rc<DnsPacket> {
    let rdata = DnsRData::A(REMOTE);
    let rr = dns_resource_record_new_full(DNS_CLASS_IN, DNS_TYPE_A, name, rdata);
    rr.ttl.set(ttl);
    make_reply(&rr, port)
}

#[test]
fn replies_are_cached() {
    with_env(DnsProtocol::Mdns, |env| {
        let scope = env.scope.clone();
        let mut receive = |p| {
            mdns_scope_process_reply(&mut env.m, &scope, &p).unwrap();
            dns_cache_size(&scope.cache.borrow())
        };

        assert_eq!(receive(make_a_reply("foo.local", 120, 40000)), 0);
        assert_eq!(receive(make_a_reply("foo.example.com", 120, MDNS_PORT)), 0);
        assert_eq!(receive(make_a_reply("foo.local", 120, MDNS_PORT)), 1);
        assert_eq!(receive(make_a_reply("bar.local", 120, MDNS_PORT)), 2);
        assert_eq!(scope.mdns_goodbye_event_source.get(), None);

        // A goodbye removes the record in a second, section 10.1.
        let p = make_a_reply("foo.local", 0, MDNS_PORT);
        assert_eq!(receive(p.clone()), 2);
        assert_eq!(p.answer().iter().next().unwrap().rr.ttl.get(), 1);
        assert!(scope.mdns_goodbye_event_source.get().is_some());
        event_source_disable_unref(env.m.event_loop(), &scope.mdns_goodbye_event_source);
    });
}

#[test]
fn a_reply_completes_a_transaction() {
    with_env(DnsProtocol::Mdns, |env| {
        let scope = env.scope.clone();
        let mut new = |name| {
            let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, name);
            let t = crate::dns_transaction::dns_transaction_new(
                &mut env.m,
                &scope,
                Some(&key),
                None,
                0,
            )
            .unwrap();
            t.state.set(DnsTransactionState::Pending);
            t.block_gc.set(1);
            t
        };
        let (foo, bar) = (new("foo.local"), new("bar.local"));

        let p = make_a_reply("foo.local", 120, MDNS_PORT);
        mdns_scope_process_reply(&mut env.m, &scope, &p).unwrap();
        assert_eq!(foo.state.get(), DnsTransactionState::Success);
        assert_eq!(foo.answer.borrow().len(), 1);
        assert_eq!(bar.state.get(), DnsTransactionState::Pending);
        foo.block_gc.set(0);
        bar.block_gc.set(0);
    });
}
