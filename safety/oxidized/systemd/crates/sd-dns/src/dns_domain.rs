//! `src/shared/dns-domain.c`: names, which are made of labels of any bytes with an escaped textual form.
//!
//! What sd-shared and libsystemd-network have of it is reexported.

use std::cmp::Ordering;
use std::hash::{Hash, Hasher};
use std::net::{IpAddr, Ipv6Addr};

use sd_basic::hexdecoct::unhexchar;
use sd_basic::parse_util::safe_atou8;
use sd_basic::string_util::string_has_cc;
use sd_basic::utf8::utf8_is_valid;
use sd_basic::{Errno, Result};

pub use libsystemd_network::dns_domain::*;
pub use libsystemd_network::idn_util::dns_name_apply_idna;

use crate::dns_def::DNS_N_LABELS_MAX;

const NONE: DnsLabelFlags = DnsLabelFlags::empty();

/// A name that is compared as DNS does, for maps and sets: `dns_name_hash_ops`.
#[derive(Clone, Debug)]
pub struct DnsName(pub String);

impl PartialEq for DnsName {
    fn eq(&self, other: &Self) -> bool {
        dns_name_compare_func(&self.0, &other.0).is_eq()
    }
}

impl Eq for DnsName {}

impl Hash for DnsName {
    fn hash<H: Hasher>(&self, state: &mut H) {
        dns_name_hash_func(&self.0, state);
    }
}

impl<S: Into<String>> From<S> for DnsName {
    fn from(name: S) -> Self {
        Self(name.into())
    }
}

impl std::ops::Deref for DnsName {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

/// The last label of a name. `label_terminal` is where it ends, the length of the name for the first call, and becomes where
/// the label before it ends, `None` if there is none. An empty one is the end.
pub fn dns_label_unescape_suffix(
    name: &str,
    label_terminal: &mut Option<usize>,
) -> Result<Vec<u8>> {
    let n = name.as_bytes();
    let Some(end) = *label_terminal else {
        return Ok(Vec::new());
    };

    // Skip the character it ends with, and accept a dot at the end of the name.
    let mut terminal = Some(end);
    if end == n.len() {
        terminal = end.checked_sub(1);
    }
    if let Some(t) = terminal
        && n[t] == b'.'
    {
        terminal = t.checked_sub(1);
    }

    let mut start = 0;
    while let Some(t) = terminal {
        if n[t] == b'.' {
            let slashes = n[..t].iter().rev().take_while(|c| **c == b'\\').count();
            if slashes % 2 == 0 {
                start = t + 1;
                break;
            }
            terminal = (t - slashes).checked_sub(1);
            continue;
        }
        terminal = t.checked_sub(1);
    }

    let label = dns_label_unescape(&mut &name[start..], NONE)?;
    *label_terminal = terminal;
    Ok(label)
}

/// Takes the first label off. False if there is none.
pub fn dns_name_parent(name: &mut &str) -> Result<bool> {
    Ok(!dns_label_unescape(name, NONE)?.is_empty())
}

pub fn dns_name_hash_func<H: Hasher>(name: &str, state: &mut H) {
    let mut p = name;
    loop {
        match dns_label_unescape(&mut p, NONE) {
            Err(_) => {
                // Not a valid name.
                state.write(p.as_bytes());
                break;
            }
            Ok(label) if label.is_empty() => break,
            Ok(mut label) => {
                label.make_ascii_lowercase();
                // So that "foobar" and "foo.bar" are different.
                label.push(0);
                state.write(&label);
            }
        }
    }
    state.write_u8(0);
}

/// The canonical order of RFC 4034, section 6.1: from the last label to the first. Names that are not valid are compared as
/// they are.
pub fn dns_name_compare_func(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (Some(a.len()), Some(b.len()));
    while x.is_some() || y.is_some() {
        let (Ok(mut la), Ok(mut lb)) = (
            dns_label_unescape_suffix(a, &mut x),
            dns_label_unescape_suffix(b, &mut y),
        ) else {
            return a.cmp(b);
        };
        la.make_ascii_lowercase();
        lb.make_ascii_lowercase();
        let o = la.cmp(&lb);
        if o.is_ne() {
            return o;
        }
    }
    Ordering::Equal
}

pub fn dns_name_endswith(name: &str, suffix: &str) -> Result<bool> {
    let (mut n, mut s) = (name, suffix);
    let mut saved_n = None;
    loop {
        let ln = dns_label_unescape(&mut n, NONE)?;
        let saved = *saved_n.get_or_insert(n);
        let ls = dns_label_unescape(&mut s, NONE)?;

        if ln.is_empty() && ls.is_empty() {
            return Ok(true);
        }
        if ln.is_empty() && saved.len() == n.len() {
            return Ok(false);
        }
        if !ln.eq_ignore_ascii_case(&ls) {
            // Again with the next label.
            (n, s) = (saved, suffix);
            saved_n = None;
        }
    }
}

pub fn dns_name_startswith(name: &str, prefix: &str) -> Result<bool> {
    let (mut n, mut p) = (name, prefix);
    loop {
        let lp = dns_label_unescape(&mut p, NONE)?;
        if lp.is_empty() {
            return Ok(true);
        }
        if !dns_label_unescape(&mut n, NONE)?.eq_ignore_ascii_case(&lp) {
            return Ok(false);
        }
    }
}

/// Whether `b` is after `a` and before `c`. The order is a circle: if `a` is after `c`, it is enough to be after `a` or before
/// `c`. This is how NSEC records work.
pub fn dns_name_between(a: &str, b: &str, c: &str) -> bool {
    let after_a = dns_name_compare_func(a, b).is_lt();
    let before_c = dns_name_compare_func(b, c).is_lt();
    if dns_name_compare_func(a, c).is_lt() {
        after_a && before_c
    } else {
        after_a || before_c
    }
}

/// Of the PTR record of an address.
pub fn dns_name_reverse(a: IpAddr) -> String {
    match a {
        IpAddr::V4(a) => {
            let [a, b, c, d] = a.octets();
            format!("{d}.{c}.{b}.{a}.in-addr.arpa")
        }
        IpAddr::V6(a) => a
            .octets()
            .iter()
            .rev()
            .map(|b| format!("{:x}.{:x}.", b & 0xF, b >> 4))
            .chain(["ip6.arpa".to_owned()])
            .collect(),
    }
}

/// The opposite of [`dns_name_reverse`], `None` for other names.
pub fn dns_name_address(p: &str) -> Result<Option<IpAddr>> {
    let mut p = p;
    if dns_name_endswith(p, "in-addr.arpa")? {
        let mut a = [0; 4];
        for i in a.iter_mut().rev() {
            let label = dns_label_unescape(&mut p, NONE)?;
            if !(1..=3).contains(&label.len()) {
                return Err(Errno::EINVAL);
            }
            *i = safe_atou8(str::from_utf8(&label).map_err(|_e| Errno::EINVAL)?)?;
        }
        return Ok(dns_name_equal(p, "in-addr.arpa")?.then(|| a.into()));
    }
    if dns_name_endswith(p, "ip6.arpa")? {
        let mut a = [0; 16];
        for i in a.iter_mut().rev() {
            for shift in [0, 4] {
                let label = dns_label_unescape(&mut p, NONE)?;
                let c = match label[..] {
                    [] => return Ok(None),
                    [c] => c,
                    _ => return Err(Errno::EINVAL),
                };
                *i |= unhexchar(c).ok_or(Errno::EINVAL)? << shift;
            }
        }
        return Ok(dns_name_equal(p, "ip6.arpa")?.then(|| Ipv6Addr::from(a).into()));
    }
    Ok(None)
}

fn srv_type_label_is_valid(label: &[u8]) -> bool {
    matches!(label, [b'_', first, rest @ ..]
        if first.is_ascii_alphabetic()
            && rest.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'-'))
}

