//! `src/shared/dns-answer.c`: an ordered set of records, each with the interface it is about and what is known about it.

use std::hash::{Hash, Hasher};
use std::io::Write;
use std::rc::Rc;

use indexmap::IndexSet;
use indexmap::set::Slice;
use sd_basic::log::LOG_DEBUG;
use sd_basic::random_util::random_u64_range;
use sd_basic::time::{USEC_INFINITY, Usec};
use sd_basic::{Errno, Result, log_debug};
use sd_varlink::json::{Builder, Value};

use crate::dns_domain::{
    dns_name_change_suffix, dns_name_endswith, dns_name_equal, dns_name_parent,
};
use crate::dns_rr::{
    DnsRData, DnsResourceKey, DnsResourceRecord, Soa, dns_resource_key_equal,
    dns_resource_key_match_cname_or_dname, dns_resource_key_match_rr, dns_resource_key_match_soa,
    dns_resource_key_new, dns_resource_record_equal, dns_resource_record_is_link_local_address,
    dns_resource_record_to_json, dns_resource_record_to_wire_format,
};
use crate::dns_type::{
    DNS_CLASS_IN, DNS_TYPE_CNAME, DNS_TYPE_DNAME, DNS_TYPE_NSEC, DNS_TYPE_NSEC3, DNS_TYPE_RRSIG,
    DNS_TYPE_SOA, dns_class_is_pseudo, dns_type_is_pseudo, dns_type_may_redirect,
};

/// As many as fit into a packet.
const ITEMS_MAX: usize = u16::MAX as usize;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct DnsAnswerFlags: u32 {
        const AUTHENTICATED = 1 << 0;
        const CACHEABLE = 1 << 1;
        /// Of mDNS: several hosts may own records of this set.
        const SHARED_OWNER = 1 << 2;
        /// Of mDNS: sets the cache flush bit in the class of the record.
        const CACHE_FLUSH = 1 << 3;
        /// Of mDNS: the record is about to disappear.
        const GOODBYE = 1 << 4;
        /// The section of the packet it was found in, as the next two.
        const SECTION_ANSWER = 1 << 5;
        const SECTION_AUTHORITY = 1 << 6;
        const SECTION_ADDITIONAL = 1 << 7;
        /// Of mDNS: do not merge a record without a lifetime with one that has one.
        const REFUSE_TTL_NO_MATCH = 1 << 8;

        const MASK_SECTIONS = Self::SECTION_ANSWER.bits()
            | Self::SECTION_AUTHORITY.bits()
            | Self::SECTION_ADDITIONAL.bits();
    }
}

/// `Eq` and `Hash` are about the record and the interface only.
#[derive(Clone, Debug)]
pub struct DnsAnswerItem {
    pub rr: Rc<DnsResourceRecord>,
    /// The signature that the record was validated with.
    pub rrsig: Option<Rc<DnsResourceRecord>>,
    pub ifindex: i32,
    pub flags: DnsAnswerFlags,
    pub until: Usec,
}

impl PartialEq for DnsAnswerItem {
    fn eq(&self, other: &Self) -> bool {
        self.ifindex == other.ifindex && self.rr == other.rr
    }
}

impl Eq for DnsAnswerItem {}

impl Hash for DnsAnswerItem {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.ifindex.hash(state);
        self.rr.hash(state);
    }
}

/// Cheap to clone, and copied when a clone is changed.
///
/// The default is C's NULL, which differs from an answer without records in one respect only: see
/// [`is_null`](Self::is_null).
#[derive(Clone, Debug, Default)]
pub struct DnsAnswer {
    items: Option<Rc<IndexSet<DnsAnswerItem>>>,
}

