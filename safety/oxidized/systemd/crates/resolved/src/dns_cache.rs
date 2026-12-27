//! What we learnt from others, until it expires.

use std::collections::{BTreeMap, VecDeque};

use sd_basic::af_list::af_to_name_short;
use sd_basic::format_ifname::format_ifname;
use sd_basic::time::{USEC_PER_HOUR, now, usec_add, usec_sub_unsigned};
use sd_dns::dns_answer::{
    DnsAnswerFlags, dns_answer_add_full, dns_answer_find_cname_or_dname, dns_answer_find_soa,
    dns_answer_match_key, dns_answer_min_ttl,
};
use sd_dns::dns_domain::{dns_name_endswith, dns_name_parent};
use sd_dns::dns_packet::{
    DNS_RCODE_NXDOMAIN, DNS_RCODE_SERVFAIL, DNS_RCODE_SUCCESS, dns_packet_append_rr,
    dns_packet_new_query, format_dns_rcode,
};
use sd_dns::dns_rr::{
    DnsRData, dns_resource_key_match_cname_or_dname, dns_resource_key_match_rr,
    dns_resource_key_new, dns_resource_key_to_json, dns_resource_record_clamp_ttl,
    dns_resource_record_equal, dns_resource_record_to_json, dns_resource_record_to_wire_format,
};
use sd_dns::dns_type::*;
use sd_dns::resolved_def::*;
use sd_varlink::json::{Builder, Value};

use crate::prelude::*;

/// RFC 1536, Section 5 wants no limit.
pub const DEFAULT_CACHE_MAX: u32 = 4096;
pub const CACHE_MAX_UPPER_LIMIT: u32 = 1 << 24;

/// RFC 8767, Section 6
pub const CACHE_STALE_TTL_MAX_USEC: Usec = 30 * USEC_PER_SEC;

/// Without `StaleRetentionSec=` nothing stays longer than that.
const CACHE_TTL_MAX_USEC: Usec = 2 * USEC_PER_HOUR;

/// For other rcodes than SUCCESS and NXDOMAIN, which at present is SERVFAIL only.
const CACHE_TTL_STRANGE_RCODE_USEC: Usec = 10 * USEC_PER_SEC;

const CACHEABLE_QUERY_FLAGS: u64 = SD_RESOLVED_AUTHENTICATED | SD_RESOLVED_CONFIDENTIAL;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DnsCacheItemType {
    Positive,
    Nodata,
    Nxdomain,
    /// Another rcode.
    Rcode(i32),
}

impl std::fmt::Display for DnsCacheItemType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Positive => f.write_str("POSITIVE"),
            Self::Nodata => f.write_str("NODATA"),
            Self::Nxdomain => f.write_str("NXDOMAIN"),
            Self::Rcode(rcode) => f.write_str(&format_dns_rcode(*rcode)),
        }
    }
}

struct DnsCacheItem {
    type_: DnsCacheItemType,
    key: Rc<DnsResourceKey>,
    /// Of positive items.
    rr: Option<Rc<DnsResourceRecord>>,
    /// All of the reply, if it was asked for with this key and not just came along with another one. Only then it has what
    /// proves that something does not exist, or is a wildcard.
    answer: Option<DnsAnswer>,
    full_packet: Option<Rc<DnsPacket>>,

    /// When the item is dropped. That is `until_valid`, unless `StaleRetentionSec=` applies.
    until: Usec,
    /// When the TTL expires.
    until_valid: Usec,
    /// `SD_RESOLVED_AUTHENTICATED` and `SD_RESOLVED_CONFIDENTIAL`
    query_flags: u64,
    dnssec_result: Option<DnssecResult>,

    ifindex: i32,
    owner_address: Option<IpAddr>,
    shared_owner: bool,

    /// Tells items apart that expire at the same time.
    id: u64,
}

impl DnsCacheItem {
    /// `DNS_CACHE_ITEM_IS_PRIMARY()`
    fn is_primary(&self) -> bool {
        self.answer.is_some()
    }
}

#[derive(Default)]
pub struct DnsCache {
    /// The newest item first.
    by_key: IndexMap<Rc<DnsResourceKey>, VecDeque<DnsCacheItem>>,
    by_expiry: BTreeMap<(Usec, u64), Rc<DnsResourceKey>>,
    last_id: u64,
    pub n_hit: u32,
    pub n_miss: u32,
    pub cache_max: u32,
}

