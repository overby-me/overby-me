//! `/etc/hosts`

use std::fs::File;
use std::io::{BufRead, BufReader};

use nix::sys::stat::{fstat, stat};
use sd_basic::errno::errno_of;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fileio::{LONG_LINE_MAX, read_line};
use sd_basic::hostname_util::is_localhost;
use sd_basic::in_addr_util::{in_addr_is_localhost, in_addr_is_null};
use sd_basic::socket_netlink::in_addr_ifindex_from_string_auto;
use sd_basic::stat_util::stat_inode_unmodified;
use sd_basic::string_util::strstrip;
use sd_dns::dns_answer::{DnsAnswerFlags, dns_answer_add, dns_answer_reserve};
use sd_dns::dns_domain::{dns_name_address, dns_name_equal, dns_name_is_valid_ldh};
use sd_dns::dns_question::dns_question_first_name;
use sd_dns::dns_rr::{
    DnsRData, dns_resource_record_new, dns_resource_record_new_address,
    dns_resource_record_new_full,
};
use sd_dns::dns_type::*;

use crate::prelude::*;

/// Recheck `/etc/hosts` at most once every 2s.
const ETC_HOSTS_RECHECK_USEC: Usec = 2 * USEC_PER_SEC;

#[derive(Default)]
pub struct EtcHosts {
    pub by_address: IndexMap<IpAddr, EtcHostsItemByAddress>,
    pub by_name: IndexMap<DnsName, EtcHostsItemByName>,
    /// Names with the address 0.0.0.0 or ::, which are not to be found.
    pub no_address: IndexSet<DnsName>,
}

#[derive(Default)]
pub struct EtcHostsItemByAddress {
    pub names: IndexSet<DnsName>,
    /// The first one that is listed.
    pub canonical_name: Option<String>,
}

#[derive(Default)]
pub struct EtcHostsItemByName {
    pub name: String,
    pub addresses: IndexSet<IpAddr>,
}

pub fn etc_hosts_clear(hosts: &mut EtcHosts) {
    *hosts = EtcHosts::default();
}

/// `etc_hosts_last` stays, or the file would be read over and over again if there is none.
pub fn manager_etc_hosts_flush(m: &mut Manager) {
    etc_hosts_clear(&mut m.etc_hosts);
    m.etc_hosts_stat = None;
}

fn parse_line(hosts: &mut EtcHosts, nr: u32, line: &str) -> Result {
    let mut line = Some(line);
    let address_str = extract_first_word(&mut line, None, ExtractFlags::RELAX)
        .and_then(|word| word.ok_or(Errno::EINVAL))
        .map_err(|r| log_error_errno!(r, "/etc/hosts:{nr}: failed to extract address"))?;

    let address = match in_addr_ifindex_from_string_auto(&address_str) {
        Ok((address, _)) => address,
        Err(r) => {
            log_warning_errno!(
                r,
                "/etc/hosts:{nr}: address '{address_str}' is invalid, ignoring"
            );
            return Ok(());
        }
    };

    let has_address = !in_addr_is_null(address);
    if has_address {
        hosts.by_address.entry(address).or_default();
    }

    let mut found = false;
    while let Some(name) = extract_first_word(&mut line, None, ExtractFlags::RELAX)
        .map_err(|r| log_error_errno!(r, "/etc/hosts:{nr}: couldn't extract hostname"))?
    {
        if !dns_name_is_valid_ldh(&name) {
            log_warning!("/etc/hosts:{nr}: hostname \"{name}\" is not valid, ignoring.");
            continue;
        }

        found = true;

        if !has_address {
            hosts.no_address.insert(DnsName(name));
            continue;
        }

        hosts
            .by_name
            .entry(DnsName::from(name.as_str()))
            .or_insert_with(|| EtcHostsItemByName {
                name: name.clone(),
                addresses: IndexSet::new(),
            })
            .addresses
            .insert(address);

        let item = &mut hosts.by_address[&address];
        if item.names.insert(DnsName::from(name.as_str())) {
            item.canonical_name.get_or_insert(name);
        }
    }

    if !found {
        log_warning!("/etc/hosts:{nr}: line is missing any valid hostnames");
    }

    Ok(())
}

