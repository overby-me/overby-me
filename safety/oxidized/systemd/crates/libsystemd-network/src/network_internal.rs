//! Lists of addresses in the state files.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use sd_basic::Result;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::in_addr_util::in_addr_to_string;
use sd_basic::socket_netlink::in_addr_port_ifindex_name_from_string_auto;

use crate::sd_dns_resolver::{DnsAlpnFlags, DnsResolver, dns_resolvers_to_dot_strv};

/// `fputs_with_separator()` with a space, for each item.
fn append_words(
    f: &mut String,
    words: impl Iterator<Item = String>,
    with_leading_space: &mut bool,
) -> usize {
    let mut count = 0;
    for word in words {
        if *with_leading_space {
            f.push(' ');
        }
        f.push_str(&word);
        *with_leading_space = true;
        count += 1;
    }
    count
}

/// Appends the addresses, and returns how many there were. `with_leading_space` tells whether something is before them, and is
/// true afterwards if something was written.
pub fn serialize_in_addrs(
    f: &mut String,
    addresses: &[Ipv4Addr],
    with_leading_space: &mut bool,
    predicate: Option<fn(Ipv4Addr) -> bool>,
) -> usize {
    let words = addresses
        .iter()
        .filter(|a| predicate.is_none_or(|p| p(**a)))
        .map(ToString::to_string);
    append_words(f, words, with_leading_space)
}

pub fn serialize_in6_addrs(f: &mut String, addresses: &[Ipv6Addr], with_leading_space: &mut bool) {
    append_words(
        f,
        addresses.iter().map(|a| in_addr_to_string(IpAddr::V6(*a))),
        with_leading_space,
    );
}

fn words(string: &str) -> impl Iterator<Item = Result<String>> {
    let mut p = Some(string);
    std::iter::from_fn(move || extract_first_word(&mut p, None, ExtractFlags::empty()).transpose())
}

/// Skips what is no address.
pub fn deserialize_in_addrs(string: &str) -> Result<Vec<Ipv4Addr>> {
    words(string)
        .filter_map(|w| w.map(|w| w.parse().ok()).transpose())
        .collect()
}

/// Skips what is no address.
pub fn deserialize_in6_addrs(string: &str) -> Result<Vec<Ipv6Addr>> {
    words(string)
        .filter_map(|w| w.map(|w| w.parse().ok()).transpose())
        .collect()
}

pub fn serialize_dnr(f: &mut String, dnr: &[DnsResolver], with_leading_space: &mut bool) -> usize {
    append_words(
        f,
        dns_resolvers_to_dot_strv(dnr).into_iter(),
        with_leading_space,
    )
}

/// All of them are assumed to offer DNS over TLS.
pub fn deserialize_dnr(string: &str) -> Result<Vec<DnsResolver>> {
    let mut dnr: Vec<DnsResolver> = Vec::new();
    for word in words(string) {
        let a = in_addr_port_ifindex_name_from_string_auto(&word?)?;
        let family = sd_basic::in_addr_util::in_addr_family(a.address);
        if let Some(res) = dnr
            .iter_mut()
            .find(|res| res.family == family && res.auth_name == a.server_name)
        {
            res.addrs.push(a.address);
            continue;
        }
        dnr.push(DnsResolver {
            // Is not serialized, but this keeps the order.
            priority: (dnr.len() + 1).try_into().unwrap_or(u16::MAX),
            auth_name: a.server_name,
            family,
            addrs: vec![a.address],
            transports: DnsAlpnFlags::DOT,
            port: a.port,
            dohpath: None,
        });
    }
    Ok(dnr)
}
