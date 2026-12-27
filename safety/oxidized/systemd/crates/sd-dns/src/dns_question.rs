//! `src/shared/dns-question.c`: a list of keys.

use std::io::Write;
use std::net::IpAddr;
use std::rc::Rc;

use sd_basic::socket_address::socket_ipv6_is_enabled;
use sd_basic::{Errno, Result};
use sd_varlink::dispatch_table;
use sd_varlink::json::{
    self, DispatchField, DispatchFlags, MANDATORY, Value, VariantType, json_log,
};

use crate::dns_domain::{
    dns_name_apply_idna, dns_name_change_suffix, dns_name_equal, dns_name_reverse, dns_service_join,
};
use crate::dns_rr::*;
use crate::dns_type::*;

pub const DNS_QUESTION_ITEMS_MAX: usize = 128;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct DnsQuestionFlags: u32 {
        /// Of mDNS: a reply by unicast is fine.
        const WANTS_UNICAST_REPLY = 1 << 0;
    }
}

#[derive(Clone, Debug)]
pub struct DnsQuestionItem {
    pub key: Rc<DnsResourceKey>,
    pub flags: DnsQuestionFlags,
}

/// Cheap to clone, and copied when a clone is changed. The default is C's NULL as well as an empty question.
///
/// It has room for as many keys as [`dns_question_new`] was told, and none by default.
#[derive(Clone, Debug, Default)]
pub struct DnsQuestion {
    #[expect(clippy::rc_buffer, reason = "it grows in place, by Rc::make_mut()")]
    items: Rc<Vec<DnsQuestionItem>>,
    n_allocated: usize,
}

impl DnsQuestion {
    /// `DNS_QUESTION_FOREACH()`
    pub fn keys(&self) -> impl ExactSizeIterator<Item = &Rc<DnsResourceKey>> + '_ {
        self.items.iter().map(|i| &i.key)
    }

    /// `DNS_QUESTION_FOREACH_ITEM()`
    pub fn iter(&self) -> std::slice::Iter<'_, DnsQuestionItem> {
        self.items.iter()
    }

    /// `dns_question_size()`
    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// `a == b` of pointers in C.
    pub fn is_same(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.items, &other.items)
    }
}

