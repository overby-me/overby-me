//! Answers that we have without asking anybody: localhost, our own hostname, `_gateway` and the like.

use std::sync::OnceLock;

use sd_basic::env_util::secure_getenv_bool;
use sd_basic::hostname_util::{
    is_dns_proxy_stub_hostname, is_dns_stub_hostname, is_gateway_hostname, is_localhost,
    is_outbound_hostname,
};
use sd_basic::in_addr_util::in_addr_family;
use sd_basic::socket_address::socket_ipv6_is_enabled;
use sd_dns::dns_answer::{DnsAnswerFlags, dns_answer_add, dns_answer_reserve};
use sd_dns::dns_domain::{
    dns_name_address, dns_name_dont_resolve, dns_name_endswith, dns_name_equal, dns_name_is_root,
};
use sd_dns::dns_rr::{
    DnsRData, dns_resource_record_new_address, dns_resource_record_new_full,
    dns_resource_record_new_reverse,
};
use sd_dns::dns_type::*;
use sd_dns::local_addresses::{LocalAddress, local_addresses, local_gateways, local_outbounds};
use sd_dns::resolve_util::{INADDR_DNS_PROXY_STUB, INADDR_DNS_STUB, INADDR_LOCALADDRESS};
use sd_dns::resolved_def::*;
use sd_netlink::Netlink;

use crate::manager::{LOOPBACK_IFINDEX, manager_is_own_hostname};
use crate::prelude::*;

/// The family of the reply should match what was asked for, even if we made it up.
pub fn dns_synthesize_family(flags: u64) -> i32 {
    if flags & SD_RESOLVED_DNS == 0 {
        if flags & (SD_RESOLVED_LLMNR_IPV4 | SD_RESOLVED_MDNS_IPV4) != 0 {
            return AF_INET;
        }
        if flags & (SD_RESOLVED_LLMNR_IPV6 | SD_RESOLVED_MDNS_IPV6) != 0 {
            return AF_INET6;
        }
    }

    AF_UNSPEC
}

/// The same for the protocol, which is DNS if nothing specific was asked for.
pub fn dns_synthesize_protocol(flags: u64) -> DnsProtocol {
    if flags & SD_RESOLVED_DNS != 0 {
        DnsProtocol::Dns
    } else if flags & SD_RESOLVED_LLMNR != 0 {
        DnsProtocol::Llmnr
    } else if flags & SD_RESOLVED_MDNS != 0 {
        DnsProtocol::Mdns
    } else {
        DnsProtocol::Dns
    }
}

fn answer_add(answer: &mut DnsAnswer, rr: &Rc<DnsResourceRecord>, ifindex: i32) -> Result {
    dns_answer_add(answer, rr, ifindex, DnsAnswerFlags::AUTHENTICATED, None).map(drop)
}

fn synthesize_localhost_rr(key: &DnsResourceKey, answer: &mut DnsAnswer) -> Result {
    if matches!(key.type_, DNS_TYPE_A | DNS_TYPE_ANY) {
        let rr = dns_resource_record_new_address(Ipv4Addr::LOCALHOST.into(), key.name());
        answer_add(answer, &rr, LOOPBACK_IFINDEX)?;
    }

    if matches!(key.type_, DNS_TYPE_AAAA | DNS_TYPE_ANY) && socket_ipv6_is_enabled() {
        let rr = dns_resource_record_new_address(Ipv6Addr::LOCALHOST.into(), key.name());
        answer_add(answer, &rr, LOOPBACK_IFINDEX)?;
    }

    Ok(())
}

fn answer_add_ptr(answer: &mut DnsAnswer, from: &str, to: &str) -> Result {
    let rr =
        dns_resource_record_new_full(DNS_CLASS_IN, DNS_TYPE_PTR, from, DnsRData::Ptr(to.into()));
    answer_add(answer, &rr, LOOPBACK_IFINDEX)
}

fn synthesize_localhost_ptr(key: &DnsResourceKey, answer: &mut DnsAnswer) -> Result {
    if matches!(key.type_, DNS_TYPE_PTR | DNS_TYPE_ANY) {
        answer_add_ptr(answer, key.name(), "localhost")?;
    }
    Ok(())
}

fn answer_add_addresses_rr(
    answer: &mut DnsAnswer,
    name: &str,
    addresses: &[LocalAddress],
) -> Result {
    dns_answer_reserve(answer, addresses.len());

    for a in addresses {
        let rr = dns_resource_record_new_address(a.address, name);
        answer_add(answer, &rr, a.ifindex)?;
    }
    Ok(())
}