/// What the cache knows about a key.
pub struct DnsCacheLookup {
    pub rcode: i32,
    pub answer: DnsAnswer,
    pub full_packet: Option<Rc<DnsPacket>>,
    pub query_flags: u64,
    pub dnssec_result: Option<DnssecResult>,
}

/// Where an answer came from and how long it may stay, the same for all its records.
struct Reply<'a> {
    protocol: DnsProtocol,
    answer: &'a DnsAnswer,
    full_packet: Option<&'a Rc<DnsPacket>>,
    query_flags: u64,
    dnssec_result: Option<DnssecResult>,
    timestamp: Usec,
    owner_address: Option<IpAddr>,
    stale_retention_usec: Usec,
}

fn dns_cache_item_unlink_and_free(c: &mut DnsCache, key: &DnsResourceKey, index: usize) {
    let Some(items) = c.by_key.get_mut(key) else {
        return;
    };
    if let Some(i) = items.remove(index) {
        c.by_expiry.remove(&(i.until, i.id));
    }
    if items.is_empty() {
        c.by_key.swap_remove(key);
    }
}

fn dns_cache_remove_by_rr(c: &mut DnsCache, rr: &DnsResourceRecord) -> bool {
    let index = dns_cache_get(c, rr);
    if let Some(index) = index {
        dns_cache_item_unlink_and_free(c, &rr.key, index);
    }
    index.is_some()
}

fn dns_cache_remove_by_key(c: &mut DnsCache, key: &DnsResourceKey) {
    for i in c.by_key.swap_remove(key).into_iter().flatten() {
        c.by_expiry.remove(&(i.until, i.id));
    }
}

pub fn dns_cache_flush(c: &mut DnsCache) {
    c.by_key.clear();
    c.by_expiry.clear();
}

/// Makes space for `add` items. If that is more than the limit, they get in nevertheless, but nothing else stays.
fn dns_cache_make_space(c: &mut DnsCache, add: usize) {
    if add == 0 || c.cache_max == 0 {
        return;
    }
    while c.by_expiry.len() + add >= c.cache_max as usize
        && let Some(key) = c.by_expiry.values().next().cloned()
    {
        dns_cache_remove_by_key(c, &key);
    }
}

pub fn dns_cache_prune(c: &mut DnsCache) {
    let mut t = 0;

    while let Some((&(until, id), key)) = c.by_expiry.first_key_value() {
        if t == 0 {
            t = now(CLOCK_BOOTTIME);
        }
        if until > t {
            break;
        }

        let key = key.clone();
        let items = c.by_key.get(&key);
        // Of a set that several hosts own only this one record is gone.
        let shared =
            items.and_then(|items| items.iter().position(|i| i.id == id && i.shared_owner));
        log_debug!(
            "Removing {}cache entry for {} (expired {}s ago)",
            if shared.is_some() { "shared " } else { "" },
            key,
            (t - until) / USEC_PER_SEC
        );

        match shared {
            Some(index) => dns_cache_item_unlink_and_free(c, &key, index),
            None => dns_cache_remove_by_key(c, &key),
        }
    }
}

pub fn dns_cache_expiry_in_one_second(c: &DnsCache, t: Usec) -> bool {
    c.by_expiry
        .first_key_value()
        .is_some_and(|((until, _), _)| *until <= usec_add(t, USEC_PER_SEC))
}

fn dns_cache_link_item(c: &mut DnsCache, mut i: DnsCacheItem) {
    c.last_id += 1;
    i.id = c.last_id;
    c.by_expiry.insert((i.until, i.id), i.key.clone());
    c.by_key.entry(i.key.clone()).or_default().push_front(i);
}

/// Where the record is among the items of its key.
fn dns_cache_get(c: &DnsCache, rr: &DnsResourceRecord) -> Option<usize> {
    c.by_key.get(&*rr.key)?.iter().position(|i| {
        i.rr.as_ref()
            .is_some_and(|r| dns_resource_record_equal(r, rr) == Ok(true))
    })
}

