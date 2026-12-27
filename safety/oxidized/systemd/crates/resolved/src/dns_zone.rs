//! The records that we answer for in LLMNR and mDNS, after probing that nobody else does.

use std::collections::HashMap;

use sd_dns::dns_answer::{DnsAnswerFlags, dns_answer_add, dns_answer_add_soa, dns_answer_new};
use sd_dns::dns_rr::{
    dns_resource_key_is_dnssd_ptr, dns_resource_key_match_rr, dns_resource_key_new,
    dns_resource_record_equal,
};
use sd_dns::dns_type::{DNS_CLASS_ANY, DNS_TYPE_ANY, dns_class_is_pseudo, dns_type_is_pseudo};
use sd_dns::resolved_def::{SD_RESOLVED_NO_CACHE, SD_RESOLVED_NO_ZONE};

use crate::dns_scope::dns_scope_find_transaction;
use crate::dns_transaction::{dns_transaction_gc, dns_transaction_go, dns_transaction_new};
use crate::dnssd::dnssd_signal_conflict;
use crate::manager::{manager_is_own_hostname, manager_next_hostname};
use crate::prelude::*;

/// RFC 4795 Section 2.8
pub const LLMNR_DEFAULT_TTL: u32 = 30;

/// RFC 6762 Section 10
pub const MDNS_DEFAULT_TTL: u32 = 120;

/// Has interior mutability like [`List`]: clone what is in there instead of holding a borrow across a call.
#[derive(Default)]
pub struct DnsZone {
    /// The items for a key, the latest first.
    pub by_key: RefCell<IndexMap<Rc<DnsResourceKey>, Vec<Rc<DnsZoneItem>>>>,
    pub by_name: RefCell<HashMap<DnsName, Vec<Rc<DnsZoneItem>>>>,
}

impl DnsZone {
    /// The items of a key, the latest first.
    fn items_by_key(&self, key: &DnsResourceKey) -> Vec<Rc<DnsZoneItem>> {
        self.by_key.borrow().get(key).cloned().unwrap_or_default()
    }

    fn items_by_name(&self, name: &str) -> Vec<Rc<DnsZoneItem>> {
        self.by_name
            .borrow()
            .get(&DnsName::from(name))
            .cloned()
            .unwrap_or_default()
    }

    /// The items of every key.
    pub fn items(&self) -> Vec<Vec<Rc<DnsZoneItem>>> {
        self.by_key.borrow().values().cloned().collect()
    }