/// Whether one of the addresses is `match_`, which the name then belongs to.
fn answer_add_addresses_ptr(
    answer: &mut DnsAnswer,
    name: &str,
    addresses: &[LocalAddress],
    match_: IpAddr,
) -> Result<bool> {
    let mut added = false;
    for a in addresses.iter().filter(|a| a.address == match_) {
        let rr = dns_resource_record_new_reverse(a.address, name);
        answer_add(answer, &rr, a.ifindex)?;
        added = true;
    }
    Ok(added)
}

fn synthesize_system_hostname_rr(
    m: &Manager,
    key: &DnsResourceKey,
    ifindex: i32,
    answer: &mut DnsAnswer,
) -> Result {
    let mut addresses = Vec::new();

    if let Ok(af) = dns_type_to_af(key.type_) {
        addresses = local_addresses(m.rtnl.as_deref(), ifindex, af)?;

        if addresses.is_empty() {
            // If we have no local addresses then use ::1 and 127.0.0.2 as local ones.
            let loopback = |address| LocalAddress {
                ifindex: LOOPBACK_IFINDEX,
                scope: 0,
                priority: 0,
                weight: 0,
                address,
                prefsrc: None,
            };

            if matches!(af, AF_INET | AF_UNSPEC) {
                addresses.push(loopback(INADDR_LOCALADDRESS.into()));
            }

            if matches!(af, AF_INET6 | AF_UNSPEC) && socket_ipv6_is_enabled() {
                addresses.push(loopback(Ipv6Addr::LOCALHOST.into()));
            }
        }
    }

    answer_add_addresses_rr(answer, key.name(), &addresses)
}

/// Whether it is one of our addresses.
fn synthesize_system_hostname_ptr(
    m: &Manager,
    address: IpAddr,
    ifindex: i32,
    answer: &mut DnsAnswer,
) -> Result<bool> {
    let hostnames = [&m.full_hostname, &m.llmnr_hostname, &m.mdns_hostname]
        .into_iter()
        .flatten();

    if address == INADDR_LOCALADDRESS {
        // Always map the IPv4 address 127.0.0.2 to the local hostname, in addition to "localhost".
        for hostname in hostnames.map(String::as_str).chain(["localhost"]) {
            answer_add_ptr(answer, "2.0.0.127.in-addr.arpa", hostname)?;
        }
        return Ok(true);
    }

    let addresses = local_addresses(m.rtnl.as_deref(), ifindex, in_addr_family(address))?;

    let mut added = false;
    for hostname in hostnames {
        added |= answer_add_addresses_ptr(answer, hostname, &addresses, address)?;
    }
    Ok(added)
}

/// Whether there is a gateway. If it has no address of the kind that is asked for, the answer is empty, i.e. NODATA rather than
/// NXDOMAIN.
fn synthesize_gateway_rr(
    m: &Manager,
    key: &DnsResourceKey,
    ifindex: i32,
    lookup: fn(Option<&Netlink>, i32, i32) -> Result<Vec<LocalAddress>>,
    answer: &mut DnsAnswer,
) -> Result<bool> {
    let mut addresses = Vec::new();

    if let Ok(af) = dns_type_to_af(key.type_) {
        addresses = lookup(m.rtnl.as_deref(), ifindex, af)?;

        if addresses.is_empty() {
            let other = match af {
                AF_INET => AF_INET6,
                AF_INET6 => AF_INET,
                _ => return Ok(false),
            };
            return Ok(!lookup(m.rtnl.as_deref(), ifindex, other)?.is_empty());
        }
    }

    answer_add_addresses_rr(answer, key.name(), &addresses)?;

    Ok(true)
}

/// The name is ours, whatever the type.
fn synthesize_dns_stub_rr(key: &DnsResourceKey, addr: Ipv4Addr, answer: &mut DnsAnswer) -> Result {
    if matches!(key.type_, DNS_TYPE_A | DNS_TYPE_ANY) {
        let rr = dns_resource_record_new_address(addr.into(), key.name());
        answer_add(answer, &rr, LOOPBACK_IFINDEX)?;
    }
    Ok(())
}

fn synthesize_dns_stub_ptr(address: IpAddr, answer: &mut DnsAnswer) -> Result<bool> {
    if address == INADDR_DNS_STUB {
        answer_add_ptr(answer, "53.0.0.127.in-addr.arpa", "_localdnsstub")?;
        return Ok(true);
    }

    if address == INADDR_DNS_PROXY_STUB {
        answer_add_ptr(answer, "54.0.0.127.in-addr.arpa", "_localdnsproxy")?;
        return Ok(true);
    }

    Ok(false)
}

fn synthesize_gateway_ptr(
    m: &Manager,
    address: IpAddr,
    ifindex: i32,
    answer: &mut DnsAnswer,
) -> Result<bool> {
    let addresses = local_gateways(m.rtnl.as_deref(), ifindex, in_addr_family(address))?;
    answer_add_addresses_ptr(answer, "_gateway", &addresses, address)
}