fn calculate_until_valid(
    rr: &DnsResourceRecord,
    min_ttl: u32,
    nsec_ttl: u32,
    timestamp: Usec,
    use_soa_minimum: bool,
) -> Usec {
    let mut ttl = min_ttl.min(nsec_ttl);
    // RFC 2308, section 5: how long to remember that there is nothing.
    if use_soa_minimum && let Some(soa) = rr.soa() {
        ttl = ttl.min(soa.minimum);
    }

    let mut u = (Usec::from(ttl) * USEC_PER_SEC).min(CACHE_TTL_MAX_USEC);
    // Not longer than the signature is valid.
    if rr.expiry.get() != USEC_INFINITY {
        u = u.min(rr.expiry.get().saturating_sub(now(libc::CLOCK_REALTIME)));
    }
    timestamp + u
}

fn calculate_until(until_valid: Usec, stale_retention_usec: Usec) -> Usec {
    usec_add(until_valid, stale_retention_usec)
}

fn dns_cache_put_positive(
    c: &mut DnsCache,
    reply: &Reply<'_>,
    rr: &Rc<DnsResourceRecord>,
    primary: bool,
    query_flags: u64,
    shared_owner: bool,
    ifindex: i32,
) {
    if dns_class_is_pseudo(rr.key.class) || dns_type_is_pseudo(rr.key.type_) {
        return;
    }

    // An answer is only worth something as long as all of its records are valid.
    let mut min_ttl = rr.ttl.get();
    if primary {
        min_ttl = min_ttl.min(dns_answer_min_ttl(reply.answer));
    }
    if min_ttl == 0 {
        let removed = dns_cache_remove_by_rr(c, rr);
        log_debug!(
            "{}: {}",
            if removed {
                "Removed zero TTL entry from cache"
            } else {
                "Not caching zero TTL cache entry"
            },
            rr.key
        );
        return;
    }

    let until_valid = calculate_until_valid(rr, min_ttl, u32::MAX, reply.timestamp, false);
    let i = DnsCacheItem {
        type_: DnsCacheItemType::Positive,
        key: rr.key.clone(),
        rr: Some(rr.clone()),
        answer: primary.then(|| reply.answer.clone()),
        full_packet: reply.full_packet.filter(|_| primary).cloned(),
        until: calculate_until(until_valid, reply.stale_retention_usec),
        until_valid,
        query_flags: query_flags & CACHEABLE_QUERY_FLAGS,
        dnssec_result: reply.dnssec_result,
        ifindex,
        owner_address: reply.owner_address,
        shared_owner,
        id: 0,
    };

    if let Some(index) = dns_cache_get(c, rr)
        && let Some(existing) = c.by_key.get_mut(&rr.key).and_then(|i| i.get_mut(index))
    {
        c.by_expiry.remove(&(existing.until, existing.id));
        c.by_expiry.insert((i.until, existing.id), i.key.clone());
        *existing = DnsCacheItem {
            id: existing.id,
            ..i
        };
        return;
    }

    // A goodbye of something we do not have.
    if reply.protocol == DnsProtocol::Mdns && rr.ttl.get() <= 1 {
        return;
    }

    dns_cache_make_space(c, 1);

    log_debug!(
        "Added positive {} {}{} cache entry for {} {}s on {}/{}/{}",
        if i.query_flags & SD_RESOLVED_AUTHENTICATED != 0 {
            "authenticated"
        } else {
            "unauthenticated"
        },
        if i.query_flags & SD_RESOLVED_CONFIDENTIAL != 0 {
            "confidential"
        } else {
            "non-confidential"
        },
        if i.shared_owner { " shared" } else { "" },
        i.key,
        (i.until - reply.timestamp) / USEC_PER_SEC,
        match i.ifindex {
            0 => "*".into(),
            ifindex => format_ifname(ifindex).unwrap_or_else(|_| ifindex.to_string()),
        },
        af_to_name_short(match i.owner_address {
            None => AF_UNSPEC,
            Some(IpAddr::V4(_)) => AF_INET,
            Some(IpAddr::V6(_)) => AF_INET6,
        }),
        i.owner_address
            .map_or_else(|| "n/a".into(), |a| a.to_string())
    );
    dns_cache_link_item(c, i);
}

/// Answers that are wrong although a server says so. RFC 9462, section 6.4 has NODATA for all names below resolver.arpa.
fn dns_special_use_domain_invalid_answer(key: &DnsResourceKey, rcode: i32) -> bool {
    rcode == DNS_RCODE_NXDOMAIN && dns_name_endswith(key.name(), "resolver.arpa") == Ok(true)
}

