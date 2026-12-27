//! Upstream's test-dns-cache.c

use std::time::Duration;

use super::*;
use sd_dns::dns_answer::{
    dns_answer_add, dns_answer_add_soa, dns_answer_contains, dns_answer_new, dns_answer_size,
};
use sd_dns::dns_packet::{DNS_PACKET_SIZE_MAX, DNS_RCODE_REFUSED, dns_packet_new};
use sd_dns::dns_rr::{Nsec, Soa};
use sd_varlink::json;

const ONE: u32 = 0xc0a8017f;
const TWO: u32 = 0x7f01a8cc;

const CACHEABLE: DnsAnswerFlags = DnsAnswerFlags::CACHEABLE;
const SHARED: DnsAnswerFlags = CACHEABLE.union(DnsAnswerFlags::SHARED_OWNER);

fn new_cache() -> DnsCache {
    DnsCache {
        cache_max: DEFAULT_CACHE_MAX,
        ..Default::default()
    }
}

struct PutArgs {
    protocol: DnsProtocol,
    key: Option<Rc<DnsResourceKey>>,
    rcode: i32,
    answer: DnsAnswer,
    stale_retention_usec: Usec,
}

impl PutArgs {
    fn new(protocol: DnsProtocol, key: Option<Rc<DnsResourceKey>>) -> Self {
        Self {
            protocol,
            key,
            rcode: DNS_RCODE_SUCCESS,
            answer: dns_answer_new(0),
            stale_retention_usec: 0,
        }
    }

    /// A reply of unicast DNS for a name in class IN.
    fn dns(type_: u16, name: &str) -> Self {
        Self::new(
            DnsProtocol::Dns,
            Some(dns_resource_key_new(DNS_CLASS_IN, type_, name)),
        )
    }

    fn mdns() -> Self {
        Self::new(DnsProtocol::Mdns, None)
    }

    fn rcode(mut self, rcode: i32) -> Self {
        self.rcode = rcode;
        self
    }

    fn retention(mut self, stale_retention_usec: Usec) -> Self {
        self.stale_retention_usec = stale_retention_usec;
        self
    }

    fn add(
        mut self,
        key: &Rc<DnsResourceKey>,
        rdata: DnsRData,
        ttl: u32,
        flags: DnsAnswerFlags,
    ) -> Self {
        let rr = DnsResourceRecord::new(key.clone(), rdata);
        rr.ttl.set(ttl);
        dns_answer_add(&mut self.answer, &Rc::new(rr), 1, flags, None).unwrap();
        self
    }

    fn add_a(self, name: &str, address: u32, ttl: u32, flags: DnsAnswerFlags) -> Self {
        let address = Ipv4Addr::from_bits(address);
        self.add(&a_key(name), DnsRData::A(address), ttl, flags)
    }

    fn add_cname(self, name: &str, target: &str, ttl: u32, flags: DnsAnswerFlags) -> Self {
        let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_CNAME, name);
        self.add(&key, DnsRData::Ptr(target.into()), ttl, flags)
    }

    /// A record with the key that was asked for.
    fn add_same(self, rdata: DnsRData, ttl: u32) -> Self {
        let key = self.key.clone().unwrap();
        self.add(&key, rdata, ttl, CACHEABLE)
    }

    fn add_soa(mut self) -> Self {
        dns_answer_add_soa(&mut self.answer, "example.com", 3600, 0).unwrap();
        self
    }

    fn put(&self, cache: &mut DnsCache) -> Result {
        dns_cache_put(
            cache,
            DnsCacheMode::Yes,
            self.protocol,
            self.key.as_ref(),
            self.rcode,
            &self.answer,
            None,
            SD_RESOLVED_AUTHENTICATED | SD_RESOLVED_CONFIDENTIAL,
            Some(DnssecResult::Unsigned),
            3600,
            Some(Ipv4Addr::from_bits(0x01020304).into()),
            self.stale_retention_usec,
        )
    }

    /// Whether anything is in a cache that this is put into.
    fn is_cached(&self) -> bool {
        let mut cache = new_cache();
        self.put(&mut cache).unwrap();
        !dns_cache_is_empty(&cache)
    }
}

/// A reply for the addresses of `name`.
fn a(name: &str) -> PutArgs {
    PutArgs::dns(DNS_TYPE_A, name)
}

fn a_key(name: &str) -> Rc<DnsResourceKey> {
    dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_A, name)
}

fn any_class(name: &str) -> PutArgs {
    PutArgs::new(
        DnsProtocol::Dns,
        Some(dns_resource_key_new(DNS_CLASS_ANY, DNS_TYPE_A, name)),
    )
}