    /// Whether it is still there. Probing one item can have the consequence that others are removed.
    fn contains(&self, i: &Rc<DnsZoneItem>) -> bool {
        self.by_key
            .borrow()
            .get(&i.rr.key)
            .is_some_and(|items| items.iter().any(|j| Rc::ptr_eq(i, j)))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DnsZoneItemState {
    Probing,
    Established,
    Verifying,
    Withdrawn,
}

pub struct DnsZoneItem {
    pub scope: Rc<DnsScope>,
    pub rr: Rc<DnsResourceRecord>,

    pub state: Cell<DnsZoneItemState>,

    pub block_ready: Cell<u32>,

    pub probing_enabled: Cell<bool>,

    pub probe_transaction: Ptr<DnsTransaction>,
}

impl DnsZoneItem {
    fn is_withdrawn(&self) -> bool {
        self.state.get() == DnsZoneItemState::Withdrawn
    }
}

/// What a zone knows about a key.
pub struct DnsZoneLookup {
    pub answer: DnsAnswer,
    pub soa: DnsAnswer,
    /// All of it is still being probed. Where C passes NULL for this, it wants to know nothing in that case.
    pub tentative: bool,
}

pub fn dns_zone_item_probe_stop(m: &mut Manager, i: &Rc<DnsZoneItem>) {
    let Some(t) = i.probe_transaction.take() else {
        return;
    };

    t.notify_zone_items.remove(i);
    t.notify_zone_items_done.remove(i);
    dns_transaction_gc(m, &t);
}

fn dns_zone_item_remove_and_free(m: &mut Manager, z: &DnsZone, i: &Rc<DnsZoneItem>) {
    let mut by_key = z.by_key.borrow_mut();
    if let Some(items) = by_key.get_mut(&i.rr.key) {
        items.retain(|j| !Rc::ptr_eq(i, j));
        if items.is_empty() {
            by_key.shift_remove(&i.rr.key);
        }
    }
    drop(by_key);

    let name = DnsName::from(i.rr.key.name());
    let mut by_name = z.by_name.borrow_mut();
    if let Some(items) = by_name.get_mut(&name) {
        items.retain(|j| !Rc::ptr_eq(i, j));
        if items.is_empty() {
            by_name.remove(&name);
        }
    }
    drop(by_name);

    dns_zone_item_probe_stop(m, i);
}

pub fn dns_zone_flush(m: &mut Manager, z: &DnsZone) {
    loop {
        let first = z
            .by_key
            .borrow()
            .values()
            .next()
            .and_then(|i| i.first().cloned());
        let Some(i) = first else { break };
        dns_zone_item_remove_and_free(m, z, &i);
    }

    debug_assert!(
        z.by_name.borrow().is_empty(),
        "a record is known by its name, but not by its key"
    );
}

pub fn dns_zone_get(z: &DnsZone, rr: &DnsResourceRecord) -> Option<Rc<DnsZoneItem>> {
    z.items_by_key(&rr.key)
        .into_iter()
        .find(|i| dns_resource_record_equal(&i.rr, rr) == Ok(true))
}

pub fn dns_zone_remove_rr(m: &mut Manager, z: &DnsZone, rr: Option<&Rc<DnsResourceRecord>>) {
    let Some(rr) = rr else { return };

    if let Some(i) = dns_zone_get(z, rr) {
        dns_zone_item_remove_and_free(m, z, &i);
    }
}

pub fn dns_zone_remove_rrs_by_key(m: &mut Manager, z: &DnsZone, key: &DnsResourceKey) -> Result {
    if let Some(found) = dns_zone_lookup(z, key, 0)? {
        for item in &found.answer {
            dns_zone_remove_rr(m, z, Some(&item.rr));
        }
    }

    Ok(())
}

fn dns_zone_link_item(z: &DnsZone, i: &Rc<DnsZoneItem>) {
    z.by_key
        .borrow_mut()
        .entry(i.rr.key.clone())
        .or_default()
        .insert(0, i.clone());
    z.by_name
        .borrow_mut()
        .entry(DnsName::from(i.rr.key.name()))
        .or_default()
        .insert(0, i.clone());
}

fn dns_zone_item_probe_start(m: &mut Manager, i: &Rc<DnsZoneItem>) -> Result {
    if i.probe_transaction.is_some() {
        return Ok(());
    }

    let key = dns_resource_key_new(i.rr.key.class, DNS_TYPE_ANY, i.rr.key.name());
    let flags = SD_RESOLVED_NO_CACHE | SD_RESOLVED_NO_ZONE;
    let t = match dns_scope_find_transaction(&i.scope, &key, flags) {
        Some(t) => t,
        None => dns_transaction_new(m, &i.scope, Some(&key), None, flags)?,
    };

    t.notify_zone_items.insert(i);

    t.probing.set(true);
    i.probe_transaction.set(Some(t.clone()));

    if t.state.get() == DnsTransactionState::Null {
        i.block_ready.set(i.block_ready.get() + 1);
        let r = dns_transaction_go(m, &t);
        i.block_ready.set(i.block_ready.get() - 1);

        if let Err(r) = r {
            dns_zone_item_probe_stop(m, i);
            return Err(r);
        }
    }

    dns_zone_item_notify(m, i);
    Ok(())
}

/// `z` is the zone of `s`.
pub fn dns_zone_put(
    m: &mut Manager,
    z: &DnsZone,
    s: &Rc<DnsScope>,
    rr: &Rc<DnsResourceRecord>,
    probe: bool,
) -> Result {
    if dns_class_is_pseudo(rr.key.class) || dns_type_is_pseudo(rr.key.type_) {
        return Err(Errno::EINVAL);
    }

    if dns_zone_get(z, rr).is_some() {
        return Ok(());
    }

    let i = Rc::new(DnsZoneItem {
        scope: s.clone(),
        rr: rr.clone(),
        state: Cell::new(DnsZoneItemState::Probing),
        block_ready: Cell::new(0),
        probing_enabled: Cell::new(probe),
        probe_transaction: Ptr::default(),
    });

    dns_zone_link_item(z, &i);

    // Another record of that name which is established was probed already, there is no need to do it again.
    let established = !probe
        || z.items_by_name(rr.key.name())
            .iter()
            .any(|j| !Rc::ptr_eq(j, &i) && j.state.get() == DnsZoneItemState::Established);

    if established {
        i.state.set(DnsZoneItemState::Established);
    } else if let Err(r) = dns_zone_item_probe_start(m, &i) {
        dns_zone_item_remove_and_free(m, z, &i);
        return Err(r);
    }

    Ok(())
}

/// RFC 6762, Section 10.2 wants the cache flush bit in announcements and in replies to queries. It must not be set for what
/// enumerates the instances of a service, RFC 6763, Section 4.1.
fn dns_zone_add_authenticated_answer(a: &mut DnsAnswer, i: &DnsZoneItem, ifindex: i32) -> Result {
    let mut flags = DnsAnswerFlags::AUTHENTICATED;
    if i.scope.protocol == DnsProtocol::Mdns && !dns_resource_key_is_dnssd_ptr(&i.rr.key) {
        flags |= DnsAnswerFlags::CACHE_FLUSH;
    }

    dns_answer_add(a, &i.rr, ifindex, flags, None).map(drop)
}

/// `None` if there is nothing under that name. If there is, but not for that key, the answer is empty. The answer will have
/// `ifindex`, which matters for nothing else.
pub fn dns_zone_lookup(
    z: &DnsZone,
    key: &DnsResourceKey,
    ifindex: i32,
) -> Result<Option<DnsZoneLookup>> {
    let mut by_name = z.items_by_name(key.name());
    by_name.retain(|j| !j.is_withdrawn());

    let generic = key.type_ == DNS_TYPE_ANY || key.class == DNS_CLASS_ANY;
    let mut matching = Vec::new();
    if generic {
        for j in &by_name {
            if dns_resource_key_match_rr(key, &j.rr, None)? {
                matching.push(j.clone());
            }
        }
    } else {
        matching = z.items_by_key(key);
        matching.retain(|j| !j.is_withdrawn());
    }

    let need_soa = matching.is_empty() && !by_name.is_empty();
    if matching.is_empty() && !need_soa {
        return Ok(None);
    }

    let relevant = if generic || need_soa {
        &by_name
    } else {
        &matching
    };
    let tentative = relevant
        .iter()
        .all(|j| j.state.get() == DnsZoneItemState::Probing);

    let mut answer = dns_answer_new(matching.len());
    for j in &matching {
        dns_zone_add_authenticated_answer(&mut answer, j, ifindex)?;
    }

    let mut soa = DnsAnswer::default();
    if need_soa {
        dns_answer_add_soa(&mut soa, key.name(), LLMNR_DEFAULT_TTL, ifindex)?;
    }

    Ok(Some(DnsZoneLookup {
        answer,
        soa,
        tentative,
    }))
}

pub fn dns_zone_item_conflict(m: &mut Manager, i: &Rc<DnsZoneItem>) {
    if i.is_withdrawn() {
        return;
    }

    log_info!("Detected conflict on {}", i.rr);

    dns_zone_item_probe_stop(m, i);

    i.state.set(DnsZoneItemState::Withdrawn);

    let _ = dnssd_signal_conflict(m, i.rr.key.name());

    // Maybe change the hostname
    if manager_is_own_hostname(m, i.rr.key.name()) == Ok(true) {
        let _ = manager_next_hostname(m);
    }
}

pub fn dns_zone_item_notify(m: &mut Manager, i: &Rc<DnsZoneItem>) {
    if i.block_ready.get() > 0 {
        return;
    }

    let Some(t) = i.probe_transaction.get() else {
        return;
    };
    if t.state.get().is_live() {
        return;
    }

    if t.state.get() == DnsTransactionState::Success {
        // Somebody answered. If we were not established we just give up. In LLMNR, if we were, whoever has the larger
        // address keeps the name.
        let mut we_lost = false;

        if !matches!(
            i.state.get(),
            DnsZoneItemState::Established | DnsZoneItemState::Verifying
        ) {
            log_debug!("Got a successful probe for not yet established RR, we lost.");
            we_lost = true;
        } else if t.scope.protocol == DnsProtocol::Llmnr {
            we_lost = t.received.get().is_some_and(|p| p.sender < p.destination);
            if we_lost {
                log_debug!(
                    "Got a successful probe reply for an established RR, and we have a lexicographically larger IP address and thus lost."
                );
            }
        }

        if we_lost {
            dns_zone_item_conflict(m, i);
            return;
        }

        log_debug!(
            "Got a successful probe reply, but peer has lexicographically lower IP address and thus lost."
        );
    }

    log_debug!("Record {} successfully probed.", i.rr);

    dns_zone_item_probe_stop(m, i);
    i.state.set(DnsZoneItemState::Established);
}

fn dns_zone_item_verify(m: &mut Manager, i: &Rc<DnsZoneItem>) -> Result {
    if i.state.get() != DnsZoneItemState::Established {
        return Ok(());
    }

    log_debug!("Verifying RR {}", i.rr);

    i.state.set(DnsZoneItemState::Verifying);
    dns_zone_item_probe_start(m, i).inspect_err(|r| {
        log_error_errno!(*r, "Failed to start probing for verifying RR");
        i.state.set(DnsZoneItemState::Established);
    })
}

/// Whether a record that somebody else has is one that we thought was ours only, in which case we verify ours.
pub fn dns_zone_check_conflicts(
    m: &mut Manager,
    zone: &DnsZone,
    rr: &Rc<DnsResourceRecord>,
) -> Result<bool> {
    let items = zone.items_by_name(rr.key.name());
    if items.is_empty() {
        return Ok(false);
    }

    // No conflict if we have the exact same RR
    if dns_zone_get(zone, rr).is_some() {
        return Ok(false);
    }

    // No conflict if it is DNS-SD RR used for service enumeration.
    if dns_resource_key_is_dnssd_ptr(&rr.key) {
        return Ok(false);
    }

    let mut c = false;
    for i in items {
        if !zone.contains(&i) || dns_resource_record_equal(&i.rr, rr) != Ok(false) {
            continue;
        }

        let _ = dns_zone_item_verify(m, &i);
        c = true;
    }

    Ok(c)
}

/// Somebody told us that there may be a conflict.
pub fn dns_zone_verify_conflicts(
    m: &mut Manager,
    zone: &DnsZone,
    key: &DnsResourceKey,
) -> Result<bool> {
    let items = zone.items_by_name(key.name());
    let found = !items.is_empty();
    for i in items {
        if zone.contains(&i) {
            let _ = dns_zone_item_verify(m, &i);
        }
    }

    Ok(found)
}

pub fn dns_zone_verify_all(m: &mut Manager, zone: &DnsZone) {
    for i in zone.items().into_iter().flatten() {
        if zone.contains(&i) {
            let _ = dns_zone_item_verify(m, &i);
        }
    }
}

pub fn dns_zone_dump(zone: &DnsZone, f: &mut dyn std::io::Write) {
    for i in zone.items().into_iter().flatten() {
        let _ = writeln!(f, "\t{}", i.rr);
    }
}

pub fn dns_zone_is_empty(zone: &DnsZone) -> bool {
    zone.by_key.borrow().is_empty()
}

pub fn dns_zone_contains_name(z: &DnsZone, name: &str) -> bool {
    z.items_by_name(name).iter().any(|i| !i.is_withdrawn())
}

#[cfg(test)]
#[path = "tests/dns_zone.rs"]
mod tests;