fn dns_cache_put_negative(
    c: &mut DnsCache,
    reply: &Reply<'_>,
    key: &Rc<DnsResourceKey>,
    rcode: i32,
    nsec_ttl: u32,
    soa: Option<&DnsResourceRecord>,
) {
    // Among them ANY, which has another meaning in this cache: see below.
    if dns_class_is_pseudo(key.class)
        || dns_type_is_pseudo(key.type_)
        || dns_special_use_domain_invalid_answer(key, rcode)
    {
        return;
    }

    let (type_, until) = match rcode {
        DNS_RCODE_SUCCESS | DNS_RCODE_NXDOMAIN => {
            let Some(soa) = soa else {
                return;
            };
            if nsec_ttl == 0 || soa.ttl.get() == 0 || soa.soa().is_none_or(|d| d.minimum == 0) {
                log_debug!("Not caching negative entry with zero SOA/NSEC/NSEC3 TTL: {key}");
                return;
            }
            let type_ = if rcode == DNS_RCODE_SUCCESS {
                DnsCacheItemType::Nodata
            } else {
                DnsCacheItemType::Nxdomain
            };
            // Usually the lowest TTL is that of the SOA record.
            let min_ttl = dns_answer_min_ttl(reply.answer);
            let until = calculate_until_valid(soa, min_ttl, nsec_ttl, reply.timestamp, true);
            (type_, until)
        }
        DNS_RCODE_SERVFAIL => (
            DnsCacheItemType::Rcode(rcode),
            reply.timestamp + CACHE_TTL_STRANGE_RCODE_USEC,
        ),
        _ => return,
    };

    dns_cache_make_space(c, 1);

    let item_key = if type_ == DnsCacheItemType::Nxdomain {
        // It applies to all types, and ANY stands for them. Positive items and NODATA of other types stay, since there is no
        // index by name to find them.
        dns_cache_remove_by_key(c, key);
        dns_resource_key_new(key.class, DNS_TYPE_ANY, key.name())
    } else {
        key.clone()
    };

    log_debug!(
        "Added {} cache entry for {} {}s",
        type_,
        item_key,
        (until - reply.timestamp) / USEC_PER_SEC
    );
    dns_cache_link_item(
        c,
        DnsCacheItem {
            type_,
            key: item_key,
            rr: None,
            answer: Some(reply.answer.clone()).filter(|a| !a.is_null()),
            full_packet: reply.full_packet.cloned(),
            until,
            until_valid: until,
            query_flags: reply.query_flags & CACHEABLE_QUERY_FLAGS,
            dnssec_result: reply.dnssec_result,
            ifindex: 0,
            owner_address: reply.owner_address,
            shared_owner: false,
            id: 0,
        },
    );
}

fn dns_cache_remove_previous(
    c: &mut DnsCache,
    key: Option<&Rc<DnsResourceKey>>,
    answer: &DnsAnswer,
) {
    // In LLMNR and DNS, but not in mDNS: only complete sets of records are kept.
    if let Some(key) = key {
        dns_cache_remove_by_key(c, key);
    }
    for i in answer {
        // Shared are records in mDNS that have not set the cache flush bit.
        if i.flags.contains(DnsAnswerFlags::CACHEABLE)
            && !i.flags.contains(DnsAnswerFlags::SHARED_OWNER)
        {
            dns_cache_remove_by_key(c, &i.rr.key);
        }
    }
}

/// NSEC and NSEC3 are only of interest if they are from the lower zone, unless it is about DS. So nothing can be learnt from
/// the cache about whether DS exists.
fn rr_eligible(rr: &DnsResourceRecord) -> bool {
    let types = match &rr.rdata {
        DnsRData::Nsec(d) => &d.types,
        DnsRData::Nsec3(d) => &d.types,
        _ => return true,
    };
    !types.is_set(DNS_TYPE_NS.into()) || types.is_set(DNS_TYPE_SOA.into())
}