/// Two labels by RFC 6335, section 5.1, more or less.
pub fn dns_srv_type_is_valid(name: &str) -> bool {
    let mut p = name;
    let mut c = 0;
    loop {
        match dns_label_unescape(&mut p, NONE) {
            Err(_) => return false,
            Ok(label) if label.is_empty() => return c == 2,
            Ok(label) if c >= 2 || !srv_type_label_is_valid(&label) => return false,
            Ok(_) => c += 1,
        }
    }
}

/// The same for DNS-SD, RFC 6763, section 7.
pub fn dnssd_srv_type_is_valid(name: &str) -> bool {
    dns_srv_type_is_valid(name)
        && ["_tcp", "_udp"]
            .into_iter()
            .any(|p| dns_name_endswith(name, p) == Ok(true))
}

/// RFC 6763, section 4.1.1, more or less. This is a label without escapes.
pub fn dns_service_name_is_valid(name: &str) -> bool {
    (1..=DNS_LABEL_MAX).contains(&name.len())
        && !name.contains('\0')
        && utf8_is_valid(name)
        && !string_has_cc(name, "")
}

/// RFC 6763, section 7.2, more or less.
pub fn dns_subtype_name_is_valid(name: &str) -> bool {
    dns_service_name_is_valid(name)
}

pub fn dns_service_join(name: Option<&str>, type_: &str, domain: &str) -> Result<String> {
    if !dns_srv_type_is_valid(type_) {
        return Err(Errno::EINVAL);
    }
    let Some(name) = name else {
        return dns_name_concat(Some(type_), Some(domain), NONE);
    };
    if !dns_service_name_is_valid(name) {
        return Err(Errno::EINVAL);
    }
    let escaped = dns_label_escape(name.as_bytes())?;
    let n = dns_name_concat(Some(type_), Some(domain), NONE)?;
    dns_name_concat(Some(&escaped), Some(&n), NONE)
}