fn address(a: u32) -> DnsRData {
    DnsRData::A(Ipv4Addr::from_bits(a))
}

fn record(name: &str, a: u32) -> DnsResourceRecord {
    DnsResourceRecord::new(a_key(name), address(a))
}

/// What the cache knows, which is a hit.
fn hit(cache: &mut DnsCache, key: &Rc<DnsResourceKey>, query_flags: u64) -> DnsCacheLookup {
    let (n_hit, n_miss) = (cache.n_hit, cache.n_miss);
    let found = dns_cache_lookup(cache, key, query_flags).unwrap().unwrap();
    assert_eq!((cache.n_hit, cache.n_miss), (n_hit + 1, n_miss));
    found
}

fn misses(cache: &mut DnsCache, key: &Rc<DnsResourceKey>, query_flags: u64) -> bool {
    let (n_hit, n_miss) = (cache.n_hit, cache.n_miss);
    let miss = dns_cache_lookup(cache, key, query_flags).unwrap().is_none();
    miss && (cache.n_hit, cache.n_miss) == (n_hit, n_miss + 1)
}

fn wait(seconds: u64) {
    std::thread::sleep(Duration::from_secs(seconds));
}

#[test]
fn dns_a_success_is_cached() {
    let args = a("www.example.com").add_same(address(ONE), 3600);
    assert!(args.is_cached());
}

#[test]
fn dns_a_success_non_matching_type_is_cached() {
    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_AAAA, "www.example.com");
    let address = DnsRData::Aaaa(Ipv4Addr::from_bits(ONE).to_ipv6_mapped());
    let args = a("www.example.com").add(&key, address, 3600, CACHEABLE);
    assert!(args.is_cached());
}

#[test]
fn dns_a_success_non_matching_name_is_cached() {
    let args = a("www.example.com").add_a("example.com", ONE, 3600, CACHEABLE);
    assert!(args.is_cached());
}

#[test]
fn dns_a_success_mdns_no_key_is_cached() {
    let args = PutArgs::mdns().add_a("example.com", ONE, 3600, CACHEABLE);
    assert!(args.is_cached());
}

#[test]
fn dns_a_success_mdns_update_existing() {
    let mut cache = new_cache();
    for ttl in [3600, 2400] {
        let args = PutArgs::mdns().add_a("example.com", ONE, ttl, SHARED);
        args.put(&mut cache).unwrap();
    }
    assert_eq!(dns_cache_size(&cache), 1);
    // Not in upstream's test: it is one record, not two.
    assert_eq!(cache.by_expiry.len(), 1);
}

#[test]
fn dns_a_success_mdns_zero_ttl_removes_existing() {
    let mut cache = new_cache();
    for ttl in [3600, 0] {
        let args = PutArgs::mdns().add_a("example.com", ONE, ttl, SHARED);
        args.put(&mut cache).unwrap();
        assert_eq!(dns_cache_is_empty(&cache), ttl == 0);
    }
}

#[test]
fn dns_a_success_mdns_same_key_different_payloads() {
    let args = PutArgs::mdns()
        .add_a("example.com", ONE, 3600, SHARED)
        .add_a("example.com", TWO, 2400, SHARED);
    assert_eq!(dns_answer_size(&args.answer), 2);

    let mut cache = new_cache();
    args.put(&mut cache).unwrap();
    assert_eq!(dns_cache_size(&cache), 1);
}

#[test]
fn dns_a_success_escaped_key_returns_error() {
    let mut cache = new_cache();
    let args = a("www.example.com").add_a("www.\\example.com", ONE, 3600, CACHEABLE);
    assert_eq!(args.put(&mut cache), Err(Errno::EINVAL));
    assert!(dns_cache_is_empty(&cache));
}

#[test]
fn dns_a_success_empty_answer_is_not_cached() {
    assert!(!a("www.example.com").is_cached());
}

#[test]
fn dns_a_success_any_class_is_not_cached() {
    let args = any_class("www.example.com").add_same(address(ONE), 3600);
    assert!(!args.is_cached());
}

#[test]
fn dns_a_success_any_type_not_cached() {
    let args =
        PutArgs::dns(DNS_TYPE_ANY, "www.example.com").add_same(DnsRData::Generic(Vec::new()), 3600);
    assert!(!args.is_cached());
}

#[test]
fn dns_a_success_opt_not_cached() {
    let args =
        PutArgs::dns(DNS_TYPE_OPT, "www.example.com").add_same(DnsRData::Generic(Vec::new()), 3600);
    assert!(!args.is_cached());
}