impl<'a> IntoIterator for &'a DnsQuestion {
    type Item = &'a DnsQuestionItem;
    type IntoIter = std::slice::Iter<'a, DnsQuestionItem>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

pub fn dns_question_new(n: usize) -> DnsQuestion {
    DnsQuestion {
        items: Rc::default(),
        n_allocated: n.min(u16::MAX.into()),
    }
}

/// Questions for the A and AAAA records of a name. `AF_UNSPEC` is for both, or for the first only if there is no IPv6.
/// With `convert_idna` it fails with `EALREADY` if that makes no difference.
pub fn dns_question_new_address(
    family: i32,
    name: &str,
    convert_idna: bool,
) -> Result<DnsQuestion> {
    let family = match family {
        libc::AF_UNSPEC if !socket_ipv6_is_enabled() => libc::AF_INET,
        libc::AF_INET | libc::AF_INET6 | libc::AF_UNSPEC => family,
        _ => return Err(Errno::EAFNOSUPPORT),
    };
    let converted;
    let mut name = name;
    if convert_idna {
        converted = dns_name_apply_idna(name)?
            .filter(|c| c != name)
            .ok_or(Errno::EALREADY)?;
        name = &converted;
    }

    let mut q = dns_question_new(2);
    if family != libc::AF_INET6 {
        add(&mut q, DNS_TYPE_A, name)?;
    }
    if family != libc::AF_INET {
        add(&mut q, DNS_TYPE_AAAA, name)?;
    }
    Ok(q)
}

fn add(q: &mut DnsQuestion, type_: u16, name: &str) -> Result {
    let key = dns_resource_key_new(DNS_CLASS_IN, type_, name);
    dns_question_add(q, &key, DnsQuestionFlags::empty())
}

pub fn dns_question_new_reverse(a: IpAddr) -> Result<DnsQuestion> {
    let mut q = dns_question_new(1);
    add(&mut q, DNS_TYPE_PTR, &dns_name_reverse(a))?;
    Ok(q)
}

/// The name of a service, with the domain converted if `convert_idna`.
fn join_service(
    service: Option<&str>,
    type_: &str,
    domain: &str,
    convert_idna: bool,
) -> Result<String> {
    let converted = if convert_idna {
        dns_name_apply_idna(domain)?
    } else {
        None
    };
    dns_service_join(service, type_, converted.as_deref().unwrap_or(domain))
}

/// The domain alone is a full name with everything in it, which has to be converted already. With a type it is converted if
/// `convert_idna` says so. The service needs a type, and is never converted.
pub fn dns_question_new_service(
    service: Option<&str>,
    type_: Option<&str>,
    domain: Option<&str>,
    with_txt: bool,
    convert_idna: bool,
) -> Result<DnsQuestion> {
    let domain = domain.ok_or(Errno::EINVAL)?;
    let name = match type_ {
        Some(type_) => join_service(service, type_, domain, convert_idna)?,
        None if service.is_some() => return Err(Errno::EINVAL),
        None => domain.to_owned(),
    };

    let mut q = dns_question_new(2);
    add(&mut q, DNS_TYPE_SRV, &name)?;
    if with_txt {
        add(&mut q, DNS_TYPE_TXT, &name)?;
    }
    Ok(q)
}

pub fn dns_question_new_service_pointer(
    type_: Option<&str>,
    domain: Option<&str>,
    convert_idna: bool,
) -> Result<DnsQuestion> {
    let domain = domain.ok_or(Errno::EINVAL)?;
    let name = match type_ {
        Some(type_) => join_service(None, type_, domain, convert_idna)?,
        None => domain.to_owned(),
    };
    let mut q = dns_question_new(1);
    add(&mut q, DNS_TYPE_PTR, &name)?;
    Ok(q)
}

/// Without looking for duplicates. `ENOSPC` if there is no room, see [`DnsQuestion`].
pub fn dns_question_add_raw(
    q: &mut DnsQuestion,
    key: &Rc<DnsResourceKey>,
    flags: DnsQuestionFlags,
) -> Result {
    if q.len() >= q.n_allocated {
        return Err(Errno::ENOSPC);
    }
    Rc::make_mut(&mut q.items).push(DnsQuestionItem {
        key: key.clone(),
        flags,
    });
    Ok(())
}

/// Unless it is there already. `ENOSPC` if there is no room, see [`DnsQuestion`].
pub fn dns_question_add(
    q: &mut DnsQuestion,
    key: &Rc<DnsResourceKey>,
    flags: DnsQuestionFlags,
) -> Result {
    for item in &*q {
        if dns_resource_key_equal(&item.key, key)? && item.flags == flags {
            return Ok(());
        }
    }
    dns_question_add_raw(q, key, flags)
}

pub fn dns_question_matches_rr(
    q: &DnsQuestion,
    rr: &DnsResourceRecord,
    search_domain: Option<&str>,
) -> Result<bool> {
    any(q, |item| {
        dns_resource_key_match_rr(&item.key, rr, search_domain)
    })
}

/// Until the first that matches or fails.
fn any(q: &DnsQuestion, matches: impl Fn(&DnsQuestionItem) -> Result<bool>) -> Result<bool> {
    q.iter()
        .map(matches)
        .find(|r| *r != Ok(false))
        .unwrap_or(Ok(false))
}

pub fn dns_question_matches_cname_or_dname(
    q: &DnsQuestion,
    rr: &DnsResourceRecord,
    search_domain: Option<&str>,
) -> Result<bool> {
    if !matches!(rr.key.type_, DNS_TYPE_CNAME | DNS_TYPE_DNAME) {
        return Ok(false);
    }
    for key in q.keys() {
        if !dns_type_may_redirect(key.type_) {
            return Ok(false);
        }
        if dns_resource_key_match_cname_or_dname(key, &rr.key, search_domain)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether all keys have the same name, and types that can be asked for.
pub fn dns_question_is_valid_for_query(q: &DnsQuestion) -> Result<bool> {
    let Some(name) = dns_question_first_name(q) else {
        return Ok(false);
    };
    for (i, key) in q.keys().enumerate() {
        if (i > 0 && !dns_name_equal(key.name(), name)?) || !dns_type_is_valid_query(key.type_) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn dns_question_contains_key(q: &DnsQuestion, k: &DnsResourceKey) -> Result<bool> {
    any(q, |item| dns_resource_key_equal(&item.key, k))
}

/// Whether both have the same keys, in any order.
pub fn dns_question_is_equal(a: &DnsQuestion, b: &DnsQuestion) -> Result<bool> {
    if a.is_same(b) {
        return Ok(true);
    }
    for (these, others) in [(a, b), (b, a)] {
        for i in these {
            let contained = any(others, |item| {
                Ok(item.flags == i.flags && dns_resource_key_equal(&item.key, &i.key)?)
            })?;
            if !contained {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// The question for the target of a CNAME or DNAME, `None` if that is no different.
pub fn dns_question_cname_redirect(
    q: &DnsQuestion,
    cname: &DnsResourceRecord,
) -> Result<Option<DnsQuestion>> {
    let target = cname.ptr().ok_or(Errno::EINVAL)?;
    let is_other = any(q, |item| {
        let name = item.key.name();
        if cname.key.type_ == DNS_TYPE_CNAME {
            return Ok(!dns_name_equal(name, target)?);
        }
        match dns_name_change_suffix(name, Some(cname.key.name()), Some(target))? {
            Some(destination) => Ok(!dns_name_equal(name, &destination)?),
            None => Ok(false),
        }
    })?;
    if !is_other {
        return Ok(None);
    }

    let mut n = dns_question_new(q.len());
    for key in q.keys() {
        let k = dns_resource_key_new_redirect(key, cname)?;
        dns_question_add(&mut n, &k, DnsQuestionFlags::empty())?;
    }
    Ok(Some(n))
}

/// For debugging.
pub fn dns_question_dump(q: &DnsQuestion, f: &mut impl Write) -> std::io::Result<()> {
    q.keys().try_for_each(|k| writeln!(f, "\t{k}"))
}

pub fn dns_question_first_key(q: &DnsQuestion) -> Option<&Rc<DnsResourceKey>> {
    q.keys().next()
}

pub fn dns_question_first_name(q: &DnsQuestion) -> Option<&str> {
    dns_question_first_key(q).map(|k| k.name())
}

pub fn dns_question_size(q: &DnsQuestion) -> usize {
    q.len()
}

pub fn dns_question_isempty(q: &DnsQuestion) -> bool {
    q.is_empty()
}

pub fn dns_question_merge(a: &DnsQuestion, b: &DnsQuestion) -> Result<DnsQuestion> {
    if a.is_same(b) || b.is_empty() {
        return Ok(a.clone());
    }
    if a.is_empty() {
        return Ok(b.clone());
    }
    let mut k = dns_question_new(a.len() + b.len());
    for item in a {
        dns_question_add_raw(&mut k, &item.key, item.flags)?;
    }
    for item in b {
        dns_question_add(&mut k, &item.key, item.flags)?;
    }
    Ok(k)
}

pub fn dns_json_dispatch_question(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    q: &mut DnsQuestion,
) -> Result {
    #[derive(Default)]
    struct Element {
        key: Option<Rc<DnsResourceKey>>,
    }
    const TABLE: &[DispatchField<Element>] = dispatch_table! { Element;
        "key", VariantType::Object, dns_json_dispatch_resource_key, key, MANDATORY;
    };

    let Some(elements) = v.as_array() else {
        json_log(flags, format_args!("JSON field '{name}' is not an array."));
        return Err(Errno::EINVAL);
    };
    if elements.len() > DNS_QUESTION_ITEMS_MAX {
        json_log(flags, format_args!("Too many questions in a single query."));
        return Err(Errno::E2BIG);
    }

    let mut nq = dns_question_new(elements.len());
    for i in elements {
        let mut element = Element::default();
        json::dispatch(i, TABLE, flags, &mut element)?;
        // Without a key if the flags are permissive.
        let key = element.key.ok_or(Errno::ENOMEM)?;
        dns_question_add(&mut nq, &key, DnsQuestionFlags::empty())?;
    }
    *q = nq;
    Ok(())
}

#[cfg(test)]
#[path = "tests/dns_question.rs"]
mod tests;
