//! Domains that are tried as suffixes of short names, and that names are routed by.

use sd_dns::dns_domain::{DnsLabelFlags, dns_name_equal, dns_name_normalize};
use sd_varlink::json::{Builder, Value};

use crate::dns_delegate::DELEGATE_SEARCH_DOMAINS_MAX;
use crate::link::LINK_SEARCH_DOMAINS_MAX;
use crate::manager::MANAGER_SEARCH_DOMAINS_MAX;
use crate::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DnsSearchDomainType {
    System,
    Link,
    Delegate,
}

pub struct DnsSearchDomain {
    pub type_: DnsSearchDomainType,
    pub link: Option<Rc<Link>>,
    pub delegate: Option<Rc<DnsDelegate>>,

    pub name: String,

    pub marked: Cell<bool>,
    pub route_only: Cell<bool>,

    /// It is in one of the lists.
    pub linked: Cell<bool>,
}

/// The list of its owner.
fn siblings<'a>(m: &'a Manager, d: &'a DnsSearchDomain) -> &'a List<DnsSearchDomain> {
    match (&d.link, &d.delegate) {
        (Some(l), _) => &l.search_domains,
        (_, Some(delegate)) => &delegate.search_domains,
        _ => &m.search_domains,
    }
}

pub fn dns_search_domain_new(
    m: &mut Manager,
    type_: DnsSearchDomainType,
    link: Option<&Rc<Link>>,
    delegate: Option<&Rc<DnsDelegate>>,
    name: &str,
) -> Result<Rc<DnsSearchDomain>> {
    debug_assert_eq!(
        type_ == DnsSearchDomainType::Link,
        link.is_some(),
        "only a domain of a link has one"
    );
    debug_assert_eq!(
        type_ == DnsSearchDomainType::Delegate,
        delegate.is_some(),
        "only a domain of a delegate has one"
    );

    let normalized = dns_name_normalize(name, DnsLabelFlags::empty())?;
    let max = match type_ {
        DnsSearchDomainType::Link => LINK_SEARCH_DOMAINS_MAX,
        DnsSearchDomainType::Delegate => DELEGATE_SEARCH_DOMAINS_MAX,
        DnsSearchDomainType::System => MANAGER_SEARCH_DOMAINS_MAX,
    };

    let d = Rc::new(DnsSearchDomain {
        type_,
        link: link.cloned(),
        delegate: delegate.cloned(),
        name: normalized,
        marked: Cell::new(false),
        route_only: Cell::new(false),
        linked: Cell::new(false),
    });
    let list = siblings(m, &d);
    if list.len() >= max {
        return Err(Errno::E2BIG);
    }
    list.append(&d);
    d.linked.set(true);
    Ok(d)
}

/// Somebody may still have it, for example a query.
pub fn dns_search_domain_unlink(m: &mut Manager, d: &Rc<DnsSearchDomain>) {
    if !d.linked.get() {
        return;
    }
    siblings(m, d).remove(d);
    d.linked.set(false);
}

/// The last ones that were seen are at the end, in the order in which they were seen.
pub fn dns_search_domain_move_back_and_unmark(m: &mut Manager, d: &Rc<DnsSearchDomain>) {
    if !d.marked.replace(false) || !d.linked.get() {
        return;
    }
    let list = siblings(m, d);
    list.remove(d);
    list.append(d);
}

/// The functions that go through a list of domains take [`List::to_vec`] of it.
pub fn dns_search_domain_unlink_all(m: &mut Manager, domains: Vec<Rc<DnsSearchDomain>>) {
    for d in domains {
        dns_search_domain_unlink(m, &d);
    }
}

pub fn dns_search_domain_unlink_marked(m: &mut Manager, domains: Vec<Rc<DnsSearchDomain>>) -> bool {
    let mut changed = false;
    for d in domains {
        if d.marked.get() {
            dns_search_domain_unlink(m, &d);
            changed = true;
        }
    }
    changed
}

pub fn dns_search_domain_mark_all(domains: &List<DnsSearchDomain>) {
    for d in domains.to_vec() {
        d.marked.set(true);
    }
}

pub fn dns_search_domain_find(
    domains: &List<DnsSearchDomain>,
    name: &str,
) -> Result<Option<Rc<DnsSearchDomain>>> {
    for d in domains.to_vec() {
        if dns_name_equal(name, &d.name)? {
            return Ok(Some(d));
        }
    }
    Ok(None)
}

pub fn dns_search_domain_dump_to_json(domain: &DnsSearchDomain) -> Result<Value> {
    let ifindex = domain.link.as_ref().map_or(0, |l| l.ifindex);
    Ok(Builder::new()
        .string("name", domain.name.as_str())
        .boolean("routeOnly", domain.route_only.get())
        .pair_condition(ifindex > 0, "ifindex", ifindex)
        .build())
}

#[cfg(test)]
#[path = "tests/dns_search_domain.rs"]
mod tests;