#[test]
fn dns_a_nxdomain_is_cached() {
    let args = a("www.example.com").rcode(DNS_RCODE_NXDOMAIN).add_soa();
    assert!(args.is_cached());
}

#[test]
fn dns_a_nxdomain_no_soa_not_cached() {
    let args = a("www.example.com").rcode(DNS_RCODE_NXDOMAIN);
    assert!(!args.is_cached());
}

#[test]
fn dns_a_nxdomain_any_class_is_not_cached() {
    let args = any_class("www.example.com")
        .rcode(DNS_RCODE_NXDOMAIN)
        .add_soa();
    assert!(!args.is_cached());
}

#[test]
fn dns_a_nxdomain_any_type_not_cached() {
    let args = PutArgs::dns(DNS_TYPE_ANY, "www.example.com")
        .rcode(DNS_RCODE_NXDOMAIN)
        .add_soa();
    assert!(!args.is_cached());
}

#[test]
fn dns_a_nxdomain_opt_not_cached() {
    let args = PutArgs::dns(DNS_TYPE_OPT, "www.example.com")
        .rcode(DNS_RCODE_NXDOMAIN)
        .add_soa();
    assert!(!args.is_cached());
}

#[test]
fn dns_a_servfail_is_cached() {
    assert!(a("www.example.com").rcode(DNS_RCODE_SERVFAIL).is_cached());
}

#[test]
fn dns_a_refused_is_not_cached() {
    assert!(!a("www.example.com").rcode(DNS_RCODE_REFUSED).is_cached());
}

#[test]
fn dns_a_success_zero_ttl_is_not_cached() {
    let args = a("www.example.com").add_same(address(ONE), 0);
    assert!(!args.is_cached());
}

#[test]
fn dns_a_success_zero_ttl_removes_existing_entry() {
    let mut cache = new_cache();
    for ttl in [3600, 0] {
        let args = a("www.example.com").add_same(address(ONE), ttl);
        args.put(&mut cache).unwrap();
        assert_eq!(dns_cache_is_empty(&cache), ttl == 0);
    }
}

#[test]
fn dns_a_success_not_cacheable_is_not_cached() {
    let args = a("www.example.com").add_a("www.example.com", ONE, 3600, DnsAnswerFlags::empty());
    assert!(!args.is_cached());
}

#[test]
fn dns_a_to_cname_success_is_cached() {
    let args = a("www.example.com").add_cname("www.example.com", "example.com", 3600, CACHEABLE);
    assert!(args.is_cached());
}

#[test]
fn dns_a_to_cname_success_escaped_name_returns_error() {
    let mut cache = new_cache();
    let args = a("www.example.com").add_cname("www.\\example.com", "example.com", 3600, CACHEABLE);
    assert_eq!(args.put(&mut cache), Err(Errno::EINVAL));
    assert!(dns_cache_is_empty(&cache));
}

#[test]
fn dns_cache_size_honored() {
    let mut cache = new_cache();
    cache.cache_max = 4;
    let names = ["one", "two", "three", "four", "five"].map(|n| format!("{n}.example.com"));
    for (name, a_) in names.iter().zip(0xc0a80101..) {
        let args = a(name).add_same(address(a_), 3600);
        args.put(&mut cache).unwrap();
    }

    // Each time there has to be space for the record and for the key, so that something goes as soon as there are two.
    assert_eq!(dns_cache_size(&cache), 2);
    // Not in upstream's test: the last ones stay.
    for name in &names[3..] {
        hit(&mut cache, &a_key(name), 0);
    }
}

#[test]
fn dns_cache_size_zero_evicts_all() {
    let mut cache = new_cache();
    cache.cache_max = 0;
    let args = a("www.example.com").add_same(address(ONE), 3600);
    args.put(&mut cache).unwrap();
    assert!(dns_cache_is_empty(&cache));
}

#[test]
fn dns_cache_lookup_miss() {
    assert!(misses(&mut new_cache(), &a_key("www.example.com"), 0));
}

fn check_one_address(cache: &mut DnsCache, query_flags: u64) {
    let found = hit(cache, &a_key("www.example.com"), query_flags);
    assert_eq!(found.rcode, DNS_RCODE_SUCCESS);
    assert_eq!(found.query_flags, SD_RESOLVED_CONFIDENTIAL);
    assert_eq!(dns_answer_size(&found.answer), 1);
    assert!(dns_answer_contains(
        &found.answer,
        &record("www.example.com", ONE)
    ));
}