/// `nsec_ttl` is `u32::MAX` if there is none.
#[allow(clippy::too_many_arguments)]
pub fn dns_cache_put(
    c: &mut DnsCache,
    cache_mode: DnsCacheMode,
    protocol: DnsProtocol,
    key: Option<&Rc<DnsResourceKey>>,
    rcode: i32,
    answer: &DnsAnswer,
    full_packet: Option<&Rc<DnsPacket>>,
    query_flags: u64,
    dnssec_result: Option<DnssecResult>,
    nsec_ttl: u32,
    owner_address: Option<IpAddr>,
    stale_retention_usec: Usec,
) -> Result {
    // mDNS does not look at the mode.
    if cache_mode == DnsCacheMode::No || c.cache_max == 0 {
        return Ok(());
    }

    dns_cache_remove_previous(c, key, answer);

    match rcode {
        DNS_RCODE_SUCCESS | DNS_RCODE_NXDOMAIN => {
            if answer.is_empty() {
                if let Some(key) = key {
                    log_debug!("Not caching negative entry without a SOA record: {key}");
                }
                return Ok(());
            }
        }
        // Some zones reply with it all the time, and forwarders tend to propagate that. It is kept for a short time only.
        DNS_RCODE_SERVFAIL => {}
        _ => return Ok(()),
    }

    dns_cache_make_space(c, answer.len() + usize::from(key.is_some()));

    let reply = Reply {
        protocol,
        answer,
        full_packet,
        query_flags,
        dnssec_result,
        timestamp: now(CLOCK_BOOTTIME),
        owner_address,
        // An expired answer is better than none if servers cannot be reached. But LLMNR and mDNS have no servers, there an
        // expired record means that somebody is gone (RFC 6762, section 5.2).
        stale_retention_usec: if protocol == DnsProtocol::Dns {
            stale_retention_usec
        } else {
            0
        },
    };

    for i in answer {
        if !i.flags.contains(DnsAnswerFlags::CACHEABLE) || !rr_eligible(&i.rr) {
            continue;
        }

        let primary = match key {
            Some(key) => {
                dns_resource_key_match_rr(key, &i.rr, None)?
                    || dns_resource_key_match_cname_or_dname(key, &i.rr.key, None)?
            }
            None => false,
        };
        // What was asked for is worth more than what came along with something else.
        if !primary
            && c.by_key
                .get(&i.rr.key)
                .and_then(VecDeque::front)
                .is_some_and(DnsCacheItem::is_primary)
        {
            return Ok(());
        }

        let mut item_query_flags = query_flags & SD_RESOLVED_CONFIDENTIAL;
        if i.flags.contains(DnsAnswerFlags::AUTHENTICATED) {
            item_query_flags |= SD_RESOLVED_AUTHENTICATED;
        }
        dns_cache_put_positive(
            c,
            &reply,
            &i.rr,
            primary,
            item_query_flags,
            i.flags.contains(DnsAnswerFlags::SHARED_OWNER),
            i.ifindex,
        );
    }

    // There are no negative answers in mDNS.
    let Some(key) = key else {
        return Ok(());
    };
    put_negative_if_missing(c, cache_mode, &reply, key, rcode, nsec_ttl).inspect_err(|_| {
        dns_cache_remove_by_key(c, key);
        for i in answer {
            if i.flags.contains(DnsAnswerFlags::CACHEABLE) {
                dns_cache_remove_by_key(c, &i.rr.key);
            }
        }
    })
}

/// If the answer has nothing for the key.
fn put_negative_if_missing(
    c: &mut DnsCache,
    cache_mode: DnsCacheMode,
    reply: &Reply<'_>,
    key: &Rc<DnsResourceKey>,
    rcode: i32,
    nsec_ttl: u32,
) -> Result {
    if dns_answer_match_key(reply.answer, key)?.is_some()
        // Then it is up to the target to be missing.
        || dns_answer_find_cname_or_dname(reply.answer, key)?.is_some()
    {
        return Ok(());
    }

    // RFC 2308 requires a SOA record. Strange rcodes do without.
    let soa = dns_answer_find_soa(reply.answer, key)?;
    match &soa {
        // Whoever has a signature for the key has to have one for this too.
        Some((_, flags))
            if reply.query_flags & SD_RESOLVED_AUTHENTICATED != 0
                && !flags.contains(DnsAnswerFlags::AUTHENTICATED) =>
        {
            return Ok(());
        }
        None if matches!(rcode, DNS_RCODE_SUCCESS | DNS_RCODE_NXDOMAIN) => return Ok(()),
        _ => {}
    }

    if cache_mode == DnsCacheMode::NoNegative {
        log_debug!("Not caching negative entry for: {key}, cache mode set to no-negative");
        return Ok(());
    }

    let soa = soa.as_ref().map(|(rr, _)| &**rr);
    dns_cache_put_negative(c, reply, key, rcode, nsec_ttl, soa);
    Ok(())
}