/// Removes the entries of the loopback addresses if localhost and its aliases are all they have, and these names have no other
/// addresses. That is just what we would make up anyway.
fn strip_localhost(hosts: &mut EtcHosts) {
    for local_in_addr in [
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ] {
        let Some(item) = hosts.by_address.get(&local_in_addr) else {
            continue;
        };

        if !item.names.iter().all(|name| is_localhost(name)) {
            continue;
        }

        // A name that is missing was removed with the other address.
        let all_local_address = item
            .names
            .iter()
            .map_while(|name| hosts.by_name.get(name))
            .all(|n| n.addresses.iter().all(|a| in_addr_is_localhost(*a)));
        if !all_local_address {
            continue;
        }

        if let Some(item) = hosts.by_address.swap_remove(&local_in_addr) {
            for name in &item.names {
                hosts.by_name.swap_remove(name);
            }
        }
    }
}

pub fn etc_hosts_parse(hosts: &mut EtcHosts, f: &mut dyn BufRead) -> Result {
    let mut t = EtcHosts::default();
    let mut nr = 0;

    while let Some(line) =
        read_line(f, LONG_LINE_MAX).map_err(|r| log_error_errno!(r, "Failed to read /etc/hosts"))?
    {
        nr += 1;

        let line = line.split_once('#').map_or(&*line, |(before, _)| before);
        let l = strstrip(line);
        if l.is_empty() {
            continue;
        }

        parse_line(&mut t, nr, l)?;
    }

    strip_localhost(&mut t);

    *hosts = t;
    Ok(())
}

fn manager_etc_hosts_read(m: &mut Manager) -> Result {
    let ts = m.now(CLOCK_BOOTTIME);

    // See if we checked /etc/hosts recently already.
    if m.etc_hosts_last != USEC_INFINITY && m.etc_hosts_last + ETC_HOSTS_RECHECK_USEC > ts {
        return Ok(());
    }

    m.etc_hosts_last = ts;

    if let Some(old) = &m.etc_hosts_stat {
        match stat("/etc/hosts") {
            Ok(st) if stat_inode_unmodified(old, &st) => return Ok(()),
            Ok(_) => (),
            Err(Errno::ENOENT) => {
                manager_etc_hosts_flush(m);
                return Ok(());
            }
            Err(r) => return Err(log_error_errno!(r, "Failed to stat /etc/hosts")),
        }
    }

    let f = match File::open("/etc/hosts") {
        Ok(f) => f,
        Err(e) if errno_of(&e) == Errno::ENOENT => {
            manager_etc_hosts_flush(m);
            return Ok(());
        }
        Err(e) => return Err(log_error_errno!(errno_of(&e), "Failed to open /etc/hosts")),
    };

    // Take the timestamp at the beginning of processing, so that any changes made later are read on the next invocation.
    let st = fstat(&f).map_err(|r| log_error_errno!(r, "Failed to fstat() /etc/hosts"))?;

    etc_hosts_parse(&mut m.etc_hosts, &mut BufReader::new(f))?;

    m.etc_hosts_stat = Some(st);
    m.etc_hosts_last = ts;
    Ok(())
}

fn answer_add_ptr(answer: &mut DnsAnswer, key: &Rc<DnsResourceKey>, name: &str) -> Result<bool> {
    let rr = dns_resource_record_new(key, DnsRData::Ptr(name.into()));
    dns_answer_add(answer, &rr, 0, DnsAnswerFlags::AUTHENTICATED, None)
}

fn answer_add_cname(answer: &mut DnsAnswer, name: &str, cname: &str) -> Result<bool> {
    let rr = dns_resource_record_new_full(
        DNS_CLASS_IN,
        DNS_TYPE_CNAME,
        name,
        DnsRData::Ptr(cname.into()),
    );
    dns_answer_add(answer, &rr, 0, DnsAnswerFlags::AUTHENTICATED, None)
}