#[test]
fn dns_cache_lookup_success() {
    let mut cache = new_cache();
    let args = a("www.example.com").add_same(address(ONE), 3600);
    args.put(&mut cache).unwrap();
    assert_eq!(dns_cache_size(&cache), 1);
    check_one_address(&mut cache, 0);
}

#[test]
fn dns_cache_lookup_clamp_ttl() {
    let mut cache = new_cache();
    let args = a("www.example.com").add_same(address(ONE), 3600);
    args.put(&mut cache).unwrap();
    assert_eq!(dns_cache_size(&cache), 1);
    check_one_address(&mut cache, SD_RESOLVED_CLAMP_TTL);
}

/// The TTL and the expiry of the only record there is.
fn ttl_and_until(cache: &mut DnsCache, name: &str, query_flags: u64) -> (u32, Usec) {
    let found = hit(cache, &a_key(name), query_flags);
    assert_eq!(dns_answer_size(&found.answer), 1);
    let i = found.answer.iter().next().unwrap();
    (i.rr.ttl.get(), i.until)
}

#[test]
fn dns_cache_lookup_does_not_apply_stale_clamp_to_fresh_entry() {
    let mut cache = new_cache();
    let args = a("www.example.com")
        .retention(USEC_PER_HOUR)
        .add_same(address(ONE), 3600);
    let t = now(CLOCK_BOOTTIME);
    args.put(&mut cache).unwrap();
    assert_eq!(dns_cache_size(&cache), 1);

    // Neither the limit for stale records, nor the time until the item is dropped.
    let (ttl, until) = ttl_and_until(&mut cache, "www.example.com", SD_RESOLVED_CLAMP_TTL);
    assert!(Usec::from(ttl) * USEC_PER_SEC > CACHE_STALE_TTL_MAX_USEC);
    let ttl = 3600 * USEC_PER_SEC;
    assert!((t + ttl..=now(CLOCK_BOOTTIME) + ttl).contains(&until));
}

#[test]
fn dns_cache_lookup_applies_stale_clamp_to_expired_entry() {
    let mut cache = new_cache();
    let args = a("www.example.com")
        .retention(USEC_PER_HOUR)
        .add_same(address(ONE), 1);
    let t_put = now(CLOCK_BOOTTIME);
    args.put(&mut cache).unwrap();
    assert_eq!(dns_cache_size(&cache), 1);

    wait(2);

    // Stale, but not for long. The TTL is only ever reduced.
    let t = now(CLOCK_BOOTTIME);
    let (ttl, until) = ttl_and_until(&mut cache, "www.example.com", SD_RESOLVED_CLAMP_TTL);
    let max = CACHE_STALE_TTL_MAX_USEC;
    assert_eq!(ttl, 1);
    assert!((t + max..=now(CLOCK_BOOTTIME) + max).contains(&until));

    assert!(misses(
        &mut cache,
        &a_key("www.example.com"),
        SD_RESOLVED_CLAMP_TTL | SD_RESOLVED_NO_STALE
    ));

    // Without flags the truth, although that is in the past.
    let (_, until) = ttl_and_until(&mut cache, "www.example.com", 0);
    assert!((t_put + USEC_PER_SEC..=now(CLOCK_BOOTTIME) + USEC_PER_SEC).contains(&until));
}

#[test]
fn dns_cache_lookup_mdns_reports_real_expiry_without_flags() {
    let mut cache = new_cache();
    let args = PutArgs::mdns().add_a("ns1.example.local", ONE, 3600, SHARED);
    let t = now(CLOCK_BOOTTIME);
    args.put(&mut cache).unwrap();
    assert_eq!(dns_cache_size(&cache), 1);

    let (ttl, until) = ttl_and_until(&mut cache, "ns1.example.local", 0);
    assert_eq!(ttl, 3600);
    let ttl = 3600 * USEC_PER_SEC;
    assert!((t + ttl..=now(CLOCK_BOOTTIME) + ttl).contains(&until));
}

/// Looks for a name, and says which of both addresses it has.
fn found_addresses(cache: &mut DnsCache, name: &str) -> (bool, bool) {
    assert_eq!(dns_cache_size(cache), 1);
    let found = hit(cache, &a_key(name), 0);
    assert_eq!(found.rcode, DNS_RCODE_SUCCESS);
    assert_eq!(found.query_flags, SD_RESOLVED_CONFIDENTIAL);

    let contains = |a| dns_answer_contains(&found.answer, &record(name, a));
    let (one, two) = (contains(ONE), contains(TWO));
    assert_eq!(
        dns_answer_size(&found.answer),
        usize::from(one) + usize::from(two)
    );
    (one, two)
}

