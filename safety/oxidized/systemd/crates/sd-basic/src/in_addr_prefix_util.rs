//! Sets of networks, as `IPAddressAllow=` and `IPAddressDeny=` take them.

use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::hostname_util::is_localhost;
use crate::in_addr_util::{
    InAddrPrefix, in_addr_mask, in_addr_prefix_from_string, in_addr_prefix_from_string_auto,
};
use crate::log::{LOG_WARNING, SyntaxLocation};
use indexmap::IndexSet;
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

const fn v4(a: u8, b: u8, prefixlen: u8) -> InAddrPrefix {
    InAddrPrefix::new(IpAddr::V4(Ipv4Addr::new(a, b, 0, 0)), prefixlen)
}

const fn v6(first: u16, last: u16, prefixlen: u8) -> InAddrPrefix {
    InAddrPrefix::new(
        IpAddr::V6(Ipv6Addr::new(first, 0, 0, 0, 0, 0, 0, last)),
        prefixlen,
    )
}

const IPV4_ANY: InAddrPrefix = v4(0, 0, 0);
const IPV6_ANY: InAddrPrefix = v6(0, 0, 0);

/// Shortcuts for one network of either family.
const SHORTCUTS: [(&str, InAddrPrefix, InAddrPrefix); 4] = [
    ("any", IPV4_ANY, IPV6_ANY),
    ("localhost", v4(127, 0, 8), v6(0, 1, 128)),
    ("link-local", v4(169, 254, 16), v6(0xfe80, 0, 64)),
    ("multicast", v4(224, 0, 4), v6(0xff00, 0, 8)),
];

/// Adds the network of the address; whether it is new.
pub fn in_addr_prefix_add(prefixes: &mut IndexSet<InAddrPrefix>, prefix: &InAddrPrefix) -> bool {
    prefixes.insert(InAddrPrefix::new(
        in_addr_mask(prefix.address, prefix.prefixlen),
        prefix.prefixlen,
    ))
}

/// Drops the networks that are part of others.
pub fn in_addr_prefixes_reduce(prefixes: &mut IndexSet<InAddrPrefix>) {
    let lengths: BTreeSet<(bool, u8)> = prefixes
        .iter()
        .map(|p| (p.address.is_ipv4(), p.prefixlen))
        .collect();
    let covered: IndexSet<InAddrPrefix> = prefixes
        .iter()
        .filter(|p| {
            let family = p.address.is_ipv4();
            lengths
                .range((family, 0)..(family, p.prefixlen))
                .any(|(_, l)| {
                    prefixes.contains(&InAddrPrefix::new(in_addr_mask(p.address, *l), *l))
                })
        })
        .copied()
        .collect();
    prefixes.retain(|p| !covered.contains(p));
}

pub fn in_addr_prefixes_merge(dest: &mut IndexSet<InAddrPrefix>, src: &IndexSet<InAddrPrefix>) {
    for p in src {
        in_addr_prefix_add(dest, p);
    }
}

/// Whether it has both 0.0.0.0/0 and ::/0.
pub fn in_addr_prefixes_is_any(prefixes: &IndexSet<InAddrPrefix>) -> bool {
    prefixes.contains(&IPV4_ANY) && prefixes.contains(&IPV6_ANY)
}

/// `config_parse_in_addr_prefixes()`: an empty value resets the set. `ltype` is the family the
/// setting is about, or `AF_UNSPEC`. Never fails, only complains.
pub fn config_parse_in_addr_prefixes(
    at: SyntaxLocation<'_>,
    section: &str,
    lvalue: &str,
    ltype: i32,
    rvalue: &str,
    prefixes: &mut IndexSet<InAddrPrefix>,
) {
    if rvalue.is_empty() {
        prefixes.clear();
        return;
    }
    let mut p = Some(rvalue);
    loop {
        let word = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(word)) => word,
            Ok(None) => return,
            Err(e) => {
                crate::conf_log_errno_field!(
                    at,
                    LOG_WARNING,
                    e,
                    "Invalid syntax, ignoring: {rvalue}"
                );
                return;
            }
        };
        let shortcut = if is_localhost(&word) {
            "localhost"
        } else {
            &word
        };
        if let Some((_, v4, v6)) = SHORTCUTS.iter().find(|s| s.0 == shortcut) {
            if ltype != libc::AF_INET6 {
                in_addr_prefix_add(prefixes, v4);
            }
            if ltype != libc::AF_INET {
                in_addr_prefix_add(prefixes, v6);
            }
            continue;
        }
        let r = if ltype == libc::AF_UNSPEC {
            in_addr_prefix_from_string_auto(&word)
        } else {
            in_addr_prefix_from_string(&word, ltype)
        };
        match r {
            Ok(a) => {
                in_addr_prefix_add(prefixes, &a);
            }
            Err(e) => {
                crate::conf_log_errno_field!(
                    at,
                    LOG_WARNING,
                    e,
                    "Invalid address prefix is specified in [{section}] {lvalue}=, ignoring assignment: {word}"
                );
            }
        }
    }
}

#[cfg(test)]
#[path = "tests/in_addr_prefix_util.rs"]
mod tests;