/// Name, type and domain. Without a type it is all domain.
pub fn dns_service_split(joined: &str) -> Result<(Option<String>, Option<String>, String)> {
    let domain = |d| dns_name_normalize(d, NONE);
    // The labels of types are ASCII.
    let join = |a: &[u8], b: &[u8]| {
        let label = |l| String::from_utf8_lossy(l).into_owned();
        Some(label(a) + "." + &label(b))
    };

    let mut p = joined;
    let a = dns_label_unescape(&mut p, NONE)?;
    let b = dns_label_unescape(&mut p, NONE)?;
    if !srv_type_label_is_valid(&b) {
        return Ok((None, None, domain(joined)?));
    }
    let q = p;
    let c = dns_label_unescape(&mut p, NONE)?;

    if srv_type_label_is_valid(&c) {
        if let Ok(name) = str::from_utf8(&a)
            && dns_service_name_is_valid(name)
        {
            return Ok((Some(name.to_owned()), join(&b, &c), domain(p)?));
        }
    } else if srv_type_label_is_valid(&a) {
        return Ok((None, join(&a, &b), domain(q)?));
    }
    Ok((None, None, domain(joined)?))
}

/// The name, its parent and so on up to the root.
fn dns_name_build_suffix_table(name: &str) -> Result<Vec<&str>> {
    let mut p = name;
    let mut table = vec![p];
    while dns_name_parent(&mut p)? {
        if table.len() > DNS_N_LABELS_MAX {
            return Err(Errno::EINVAL);
        }
        table.push(p);
    }
    Ok(table)
}

/// The last `n_labels` labels, and how many there are before them. `EINVAL` if there are not that many.
pub fn dns_name_suffix(name: &str, n_labels: usize) -> Result<(usize, &str)> {
    let labels = dns_name_build_suffix_table(name)?;
    let n = (labels.len() - 1)
        .checked_sub(n_labels)
        .ok_or(Errno::EINVAL)?;
    Ok((n, labels[n]))
}

/// Without the first `n_labels` labels. `None` if there are not that many.
pub fn dns_name_skip(a: &str, n_labels: usize) -> Result<Option<&str>> {
    let mut a = a;
    for _ in 0..n_labels {
        if !dns_name_parent(&mut a)? {
            return Ok(None);
        }
    }
    Ok(Some(a))
}

pub fn dns_name_count_labels(name: &str) -> Result<usize> {
    let mut p = name;
    let mut n = 0;
    while dns_name_parent(&mut p)? {
        if n >= DNS_N_LABELS_MAX {
            return Err(Errno::EINVAL);
        }
        n += 1;
    }
    Ok(n)
}

/// Whether `a` without its first `n_labels` labels is `b`.
pub fn dns_name_equal_skip(a: &str, n_labels: usize, b: &str) -> Result<bool> {
    dns_name_skip(a, n_labels)?.map_or(Ok(false), |a| dns_name_equal(a, b))
}

/// The labels at the end that both have, as part of `a`.
pub fn dns_name_common_suffix<'a>(a: &'a str, b: &str) -> Result<&'a str> {
    let a_labels = dns_name_build_suffix_table(a)?;
    let b_labels = dns_name_build_suffix_table(b)?;
    let mut common = a_labels[a_labels.len() - 1];
    for (x, y) in a_labels.iter().rev().zip(b_labels.iter().rev()).skip(1) {
        let la = dns_label_unescape(&mut &**x, NONE)?;
        let lb = dns_label_unescape(&mut &**y, NONE)?;
        if !la.eq_ignore_ascii_case(&lb) {
            break;
        }
        common = x;
    }
    Ok(common)
}

pub fn dns_name_dot_suffixed(name: &str) -> Result<bool> {
    let mut p = name;
    loop {
        if p == "." {
            return Ok(true);
        }
        if dns_label_unescape(&mut p, DnsLabelFlags::LEAVE_TRAILING_DOT)?.is_empty() {
            return Ok(false);
        }
    }
}

/// Names that are never looked up, by RFC 6303, 6761, 7686 and 9476.
pub fn dns_name_dont_resolve(name: &str) -> bool {
    let equal = |n| dns_name_equal(name, n) == Ok(true);
    let endswith = |suffix| dns_name_endswith(name, suffix) == Ok(true);

    endswith("0.in-addr.arpa")
        || equal("255.255.255.255.in-addr.arpa")
        || equal("0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.ip6.arpa")
        || endswith("invalid")
        || endswith("onion")
        || endswith("alt")
}

#[cfg(test)]
#[path = "tests/dns_domain.rs"]
mod tests;