#[test]
fn dns_cache_lookup_returns_most_recent_response() {
    let mut cache = new_cache();
    for (a_, ttl) in [(ONE, 3600), (TWO, 2400)] {
        let args = a("www.example.com").add_same(address(a_), ttl);
        args.put(&mut cache).unwrap();
    }
    assert_eq!(
        found_addresses(&mut cache, "www.example.com"),
        (false, true)
    );
}

#[test]
fn dns_cache_lookup_retains_multiple_answers_from_one_response() {
    let mut cache = new_cache();
    let args = a("www.example.com")
        .add_same(address(ONE), 3600)
        .add_same(address(TWO), 3600);
    args.put(&mut cache).unwrap();
    assert_eq!(found_addresses(&mut cache, "www.example.com"), (true, true));
}

#[test]
fn dns_cache_lookup_nxdomain() {
    let mut cache = new_cache();
    let args = a("www.example.com").rcode(DNS_RCODE_NXDOMAIN).add_soa();
    args.put(&mut cache).unwrap();
    assert_eq!(dns_cache_size(&cache), 1);

    let found = hit(&mut cache, &a_key("www.example.com"), 0);
    assert_eq!(found.rcode, DNS_RCODE_NXDOMAIN);
    assert_eq!(
        found.query_flags,
        SD_RESOLVED_AUTHENTICATED | SD_RESOLVED_CONFIDENTIAL
    );
    assert_eq!(dns_answer_size(&found.answer), 1);
    let soa = DnsResourceRecord::new(
        dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_SOA, "example.com"),
        DnsRData::Soa(Soa {
            mname: "example.com".into(),
            rname: "root.example.com".into(),
            serial: 1,
            refresh: 1,
            retry: 1,
            expire: 1,
            minimum: 3600,
        }),
    );
    assert!(dns_answer_contains(&found.answer, &soa));
}

#[test]
fn dns_cache_lookup_any_always_misses() {
    let mut cache = new_cache();
    let args = a("www.example.com").add_same(address(ONE), 3600);
    args.put(&mut cache).unwrap();
    assert_eq!(dns_cache_size(&cache), 1);

    let key = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_ANY, "www.example.com");
    assert!(misses(&mut cache, &key, 0));
}

#[test]
fn dns_cache_lookup_mdns_multiple_shared_responses_are_cached() {
    let mut cache = new_cache();
    for a in [ONE, TWO] {
        let args = PutArgs::mdns().add_a("example.com", a, 3600, SHARED);
        args.put(&mut cache).unwrap();
    }
    assert_eq!(found_addresses(&mut cache, "example.com"), (true, true));
}

#[test]
fn dns_cache_lookup_mdns_multiple_unshared_responses_are_not_cached() {
    let mut cache = new_cache();
    for a in [ONE, TWO] {
        let args = PutArgs::mdns().add_a("example.com", a, 3600, CACHEABLE);
        args.put(&mut cache).unwrap();
    }
    assert_eq!(found_addresses(&mut cache, "example.com"), (false, true));
}

#[test]
fn dns_cache_prune() {
    let mut cache = new_cache();
    let args = PutArgs::new(DnsProtocol::Dns, None)
        .add_a("ns1.example.com", ONE, 1, CACHEABLE)
        .add_a("ns2.example.com", TWO, 3, CACHEABLE);
    args.put(&mut cache).unwrap();

    for expect in [2, 1, 0] {
        super::dns_cache_prune(&mut cache);
        assert_eq!(dns_cache_size(&cache), expect);
        assert_eq!(
            dns_cache_expiry_in_one_second(&cache, now(CLOCK_BOOTTIME)),
            expect > 0
        );
        if expect > 0 {
            wait(2);
        }
    }
}

// Below, when an item expires is not waited for, but follows from the time before and after it was put into the cache.

#[test]
fn dns_cache_stale_retention_honored_for_unicast() {
    let mut cache = new_cache();
    let args = a("ns1.example.com")
        .retention(USEC_PER_HOUR)
        .add_same(address(ONE), 1);
    let t = now(CLOCK_BOOTTIME);
    args.put(&mut cache).unwrap();
    assert_eq!(dns_cache_size(&cache), 1);

    assert!(!dns_cache_expiry_in_one_second(
        &cache,
        t + USEC_PER_HOUR - USEC_PER_SEC
    ));
    assert!(dns_cache_expiry_in_one_second(
        &cache,
        now(CLOCK_BOOTTIME) + USEC_PER_HOUR
    ));
}