/// The items to answer with, the newest first.
fn dns_cache_get_by_key_follow_cname_dname_nsec<'a>(
    c: &'a DnsCache,
    k: &DnsResourceKey,
    query_flags: u64,
) -> Option<&'a VecDeque<DnsCacheItem>> {
    let get = |type_, name: &str| c.by_key.get(&DnsResourceKey::new(k.class, type_, name));
    let first_is =
        |items: &VecDeque<DnsCacheItem>, type_| items.front().is_some_and(|i| i.type_ == type_);

    if let Some(items) = c.by_key.get(k) {
        return Some(items);
    }

    let mut n = k.name();
    // ANY stands for all types there.
    if let Some(items) = get(DNS_TYPE_ANY, n)
        && first_is(items, DnsCacheItemType::Nxdomain)
    {
        return Some(items);
    }

    if dns_type_may_redirect(k.type_) && query_flags & SD_RESOLVED_NO_CNAME == 0 {
        if let Some(items) = get(DNS_TYPE_CNAME, n)
            && !first_is(items, DnsCacheItemType::Nodata)
        {
            return Some(items);
        }

        loop {
            if n.is_empty() {
                return None;
            }
            if let Some(items) = get(DNS_TYPE_DNAME, n)
                && !first_is(items, DnsCacheItemType::Nodata)
            {
                return Some(items);
            }
            if dns_name_parent(&mut n) != Ok(true) {
                return None;
            }
        }
    }

    if k.type_ != DNS_TYPE_NSEC {
        return get(DNS_TYPE_NSEC, n);
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn answer_add_clamp_ttl(
    answer: &mut DnsAnswer,
    rr: &Rc<DnsResourceRecord>,
    ifindex: i32,
    answer_flags: DnsAnswerFlags,
    rrsig: Option<&Rc<DnsResourceRecord>>,
    query_flags: u64,
    until: Usec,
    current: Usec,
) -> Result {
    let mut rr = rr.clone();
    let mut rrsig = rrsig.cloned();

    if query_flags & SD_RESOLVED_CLAMP_TTL != 0 {
        // Never 0, that would mean something else, in mDNS for example.
        let left_ttl = (until.saturating_sub(current) / USEC_PER_SEC).max(1);
        let left_ttl = left_ttl.try_into().unwrap_or(u32::MAX);

        dns_resource_record_clamp_ttl(&mut rr, left_ttl)?;
        if let Some(rrsig) = &mut rrsig {
            dns_resource_record_clamp_ttl(rrsig, left_ttl)?;
        }
    }

    dns_answer_add_full(answer, &rr, ifindex, answer_flags, rrsig.as_ref(), until)?;
    Ok(())
}

/// `None` if it knows nothing.
pub fn dns_cache_lookup(
    c: &mut DnsCache,
    key: &Rc<DnsResourceKey>,
    query_flags: u64,
) -> Result<Option<DnsCacheLookup>> {
    let found = lookup(c, key, query_flags)?;
    if found.is_some() {
        c.n_hit = c.n_hit.wrapping_add(1);
    } else {
        c.n_miss = c.n_miss.wrapping_add(1);
    }
    Ok(found)
}

fn lookup(c: &DnsCache, key: &DnsResourceKey, query_flags: u64) -> Result<Option<DnsCacheLookup>> {
    let is_set = |flag| query_flags & flag != 0;

    if key.type_ == DNS_TYPE_ANY || key.class == DNS_CLASS_ANY {
        // Only the network knows all of them.
        log_debug!("Ignoring cache for ANY lookup: {key}");
        return Ok(None);
    }

    let Some(items) = dns_cache_get_by_key_follow_cname_dname_nsec(c, key, query_flags) else {
        log_debug!("Cache miss for {key}");
        return Ok(None);
    };

    let current = now(CLOCK_BOOTTIME);
    let mut answer = DnsAnswer::default();
    let mut full_packet = None;
    let mut n = 0;
    let mut nxdomain = false;
    let mut nsec = None;
    let mut found_rcode = None;
    // What all of them have.
    let mut common_flags = CACHEABLE_QUERY_FLAGS;
    let mut dnssec_result = items.front().and_then(|j| j.dnssec_result);
    let mut previous: Option<&DnsCacheItem> = None;

    for j in items {
        if is_set(SD_RESOLVED_REQUIRE_PRIMARY) && !j.is_primary() {
            log_debug!(
                "Primary answer was requested for cache lookup for {key}, which we don't have."
            );
            return Ok(None);
        }
        if is_set(SD_RESOLVED_NO_STALE) && j.until_valid < current {
            log_debug!("Requested with no stale and TTL expired for {key}");
            return Ok(None);
        }

        match (j.type_, &j.rr) {
            (DnsCacheItemType::Nxdomain, _) => nxdomain = true,
            (DnsCacheItemType::Rcode(rcode), _) => found_rcode = Some(rcode),
            (_, Some(rr)) => {
                if let Some(d) = rr.nsec() {
                    nsec = Some((j, d));
                }
                n += 1;
            }
            _ => {}
        }

        common_flags &= j.query_flags;
        if j.dnssec_result != dnssec_result {
            dnssec_result = None;
        }

        // What is expired gets a short time from now on, so that clients do not hold on to it. That is only of interest for those
        // who want the TTL to be right: all others, like the browser of mDNS, get to know when it really expired.
        let until = if is_set(SD_RESOLVED_CLAMP_TTL) && j.until_valid < current {
            usec_add(current, CACHE_STALE_TTL_MAX_USEC)
        } else {
            j.until_valid
        };

        if let Some(a) = &j.answer {
            // All items of a set usually have the same.
            if !previous
                .and_then(|p| p.answer.as_ref())
                .is_some_and(|p| p.is_same(a))
            {
                for i in a {
                    answer_add_clamp_ttl(
                        &mut answer,
                        &i.rr,
                        i.ifindex,
                        i.flags,
                        i.rrsig.as_ref(),
                        query_flags,
                        until,
                        current,
                    )?;
                }
            }
        } else if let Some(rr) = &j.rr {
            let flags = if j.query_flags & SD_RESOLVED_AUTHENTICATED != 0 {
                DnsAnswerFlags::AUTHENTICATED
            } else {
                DnsAnswerFlags::empty()
            };
            answer_add_clamp_ttl(
                &mut answer,
                rr,
                j.ifindex,
                flags,
                None,
                query_flags,
                until,
                current,
            )?;
        }

        if full_packet.is_none() {
            full_packet = j.full_packet.clone();
        }
        previous = Some(j);
    }

    let (rcode, query_flags, dnssec_result) = if let Some(rcode) = found_rcode {
        log_debug!("RCODE {} cache hit for {key}", format_dns_rcode(rcode));
        (rcode, 0, dnssec_result)
    } else if let Some((j, d)) = nsec
        // Those we have are from the lower zone of a cut, but DS is in the upper one.
        && !matches!(key.type_, DNS_TYPE_NSEC | DNS_TYPE_DS)
    {
        log_debug!("NSEC NODATA cache hit for {key}");
        if [key.type_, DNS_TYPE_CNAME, DNS_TYPE_DNAME]
            .into_iter()
            .any(|t| d.types.is_set(t.into()))
        {
            return Ok(None);
        }
        (DNS_RCODE_SUCCESS, j.query_flags, j.dnssec_result)
    } else {
        log_debug!(
            "{} cache hit for {key}",
            if n > 0 {
                "Positive"
            } else if nxdomain {
                "NXDOMAIN"
            } else {
                "NODATA"
            }
        );
        let rcode = if n == 0 && nxdomain {
            DNS_RCODE_NXDOMAIN
        } else {
            DNS_RCODE_SUCCESS
        };
        (rcode, common_flags, dnssec_result)
    };

    Ok(Some(DnsCacheLookup {
        rcode,
        answer,
        full_packet,
        query_flags,
        dnssec_result,
    }))
}

/// Whether somebody else has other records for the same key.
pub fn dns_cache_check_conflicts(
    cache: &mut DnsCache,
    rr: &DnsResourceRecord,
    owner_address: Option<IpAddr>,
) -> Result<bool> {
    dns_cache_prune(cache);

    let Some(items) = cache.by_key.get(&*rr.key) else {
        return Ok(false);
    };
    let same_owner = items.iter().all(|i| i.owner_address == owner_address);
    Ok(!same_owner && dns_cache_get(cache, rr).is_none())
}

/// Appends known answers, and more packets if they do not fit. The TC bit is up to the caller.
///
/// # Panics
/// If the packet is not one of mDNS.
#[expect(
    clippy::panic_in_result_fn,
    reason = "C asserts this as well, and it is about a packet that we made"
)]
pub fn dns_cache_export_shared_to_packet(
    cache: &DnsCache,
    p: &mut DnsPacket,
    ts: Usec,
    mut max_rr: u32,
) -> Result {
    assert!(
        p.protocol == DnsProtocol::Mdns,
        "only mDNS has known answers"
    );

    let new_packet = || dns_packet_new_query(DnsProtocol::Mdns, 0, true);
    let append = |p: &mut DnsPacket, rr| dns_packet_append_rr(p, rr, DnsAnswerFlags::empty());
    let mut more: Vec<DnsPacket> = Vec::new();
    let mut ancount = 0;

    for j in cache.by_key.values().flatten() {
        let Some(rr) = &j.rr else {
            continue;
        };
        let ttl = rr.ttl.get();
        if !j.shared_owner
            // A goodbye, RFC 6762, section 10.1
            || ttl <= 1
            // Less than half of its time left, RFC 6762, section 7.1
            || usec_sub_unsigned(j.until, ts) < Usec::from(ttl) * USEC_PER_SEC / 2
        {
            continue;
        }

        if max_rr > 0 && ancount >= max_rr {
            more.last_mut().unwrap_or(p).set_ancount(ancount as u16);
            ancount = 0;
            more.push(new_packet()?);
            max_rr = u32::MAX;
        }

        match append(more.last_mut().unwrap_or(p), rr) {
            Err(Errno::EMSGSIZE) => {
                if max_rr == 0 {
                    break;
                }
                more.last_mut().unwrap_or(p).set_ancount(ancount as u16);
                ancount = 0;
                let mut next = new_packet()?;
                append(&mut next, rr)?;
                more.push(next);
            }
            r => _ = r?,
        }
        ancount += 1;
    }
    more.last_mut().unwrap_or(p).set_ancount(ancount as u16);

    let mut next = None;
    for packet in more.into_iter().rev() {
        packet.set_more(next);
        next = Some(Rc::new(packet));
    }
    if next.is_some() {
        p.set_more(next);
    }
    Ok(())
}