fn answer_add_addr(answer: &mut DnsAnswer, name: &str, a: IpAddr) -> Result<bool> {
    let rr = dns_resource_record_new_address(a, name);
    dns_answer_add(answer, &rr, 0, DnsAnswerFlags::AUTHENTICATED, None)
}

fn etc_hosts_lookup_by_address(
    hosts: &EtcHosts,
    q: &DnsQuestion,
    name: &str,
    address: IpAddr,
) -> Result<Option<DnsAnswer>> {
    let Some(item) = hosts.by_address.get(&address) else {
        return Ok(None);
    };

    // The address is there, which is a success. But data is only returned to who asks for PTR.
    let mut found_ptr = None;
    for t in q.keys() {
        if matches!(t.type_, DNS_TYPE_PTR | DNS_TYPE_ANY)
            && matches!(t.class, DNS_CLASS_IN | DNS_CLASS_ANY)
            && dns_name_equal(t.name(), name)?
        {
            found_ptr = Some(t);
            break;
        }
    }

    let mut answer = DnsAnswer::default();
    if let Some(found_ptr) = found_ptr {
        dns_answer_reserve(&mut answer, item.names.len());

        // It is the first of the names, too.
        for n in &item.names {
            answer_add_ptr(&mut answer, found_ptr, n)?;
        }
    }

    Ok(Some(answer))
}

fn etc_hosts_lookup_by_name(
    hosts: &EtcHosts,
    q: &DnsQuestion,
    name: &str,
) -> Result<Option<DnsAnswer>> {
    let item = hosts.by_name.get(&DnsName::from(name));
    if item.is_none() && !hosts.no_address.contains(&DnsName::from(name)) {
        return Ok(None);
    }

    // Determine whether we are looking for A and/or AAAA RRs.
    let (mut question_for_a, mut question_for_aaaa) = (false, false);
    for t in q.keys() {
        if !matches!(t.type_, DNS_TYPE_A | DNS_TYPE_AAAA | DNS_TYPE_ANY)
            || !matches!(t.class, DNS_CLASS_IN | DNS_CLASS_ANY)
            || !dns_name_equal(t.name(), name)?
        {
            continue;
        }

        question_for_a |= matches!(t.type_, DNS_TYPE_A | DNS_TYPE_ANY);
        question_for_aaaa |= matches!(t.type_, DNS_TYPE_AAAA | DNS_TYPE_ANY);
    }

    let mut answer = DnsAnswer::default();
    if let Some(item) = item {
        dns_answer_reserve(&mut answer, item.addresses.len());

        for a in &item.addresses {
            if (a.is_ipv4() && !question_for_a) || (a.is_ipv6() && !question_for_aaaa) {
                continue;
            }

            let canonical_name = hosts
                .by_address
                .get(a)
                .and_then(|i| i.canonical_name.as_deref())
                .unwrap_or(&item.name);

            if item.name != canonical_name {
                answer_add_cname(&mut answer, &item.name, canonical_name)?;
            }

            answer_add_addr(&mut answer, canonical_name, *a)?;
        }
    }

    // We consider ourselves authoritative for the whole name, all RR types, not just A/AAAA.
    Ok(Some(answer))
}

/// `None` if the question is not answered there. An answer can be empty.
pub fn manager_etc_hosts_lookup(m: &mut Manager, q: &DnsQuestion) -> Result<Option<DnsAnswer>> {
    if !m.read_etc_hosts {
        return Ok(None);
    }

    let _ = manager_etc_hosts_read(m);

    let Some(name) = dns_question_first_name(q) else {
        return Ok(None);
    };

    match dns_name_address(name) {
        Ok(Some(address)) => etc_hosts_lookup_by_address(&m.etc_hosts, q, name, address),
        _ => etc_hosts_lookup_by_name(&m.etc_hosts, q, name),
    }
}

#[cfg(test)]
#[path = "tests/etc_hosts.rs"]
mod tests;