fn expires_after_two_seconds(args: PutArgs) {
    let mut cache = new_cache();
    let t = now(CLOCK_BOOTTIME);
    args.put(&mut cache).unwrap();
    assert_eq!(dns_cache_size(&cache), 1);

    assert!(!dns_cache_expiry_in_one_second(&cache, t));
    assert!(dns_cache_expiry_in_one_second(
        &cache,
        now(CLOCK_BOOTTIME) + USEC_PER_SEC
    ));
}

#[test]
fn dns_cache_stale_retention_ignored_for_mdns() {
    // With a TTL of 1 it would be a goodbye.
    expires_after_two_seconds(PutArgs::mdns().retention(USEC_PER_HOUR).add_a(
        "ns1.example.local",
        ONE,
        2,
        SHARED,
    ));
}

#[test]
fn dns_cache_stale_retention_ignored_for_mdns_goodbye() {
    let mut cache = new_cache();
    // RFC 6762, section 10.1: the second one is to be gone after a second.
    for (ttl, expires) in [(3600, false), (1, true)] {
        let args =
            PutArgs::mdns()
                .retention(USEC_PER_HOUR)
                .add_a("ns1.example.local", ONE, ttl, SHARED);
        args.put(&mut cache).unwrap();
        assert_eq!(dns_cache_size(&cache), 1);
        assert_eq!(
            dns_cache_expiry_in_one_second(&cache, now(CLOCK_BOOTTIME)),
            expires
        );
    }
}

#[test]
fn dns_cache_stale_retention_ignored_for_llmnr() {
    expires_after_two_seconds(
        PutArgs::new(DnsProtocol::Llmnr, Some(a_key("ns1.local")))
            .retention(USEC_PER_HOUR)
            .add_same(address(ONE), 2),
    );
}

/// With a reply for `name` from 1.2.3.4 in the cache.
fn conflicts(name: &str, rr_name: &str, owner: u32) -> bool {
    let mut cache = new_cache();
    let args = a(name).add_same(address(ONE), 3600);
    args.put(&mut cache).unwrap();
    let owner = Ipv4Addr::from_bits(owner);
    dns_cache_check_conflicts(&mut cache, &record(rr_name, 0), Some(owner.into())).unwrap()
}

#[test]
fn dns_cache_check_conflicts_same_key_and_owner() {
    assert!(!conflicts("ns1.example.com", "ns1.example.com", 0x01020304));
}

#[test]
fn dns_cache_check_conflicts_same_key_different_owner() {
    assert!(conflicts("ns1.example.com", "ns1.example.com", 0x01020305));
}

#[test]
fn dns_cache_check_conflicts_different_key() {
    assert!(!conflicts("ns2.example.com", "ns1.example.com", 0x01020305));
}

fn new_mdns_packet() -> DnsPacket {
    dns_packet_new(DnsProtocol::Mdns, 0, DNS_PACKET_SIZE_MAX).unwrap()
}

#[test]
fn dns_cache_export_shared_to_packet() {
    let mut cache = new_cache();
    let args = PutArgs::mdns()
        .add_a("shared.example.com", ONE, 3600, SHARED)
        .add_a("unshared.example.com", 0xa87f01c0, 2400, CACHEABLE);
    args.put(&mut cache).unwrap();
    let args = a("dns.example.com").add_same(address(0xa9fe0100), 2400);
    args.put(&mut cache).unwrap();

    let mut packet = new_mdns_packet();
    super::dns_cache_export_shared_to_packet(&cache, &mut packet, 0, 50).unwrap();
    assert_eq!(
        packet.data(),
        b"\0\0\0\0\0\0\0\x01\0\0\0\0\
          \x06shared\x07example\x03com\0\0\x01\0\x01\0\0\x0e\x10\0\x04\xc0\xa8\x01\x7f"
    );
}

#[test]
fn dns_cache_export_shared_to_packet_multi() {
    let mut cache = new_cache();
    let args = PutArgs::mdns()
        .add_a("shared1.example.com", ONE, 3600, SHARED)
        .add_a("unshared.example.com", 0xa87f01c0, 2400, CACHEABLE)
        .add_a("shared2.example.com", TWO, 1800, SHARED);
    args.put(&mut cache).unwrap();

    let mut packet = new_mdns_packet();
    super::dns_cache_export_shared_to_packet(&cache, &mut packet, 0, 1).unwrap();
    // The order of the keys is up to the cache.
    let more = packet.more().unwrap();
    let mut packets = [packet.data(), more.data()];
    packets.sort();
    assert_eq!(
        packets,
        [
            b"\0\0\0\0\0\0\0\x01\0\0\0\0\
              \x07shared1\x07example\x03com\0\0\x01\0\x01\0\0\x0e\x10\0\x04\xc0\xa8\x01\x7f",
            b"\0\0\0\0\0\0\0\x01\0\0\0\0\
              \x07shared2\x07example\x03com\0\0\x01\0\x01\0\0\x07\x08\0\x04\x7f\x01\xa8\xcc",
        ]
    );
    assert!(more.more().is_none());
}