impl DnsAnswer {
    /// `DNS_ANSWER_FOREACH()` and those with more variables.
    pub fn iter(&self) -> indexmap::set::Iter<'_, DnsAnswerItem> {
        match &self.items {
            Some(items) => items.iter(),
            None => Slice::new().iter(),
        }
    }

    /// `dns_answer_size()`
    pub fn len(&self) -> usize {
        self.items.as_ref().map_or(0, |items| items.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether there never was an answer, or its last record was removed. A packet with nothing but an OPT record has an
    /// answer without records instead, and the cache takes such a one for the reply to a query.
    pub fn is_null(&self) -> bool {
        self.items.is_none()
    }

    /// `a == b` of pointers in C.
    pub fn is_same(&self, other: &Self) -> bool {
        match (&self.items, &other.items) {
            (Some(a), Some(b)) => Rc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }

    /// `dns_answer_reserve_or_clone()`: a copy of what others hold as well does not know anymore until when the records are
    /// valid.
    fn items_mut(&mut self) -> &mut IndexSet<DnsAnswerItem> {
        let items = self.items.get_or_insert_default();
        if Rc::strong_count(items) > 1 {
            *items = Rc::new(
                items
                    .iter()
                    .map(|i| DnsAnswerItem {
                        until: USEC_INFINITY,
                        ..i.clone()
                    })
                    .collect(),
            );
        }
        Rc::make_mut(items)
    }

    fn null_if_empty(&mut self) {
        if self.is_empty() {
            self.items = None;
        }
    }
}

impl<'a> IntoIterator for &'a DnsAnswer {
    type Item = &'a DnsAnswerItem;
    type IntoIter = indexmap::set::Iter<'a, DnsAnswerItem>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// With room for `n` records, but there may be more.
pub fn dns_answer_new(n: usize) -> DnsAnswer {
    DnsAnswer {
        items: Some(Rc::new(IndexSet::with_capacity(n.min(ITEMS_MAX)))),
    }
}

/// `dns_answer_add_full()` and `dns_answer_add_extend_full()`. False if the record was there already, in which case the one
/// that lives longer is kept.
pub fn dns_answer_add_full(
    a: &mut DnsAnswer,
    rr: &Rc<DnsResourceRecord>,
    ifindex: i32,
    flags: DnsAnswerFlags,
    rrsig: Option<&Rc<DnsResourceRecord>>,
    until: Usec,
) -> Result<bool> {
    let new = DnsAnswerItem {
        rr: rr.clone(),
        rrsig: rrsig.cloned(),
        ifindex,
        flags,
        until,
    };
    let items = a.items_mut();

    let Some((index, exist)) = items.get_full(&new) else {
        if items.len() >= ITEMS_MAX {
            return Err(Errno::ENOSPC);
        }
        items.insert(new);
        return Ok(true);
    };

    // RFC 2181, section 5.2 says to refuse records of one set with different TTLs. That is not taken so seriously here,
    // unless one is 0 and the other is not, which means something in mDNS.
    let (ttl, exist_ttl) = (rr.ttl.get(), exist.rr.ttl.get());
    if (ttl == 0) != (exist_ttl == 0) {
        if (exist.flags | flags).contains(DnsAnswerFlags::REFUSE_TTL_NO_MATCH) {
            return Err(sd_shared::log_full_synthetic!(
                LOG_DEBUG,
                Errno::EINVAL,
                "Refusing to merge RRs with zero TTL and non-zero TTL: {} vs. {}",
                rr,
                exist.rr
            ));
        }

        log_debug!(
            "Merging RRs with zero TTL and non-zero TTL (not RFC 2181/5.2 compliant): {} vs. {}",
            rr,
            exist.rr
        );
    }

    let mut merged = exist.clone();
    if ttl > exist_ttl {
        merged.rr = new.rr;
        if new.rrsig.is_some() {
            merged.rrsig = new.rrsig;
        }
    }
    merged.flags |= flags;

    if rr.key.type_ == DNS_TYPE_RRSIG {
        items.shift_remove_index(index);
        items.insert(merged);
    } else {
        items.replace(merged);
    }
    Ok(false)
}

/// `dns_answer_add()` and `dns_answer_add_extend()`
pub fn dns_answer_add(
    a: &mut DnsAnswer,
    rr: &Rc<DnsResourceRecord>,
    ifindex: i32,
    flags: DnsAnswerFlags,
    rrsig: Option<&Rc<DnsResourceRecord>>,
) -> Result<bool> {
    dns_answer_add_full(a, rr, ifindex, flags, rrsig, USEC_INFINITY)
}

pub fn dns_answer_add_soa(a: &mut DnsAnswer, name: &str, ttl: u32, ifindex: i32) -> Result<bool> {
    let soa = DnsResourceRecord::new(
        dns_resource_key_new(DNS_CLASS_IN, DNS_TYPE_SOA, name),
        DnsRData::Soa(Soa {
            mname: name.to_owned(),
            rname: format!("root.{name}"),
            serial: 1,
            refresh: 1,
            retry: 1,
            expire: 1,
            minimum: ttl,
        }),
    );
    soa.ttl.set(ttl);

    dns_answer_add(
        a,
        &Rc::new(soa),
        ifindex,
        DnsAnswerFlags::AUTHENTICATED,
        None,
    )
}

/// The flags that all matching records have, `None` if there is none.
pub fn dns_answer_match_key(a: &DnsAnswer, key: &DnsResourceKey) -> Result<Option<DnsAnswerFlags>> {
    let mut flags = None;
    for i in a {
        if dns_resource_key_match_rr(key, &i.rr, None)? {
            flags = Some(flags.unwrap_or(i.flags) & i.flags);
        }
    }
    Ok(flags)
}

pub fn dns_answer_contains_nsec_or_nsec3(a: &DnsAnswer) -> bool {
    a.iter()
        .any(|i| matches!(i.rr.key.type_, DNS_TYPE_NSEC | DNS_TYPE_NSEC3))
}

pub fn dns_answer_contains_zone_nsec3(a: &DnsAnswer, zone: &str) -> Result<bool> {
    for i in a {
        if i.rr.key.type_ != DNS_TYPE_NSEC3 {
            continue;
        }
        let mut p = i.rr.key.name();
        if dns_name_parent(&mut p)? && dns_name_equal(p, zone)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn dns_answer_contains(a: &DnsAnswer, rr: &DnsResourceRecord) -> bool {
    a.iter()
        .any(|i| dns_resource_record_equal(&i.rr, rr) != Ok(false))
}

/// The SOA record of the smallest zone the key is in.
pub fn dns_answer_find_soa(
    a: &DnsAnswer,
    key: &DnsResourceKey,
) -> Result<Option<(Rc<DnsResourceRecord>, DnsAnswerFlags)>> {
    // No SOA record is the SOA of another one.
    if key.type_ == DNS_TYPE_SOA {
        return Ok(None);
    }

    let mut soa: Option<&DnsAnswerItem> = None;
    for i in a {
        if !dns_resource_key_match_soa(key, &i.rr.key)? {
            continue;
        }
        if let Some(soa) = soa
            && dns_name_endswith(i.rr.key.name(), soa.rr.key.name())?
        {
            continue;
        }
        soa = Some(i);
    }
    Ok(soa.map(|i| (i.rr.clone(), i.flags)))
}

pub fn dns_answer_find_cname_or_dname(
    a: &DnsAnswer,
    key: &DnsResourceKey,
) -> Result<Option<(Rc<DnsResourceRecord>, DnsAnswerFlags)>> {
    if !dns_type_may_redirect(key.type_) {
        return Ok(None);
    }
    for i in a {
        if dns_resource_key_match_cname_or_dname(key, &i.rr.key, None)? {
            return Ok(Some((i.rr.clone(), i.flags)));
        }
    }
    Ok(None)
}

pub fn dns_answer_merge(a: &DnsAnswer, b: &DnsAnswer) -> Result<DnsAnswer> {
    if a.is_same(b) || b.is_empty() && !a.is_empty() {
        return Ok(a.clone());
    }
    if a.is_empty() {
        return Ok(b.clone());
    }

    let mut k = dns_answer_new(a.len() + b.len());
    for i in a.iter().chain(b) {
        dns_answer_add(&mut k, &i.rr, i.ifindex, i.flags, i.rrsig.as_ref())?;
    }
    Ok(k)
}

pub fn dns_answer_extend(a: &mut DnsAnswer, b: &DnsAnswer) -> Result {
    *a = dns_answer_merge(a, b)?;
    Ok(())
}

/// Moves link local addresses to the front, or to the end. RFC 4795, section 2.6 suggests to look at the address of the
/// sender for that.
pub fn dns_answer_order_by_scope(a: &mut DnsAnswer, prefer_link_local: bool) {
    if a.len() > 1 {
        a.items_mut().sort_by_cached_key(|i| {
            dns_resource_record_is_link_local_address(&i.rr) != prefer_link_local
        });
    }
}

/// `dns_answer_reserve()` and `dns_answer_reserve_or_clone()`. There is no need to call it, it only saves time.
pub fn dns_answer_reserve(a: &mut DnsAnswer, n_free: usize) {
    if n_free > 0 {
        a.items_mut().reserve(n_free.min(ITEMS_MAX));
    }
}

/// Whether there was one.
pub fn dns_answer_remove_by_key(a: &mut DnsAnswer, key: &DnsResourceKey) -> Result<bool> {
    remove(a, |rr| dns_resource_key_equal(&rr.key, key))
}

pub fn dns_answer_remove_by_rr(a: &mut DnsAnswer, rr: &DnsResourceRecord) -> Result<bool> {
    remove(a, |i| dns_resource_record_equal(i, rr))
}

fn remove(a: &mut DnsAnswer, matches: impl Fn(&DnsResourceRecord) -> Result<bool>) -> Result<bool> {
    let mut keep = Vec::with_capacity(a.len());
    for i in &*a {
        keep.push(!matches(&i.rr)?);
    }
    if keep.iter().all(|k| *k) {
        return Ok(false);
    }

    let mut keep = keep.into_iter();
    a.items_mut().retain(|_| keep.next() == Some(true));
    a.null_if_empty();
    Ok(true)
}

/// Removes what has a key that is in `b`.
pub fn dns_answer_remove_by_answer_keys(a: &mut DnsAnswer, b: &DnsAnswer) -> Result {
    let mut prev: Option<&DnsResourceKey> = None;
    for i in b {
        // Only an optimization, since records with the same key usually follow each other.
        if prev.is_some_and(|prev| dns_resource_key_equal(&i.rr.key, prev) != Ok(false)) {
            continue;
        }
        dns_answer_remove_by_key(a, &i.rr.key)?;
        if a.is_null() {
            break;
        }
        prev = Some(&i.rr.key);
    }
    Ok(())
}

pub fn dns_answer_copy_by_key(
    a: &mut DnsAnswer,
    source: &DnsAnswer,
    key: &DnsResourceKey,
    or_flags: DnsAnswerFlags,
    rrsig: Option<&Rc<DnsResourceRecord>>,
) -> Result {
    for i in source {
        if dns_resource_key_equal(&i.rr.key, key)? {
            let rrsig = rrsig.or(i.rrsig.as_ref());
            dns_answer_add(a, &i.rr, i.ifindex, i.flags | or_flags, rrsig)?;
        }
    }
    Ok(())
}

pub fn dns_answer_move_by_key(
    to: &mut DnsAnswer,
    from: &mut DnsAnswer,
    key: &DnsResourceKey,
    or_flags: DnsAnswerFlags,
    rrsig: Option<&Rc<DnsResourceRecord>>,
) -> Result<bool> {
    dns_answer_copy_by_key(to, from, key, or_flags, rrsig)?;
    dns_answer_remove_by_key(from, key)
}

/// Whether there is a DNAME that the CNAME was made from.
pub fn dns_answer_has_dname_for_cname(a: &DnsAnswer, cname: &DnsResourceRecord) -> Result<bool> {
    if cname.key.type_ != DNS_TYPE_CNAME {
        return Ok(false);
    }
    let target = cname.ptr().unwrap_or_default();

    for i in a {
        if i.rr.key.type_ != DNS_TYPE_DNAME || i.rr.key.class != cname.key.class {
            continue;
        }
        let Some(n) = dns_name_change_suffix(target, i.rr.ptr(), Some(i.rr.key.name()))? else {
            continue;
        };
        if dns_name_equal(&n, cname.key.name())? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn dns_answer_size(a: &DnsAnswer) -> usize {
    a.len()
}

pub fn dns_answer_isempty(a: &DnsAnswer) -> bool {
    a.is_empty()
}

/// For debugging.
pub fn dns_answer_dump(a: &DnsAnswer, f: &mut impl Write) -> std::io::Result<()> {
    const FLAGS: [(DnsAnswerFlags, &str); 8] = [
        (DnsAnswerFlags::AUTHENTICATED, "authenticated"),
        (DnsAnswerFlags::CACHEABLE, "cacheable"),
        (DnsAnswerFlags::SHARED_OWNER, "shared-owner"),
        (DnsAnswerFlags::CACHE_FLUSH, "cache-flush"),
        (DnsAnswerFlags::GOODBYE, "goodbye"),
        (DnsAnswerFlags::SECTION_ANSWER, "section-answer"),
        (DnsAnswerFlags::SECTION_AUTHORITY, "section-authority"),
        (DnsAnswerFlags::SECTION_ADDITIONAL, "section-additional"),
    ];

    for i in a {
        write!(f, "\t{}\t; ttl={}", i.rr, i.rr.ttl.get())?;
        if i.ifindex != 0 {
            write!(f, " ifindex={}", i.ifindex)?;
        }
        if i.rrsig.is_some() {
            write!(f, " rrsig")?;
        }
        for (_, name) in FLAGS.iter().filter(|(flag, _)| i.flags.contains(*flag)) {
            write!(f, " {name}")?;
        }
        writeln!(f)?;
    }
    Ok(())
}

pub fn dns_answer_randomize(a: &mut DnsAnswer) {
    let n = a.len();
    if n <= 1 {
        return;
    }
    let items = a.items_mut();
    for i in 0..n {
        items.swap_indices(i, random_u64_range(n as u64) as usize);
    }
}

/// `u32::MAX` for an empty one.
pub fn dns_answer_min_ttl(a: &DnsAnswer) -> u32 {
    a.iter()
        // What OPT has there is not a lifetime.
        .filter(|i| !dns_type_is_pseudo(i.rr.key.type_) && !dns_class_is_pseudo(i.rr.key.class))
        .map(|i| i.rr.ttl.get())
        .min()
        .unwrap_or(u32::MAX)
}

pub fn dns_answer_to_json(a: &DnsAnswer) -> Result<Value> {
    a.iter()
        .map(|i| {
            let wire_format = dns_resource_record_to_wire_format(&i.rr, false)?;
            Ok(Builder::new()
                .pair("rr", dns_resource_record_to_json(&i.rr))
                .base64("raw", &wire_format.data)
                .build())
        })
        .collect()
}

#[cfg(test)]
#[path = "tests/dns_answer.rs"]
mod tests;