pub fn dns_cache_dump(cache: &DnsCache, f: &mut dyn std::io::Write) {
    for j in cache.by_key.values().flatten() {
        let _ = match &j.rr {
            Some(rr) => writeln!(f, "\t{rr}"),
            None => writeln!(f, "\t{} -- {}", j.key, j.type_),
        };
    }
}

pub fn dns_cache_dump_to_json(cache: &DnsCache) -> Result<Value> {
    let mut c = Vec::new();
    for items in cache.by_key.values() {
        let Some(i) = items.front() else {
            continue;
        };
        let d = Builder::new().pair("key", dns_resource_key_to_json(&i.key));
        let d = if i.rr.is_some() {
            let mut rrs = Vec::new();
            for rr in items.iter().filter_map(|j| j.rr.as_ref()) {
                // Not in canonical form, since DNS-SD needs the case.
                let wire_format = dns_resource_record_to_wire_format(rr, false)?;
                rrs.push(
                    Builder::new()
                        .pair("rr", dns_resource_record_to_json(rr))
                        .base64("raw", &wire_format.data)
                        .build(),
                );
            }
            d.pair("rrs", rrs)
        } else if i.type_ == DnsCacheItemType::Nodata {
            d.pair("rrs", Vec::<Value>::new())
        } else {
            d.string("type", i.type_.to_string().as_str())
        };
        c.push(d.unsigned("until", i.until).build());
    }
    Ok(c.into())
}

pub fn dns_cache_is_empty(cache: &DnsCache) -> bool {
    cache.by_key.is_empty()
}

/// Of keys, not of records.
pub fn dns_cache_size(cache: &DnsCache) -> usize {
    cache.by_key.len()
}

#[cfg(test)]
#[path = "tests/dns_cache.rs"]
mod tests;