fn dump(cache: &DnsCache) -> Vec<String> {
    let mut f = Vec::new();
    super::dns_cache_dump(cache, &mut f);
    let text = String::from_utf8(f).unwrap();
    let mut lines: Vec<_> = text.lines().map(str::to_owned).collect();
    lines.sort();
    lines
}

#[test]
fn dns_cache_dump_single_a() {
    let mut cache = new_cache();
    let args = a("www.example.com").add_same(address(ONE), 3600);
    args.put(&mut cache).unwrap();
    assert_eq!(dns_cache_size(&cache), 1);
    assert_eq!(dump(&cache), ["\twww.example.com IN A 192.168.1.127"]);
}

#[test]
fn dns_cache_dump_a_with_cname() {
    let mut cache = new_cache();
    let args = a("www.example.com")
        .add_cname("www.example.com", "example.com", 3600, CACHEABLE)
        .add_a("example.com", ONE, 3600, CACHEABLE);
    args.put(&mut cache).unwrap();
    assert_eq!(dns_cache_size(&cache), 2);
    assert_eq!(
        dump(&cache),
        [
            "\texample.com IN A 192.168.1.127",
            "\twww.example.com IN CNAME example.com"
        ]
    );
}

#[test]
fn dns_cache_dump_json_basic() {
    let mut cache = new_cache();
    let args = a("www.example.com").add_same(address(ONE), 3600);
    args.put(&mut cache).unwrap();
    assert_eq!(dns_cache_size(&cache), 1);

    let v = dns_cache_dump_to_json(&cache).unwrap();
    let until = v[0]["until"].as_u64().unwrap();
    let expect = format!(
        r#"[{{ "key" : {{ "class" : 1, "type" : 1, "name" : "www.example.com" }},
               "rrs" : [ {{ "rr" : {{ "key" : {{ "class" : 1, "type" : 1, "name" : "www.example.com" }},
                                      "address" : [ 192, 168, 1, 127 ] }},
                            "raw" : "A3d3dwdleGFtcGxlA2NvbQAAAQABAAAOEAAEwKgBfw==" }} ],
               "until" : {until} }}]"#
    );
    let expect = json::parse(&expect, json::ParseFlags::empty()).unwrap();
    assert!(json::equal(&v, &expect), "{v}");
}

// What follows is not in upstream's test.

fn nsec(name: &str, types: &[u16]) -> PutArgs {
    let mut d = Nsec {
        next_domain_name: "z.example.com".into(),
        ..Default::default()
    };
    for t in types {
        d.types.set((*t).into()).unwrap();
    }
    PutArgs::dns(DNS_TYPE_NSEC, name).add_same(DnsRData::Nsec(d), 3600)
}

#[test]
fn nsec_answers_for_other_types() {
    let mut cache = new_cache();
    let mx = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_MX, "a.example.com");
    let ds = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_DS, "a.example.com");
    let args = nsec("a.example.com", &[DNS_TYPE_A]);
    args.put(&mut cache).unwrap();

    // MX and others follow a CNAME, so that NSEC is only looked at for those who do not want that.
    assert!(misses(&mut cache, &mx, 0));
    let found = hit(&mut cache, &mx, SD_RESOLVED_NO_CNAME);
    assert_eq!((found.rcode, found.answer.len()), (DNS_RCODE_SUCCESS, 1));
    // That it exists does not say what it is.
    assert!(misses(
        &mut cache,
        &a_key("a.example.com"),
        SD_RESOLVED_NO_CNAME
    ));
    // DS is found, but only as NSEC.
    let found = hit(&mut cache, &ds, SD_RESOLVED_NO_CNAME);
    assert_eq!(found.rcode, DNS_RCODE_SUCCESS);

    // Of the upper zone.
    assert!(!nsec("a.example.com", &[DNS_TYPE_NS]).is_cached());
    assert!(nsec("a.example.com", &[DNS_TYPE_NS, DNS_TYPE_SOA]).is_cached());
}

