//! test-dns-search-domain.c

use super::DnsSearchDomainType::{Link as OfLink, System};
use super::*;
use crate::link::{link_free, link_new};

fn new_system(m: &mut Manager, name: &str) -> Rc<DnsSearchDomain> {
    dns_search_domain_new(m, System, None, None, name).unwrap()
}

fn new_link(m: &mut Manager, l: &Rc<Link>, name: &str) -> Rc<DnsSearchDomain> {
    dns_search_domain_new(m, OfLink, Some(l), None, name).unwrap()
}

/// In the order of all tests here.
fn three_system(m: &mut Manager) -> [Rc<DnsSearchDomain>; 3] {
    ["local", "vpn.example.com", "org"].map(|n| new_system(m, n))
}

#[track_caller]
fn check_domains(list: &List<DnsSearchDomain>, expected: &[&str]) {
    let domains = list.to_vec();
    let names: Vec<&str> = domains.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, expected);
}

#[test]
fn dns_search_domain_new_system() {
    let mut m = Manager::new_for_test();
    let sd = new_system(&mut m, "local");
    assert!(sd.linked.get());
    assert_eq!(sd.name, "local");
}

#[test]
fn dns_search_domain_new_system_limit() {
    let mut m = Manager::new_for_test();
    for i in 0..MANAGER_SEARCH_DOMAINS_MAX {
        new_system(&mut m, "local");
        assert_eq!(m.search_domains.len(), i + 1);
    }
    let r = dns_search_domain_new(&mut m, System, None, None, "local");
    assert_eq!(r.map(drop), Err(Errno::E2BIG));

    let all = m.search_domains.to_vec();
    dns_search_domain_unlink_all(&mut m, all);
    assert_eq!(m.search_domains.len(), 0);
}

#[test]
fn dns_search_domain_new_link() {
    let mut m = Manager::new_for_test();
    let link = link_new(&mut m, 1).unwrap();
    let sd = new_link(&mut m, &link, "local.");
    assert!(sd.linked.get());
    assert_eq!(sd.name, "local");
}

#[test]
fn dns_search_domain_new_link_limit() {
    let mut m = Manager::new_for_test();
    let link = link_new(&mut m, 1).unwrap();
    for i in 0..LINK_SEARCH_DOMAINS_MAX {
        new_link(&mut m, &link, "local");
        assert_eq!(link.search_domains.len(), i + 1);
    }
    let r = dns_search_domain_new(&mut m, OfLink, Some(&link), None, "local");
    assert_eq!(r.map(drop), Err(Errno::E2BIG));
    link_free(&mut m, &link);
}

#[test]
fn dns_search_domain_unlink_system() {
    let mut m = Manager::new_for_test();
    let [_, sd2, _] = three_system(&mut m);
    assert!(sd2.linked.get());
    assert_eq!(m.search_domains.len(), 3);

    dns_search_domain_unlink(&mut m, &sd2);
    assert_eq!(m.search_domains.len(), 2);
    check_domains(&m.search_domains, &["local", "org"]);
}

#[test]
fn dns_search_domain_unlink_link() {
    let mut m = Manager::new_for_test();
    let link = link_new(&mut m, 1).unwrap();
    let [_, sd2, _] = ["local", "vpn.example.com", "org"].map(|n| new_link(&mut m, &link, n));
    assert!(sd2.linked.get());
    assert_eq!(link.search_domains.len(), 3);

    dns_search_domain_unlink(&mut m, &sd2);
    assert_eq!(link.search_domains.len(), 2);
    check_domains(&link.search_domains, &["local", "org"]);
    link_free(&mut m, &link);
}

#[test]
fn mark_all() {
    let mut m = Manager::new_for_test();
    let all = three_system(&mut m);
    assert!(all.iter().all(|d| !d.marked.get()));
    dns_search_domain_mark_all(&m.search_domains);
    assert!(all.iter().all(|d| d.marked.get()));
}

#[test]
fn move_back_and_unmark() {
    let mut m = Manager::new_for_test();
    let [sd1, _, sd3] = three_system(&mut m);

    dns_search_domain_move_back_and_unmark(&mut m, &sd1);
    check_domains(&m.search_domains, &["local", "vpn.example.com", "org"]);

    sd1.marked.set(true);
    dns_search_domain_move_back_and_unmark(&mut m, &sd1);
    check_domains(&m.search_domains, &["vpn.example.com", "org", "local"]);

    sd3.marked.set(true);
    dns_search_domain_move_back_and_unmark(&mut m, &sd3);
    check_domains(&m.search_domains, &["vpn.example.com", "local", "org"]);
}

#[test]
fn unlink_marked() {
    let mut m = Manager::new_for_test();
    let [sd1, sd2, _] = three_system(&mut m);

    let all = m.search_domains.to_vec();
    assert!(!dns_search_domain_unlink_marked(&mut m, all));
    assert_eq!(m.search_domains.len(), 3);
    check_domains(&m.search_domains, &["local", "vpn.example.com", "org"]);

    sd2.marked.set(true);
    let all = m.search_domains.to_vec();
    assert!(dns_search_domain_unlink_marked(&mut m, all));
    assert_eq!(m.search_domains.len(), 2);
    check_domains(&m.search_domains, &["local", "org"]);

    sd1.marked.set(true);
    let all = m.search_domains.to_vec();
    assert!(dns_search_domain_unlink_marked(&mut m, all));
    assert_eq!(m.search_domains.len(), 1);
    check_domains(&m.search_domains, &["org"]);
}

#[test]
fn find() {
    let mut m = Manager::new_for_test();
    let [sd1, sd2, sd3] = three_system(&mut m);
    let find = |name| dns_search_domain_find(&m.search_domains, name).unwrap();
    assert!(Rc::ptr_eq(&find("local").unwrap(), &sd1));
    assert!(Rc::ptr_eq(&find("org").unwrap(), &sd3));
    assert!(Rc::ptr_eq(&find("vpn.example.com").unwrap(), &sd2));
    assert!(find("co.uk").is_none());
}