pub fn shall_synthesize_own_hostname_rrs() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();

    *CACHED.get_or_init(|| {
        let r = secure_getenv_bool("SYSTEMD_RESOLVED_SYNTHESIZE_HOSTNAME");
        if let Err(r) = r
            && r != Errno::ENXIO
        {
            log_debug_errno!(r, "Failed to parse $SYSTEMD_RESOLVED_SYNTHESIZE_HOSTNAME");
        }
        r != Ok(false)
    })
}

/// `None` if the name is none of ours, `ENXIO` if we are sure that it does not exist.
pub fn dns_synthesize_answer(
    m: &mut Manager,
    q: &DnsQuestion,
    ifindex: i32,
) -> Result<Option<DnsAnswer>> {
    let mut answer = DnsAnswer::default();
    let (mut found, mut nxdomain) = (false, false);

    for key in q.keys() {
        if !matches!(key.class, DNS_CLASS_IN | DNS_CLASS_ANY) {
            continue;
        }

        let name = key.name();
        let equals = |other| dns_name_equal(name, other);

        if dns_name_is_root(name) || dns_name_endswith(name, "resolver.arpa") == Ok(true) {
            // Do nothing.
        } else if dns_name_dont_resolve(name) {
            // Synthesize NXDOMAIN for some of the domains in RFC6303 + RFC6761
            nxdomain = true;
            continue;
        } else if is_localhost(name) {
            synthesize_localhost_rr(key, &mut answer)
                .map_err(|r| log_error_errno!(r, "Failed to synthesize localhost RRs"))?;
        } else if manager_is_own_hostname(m, name).unwrap_or(true) {
            if !shall_synthesize_own_hostname_rrs() {
                continue;
            }

            synthesize_system_hostname_rr(m, key, ifindex, &mut answer)
                .map_err(|r| log_error_errno!(r, "Failed to synthesize system hostname RRs"))?;
        } else if is_gateway_hostname(name) {
            let has_gateway =
                synthesize_gateway_rr(m, key, ifindex, local_gateways, &mut answer)
                    .map_err(|r| log_error_errno!(r, "Failed to synthesize gateway RRs"))?;
            if !has_gateway {
                nxdomain = true;
                continue;
            }
        } else if is_outbound_hostname(name) {
            let has_gateway = synthesize_gateway_rr(m, key, ifindex, local_outbounds, &mut answer)
                .map_err(|r| log_error_errno!(r, "Failed to synthesize outbound RRs"))?;
            if !has_gateway {
                nxdomain = true;
                continue;
            }
        } else if is_dns_stub_hostname(name) {
            synthesize_dns_stub_rr(key, INADDR_DNS_STUB, &mut answer)
                .map_err(|r| log_error_errno!(r, "Failed to synthesize local DNS stub RRs"))?;
        } else if is_dns_proxy_stub_hostname(name) {
            synthesize_dns_stub_rr(key, INADDR_DNS_PROXY_STUB, &mut answer)
                .map_err(|r| log_error_errno!(r, "Failed to synthesize local DNS stub RRs"))?;
        } else if (dns_name_endswith(name, "127.in-addr.arpa") == Ok(true)
            && equals("2.0.0.127.in-addr.arpa") == Ok(false)
            && equals("53.0.0.127.in-addr.arpa") == Ok(false)
            && equals("54.0.0.127.in-addr.arpa") == Ok(false))
            || equals("1.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.ip6.arpa")
                == Ok(true)
        {
            synthesize_localhost_ptr(key, &mut answer)
                .map_err(|r| log_error_errno!(r, "Failed to synthesize localhost PTR RRs"))?;
        } else if let Ok(Some(address)) = dns_name_address(name) {
            if !shall_synthesize_own_hostname_rrs() {
                continue;
            }

            let v = synthesize_system_hostname_ptr(m, address, ifindex, &mut answer)
                .map_err(|r| log_error_errno!(r, "Failed to synthesize system hostname PTR RR"))?;

            let w = synthesize_gateway_ptr(m, address, ifindex, &mut answer)
                .map_err(|r| log_error_errno!(r, "Failed to synthesize gateway hostname PTR RR"))?;

            let u = synthesize_dns_stub_ptr(address, &mut answer).map_err(|r| {
                log_error_errno!(r, "Failed to synthesize local stub hostname PTR PR")
            })?;

            if !v && !w && !u {
                continue; // It is neither a local one, nor of a gateway or a stub.
            }

            // The addresses of _outbound are local ones, which have the local hostname already.
        } else {
            continue;
        }

        found = true;
    }

    if found {
        Ok(Some(answer))
    } else if nxdomain {
        Err(Errno::ENXIO)
    } else {
        Ok(None)
    }
}

#[cfg(test)]
#[path = "tests/dns_synthesize.rs"]
mod tests;