#[test]
fn follows_cname_and_dname() {
    let mut cache = new_cache();
    let dname = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_DNAME, "old.example.com");
    let args = a("www.example.com")
        .add_cname("www.example.com", "example.com", 3600, CACHEABLE)
        .add(
            &dname,
            DnsRData::Ptr("new.example.com".into()),
            3600,
            CACHEABLE,
        );
    args.put(&mut cache).unwrap();

    let found = |cache: &mut DnsCache, name, flags| {
        dns_cache_lookup(cache, &a_key(name), flags)
            .unwrap()
            .and_then(|f| f.answer.iter().next().map(|i| i.rr.key.type_))
    };
    assert_eq!(
        found(&mut cache, "www.example.com", 0),
        Some(DNS_TYPE_CNAME)
    );
    assert_eq!(
        found(&mut cache, "a.b.old.example.com", 0),
        Some(DNS_TYPE_DNAME)
    );
    assert_eq!(found(&mut cache, "bold.example.com", 0), None);
    assert_eq!(
        found(&mut cache, "www.example.com", SD_RESOLVED_NO_CNAME),
        None
    );
    // The DNAME only came along.
    let primary = SD_RESOLVED_REQUIRE_PRIMARY;
    assert!(found(&mut cache, "www.example.com", primary).is_some());
    assert_eq!(found(&mut cache, "a.old.example.com", primary), None);
}

#[test]
fn negative_entries() {
    let mut cache = new_cache();
    let aaaa = dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_AAAA, "www.example.com");

    // NODATA is about the type.
    a("www.example.com").add_soa().put(&mut cache).unwrap();
    let found = hit(&mut cache, &a_key("www.example.com"), 0);
    assert_eq!(found.rcode, DNS_RCODE_SUCCESS);
    assert!(misses(&mut cache, &aaaa, 0));
    assert_eq!(dump(&cache), ["\twww.example.com IN A -- NODATA"]);

    // NXDOMAIN is about the name.
    let args = a("www.example.com").rcode(DNS_RCODE_NXDOMAIN).add_soa();
    args.put(&mut cache).unwrap();
    assert_eq!(hit(&mut cache, &aaaa, 0).rcode, DNS_RCODE_NXDOMAIN);
    assert_eq!(dump(&cache), ["\twww.example.com IN ANY -- NXDOMAIN"]);
    let v = dns_cache_dump_to_json(&cache).unwrap();
    assert_eq!(v[0]["type"], "NXDOMAIN");

    // Nobody can say that about names there.
    let mut args = a("foo.resolver.arpa").rcode(DNS_RCODE_NXDOMAIN);
    dns_answer_add_soa(&mut args.answer, "arpa", 3600, 0).unwrap();
    assert!(!args.is_cached());

    let args = a("example.org").rcode(DNS_RCODE_SERVFAIL);
    args.put(&mut cache).unwrap();
    let found = hit(&mut cache, &a_key("example.org"), 0);
    assert_eq!((found.rcode, found.query_flags), (DNS_RCODE_SERVFAIL, 0));
}

#[test]
fn shared_records_expire_one_by_one() {
    let mut cache = new_cache();
    let args =
        PutArgs::mdns()
            .add_a("foo.local", ONE, 2, SHARED)
            .add_a("foo.local", TWO, 3600, SHARED);
    args.put(&mut cache).unwrap();
    wait(2);
    super::dns_cache_prune(&mut cache);
    assert_eq!(found_addresses(&mut cache, "foo.local"), (false, true));
    assert_eq!(cache.by_expiry.len(), 1);

    dns_cache_flush(&mut cache);
    assert!(dns_cache_is_empty(&cache) && cache.by_expiry.is_empty());
}

#[test]
fn export_to_many_packets() {
    let mut cache = new_cache();
    cache.cache_max = 1 << 16;
    for i in 0..3000 {
        let name = format!("{}.{i}.local", "a".repeat(40));
        let args = PutArgs::mdns().add_a(&name, i, 3600, SHARED);
        args.put(&mut cache).unwrap();
    }

    // With 0 only what fits into the packet, otherwise all.
    for (max_rr, all) in [(0, false), (1, true), (5000, true)] {
        let mut packet = new_mdns_packet();
        super::dns_cache_export_shared_to_packet(&cache, &mut packet, 0, max_rr).unwrap();
        let mut n = usize::from(packet.ancount());
        let mut more = packet.more();
        assert_eq!(more.is_some(), all);
        while let Some(p) = more {
            sd_dns::dns_packet::dns_packet_extract(&p).unwrap();
            assert_eq!(p.answer().len(), usize::from(p.ancount()));
            n += p.answer().len();
            more = p.more();
        }
        assert_eq!(n == 3000, all, "{n}");
    }
}
