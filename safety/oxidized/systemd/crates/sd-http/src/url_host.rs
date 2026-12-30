//! The host in a URL, after `urlapi.c`: other spellings of an address become the usual one, and names get the form that the DNS has.

use std::net::{Ipv4Addr, Ipv6Addr};

use crate::http_client::percent_decode_bytes;

const BAD_ADDRESS: &str = "Bad IPv6 address";
const BAD_NAME: &str = "Bad hostname";
/// Nobody has links with longer names.
const ZONE_MAX: usize = 15;

/// What must not be in a name, `invalid_host_char`.
fn is_invalid(c: char) -> bool {
    matches!(c, '\0'..=',' | '/' | ':'..='@' | '['..='^' | '`' | '{'..='}' | '\x7f')
}

/// The host and the port of `host:port`, if there is one.
pub fn split(authority: &str) -> Result<(String, Option<u16>), &'static str> {
    const BAD_PORT: &str = "Port number was not a decimal number between 0 and 65535";
    let (host, port) = if authority.starts_with('[') {
        let end = authority.find(']').ok_or(BAD_ADDRESS)?;
        let (host, port) = authority.split_at(end + 1);
        match port {
            "" => (host, ""),
            _ => (host, port.strip_prefix(':').ok_or(BAD_PORT)?),
        }
    } else {
        authority.split_once(':').unwrap_or((authority, ""))
    };
    if host.is_empty() {
        return Err("No host part in the URL");
    }
    let port = match port {
        "" => None,
        p if p.bytes().all(|c| c.is_ascii_digit()) => Some(p.parse().map_err(|_e| BAD_PORT)?),
        _ => return Err(BAD_PORT),
    };
    Ok((parse(host)?, port))
}

/// An address of IPv6 has no brackets then, but may have a link behind it, `%eth0`.
fn parse(host: &str) -> Result<String, &'static str> {
    let decoded = percent_decode_bytes(host);
    if decoded.len() < host.len() && decoded.iter().any(|c| *c < 0x20) {
        return Err(BAD_NAME);
    }
    let decoded = String::from_utf8(decoded).map_err(|_e| BAD_NAME)?;
    if host.starts_with('[') {
        let address = decoded.strip_prefix('[').and_then(|a| a.strip_suffix(']'));
        return address.and_then(ipv6).ok_or(BAD_ADDRESS);
    }
    if let Some(address) = ipv4(&decoded) {
        return Ok(address.to_string());
    }
    if decoded.contains(is_invalid) || decoded.ends_with("..") || decoded == "." {
        return Err(BAD_NAME);
    }
    if decoded.is_ascii() {
        return Ok(decoded);
    }
    let name = sd_idn::to_ascii(&decoded, sd_idn::Mode::Nontransitional)
        .or_else(|_e| sd_idn::to_ascii(&decoded, sd_idn::Mode::Transitional));
    name.ok().filter(|n| !n.is_empty()).ok_or(BAD_NAME)
}

fn ipv6(s: &str) -> Option<String> {
    let (address, zone) = match s.split_once('%') {
        Some((a, z)) => (
            a,
            Some(z.strip_prefix("25").filter(|z| !z.is_empty()).unwrap_or(z)),
        ),
        None => (s, None),
    };
    let address: Ipv6Addr = address.parse().ok()?;
    let address = match address.segments() {
        // Rust only writes those as IPv4 that begin with ::ffff.
        [0, 0, 0, 0, 0, 0, a, b] if a > 0 => {
            let [a, b] = [a.to_be_bytes(), b.to_be_bytes()];
            format!("::{}", Ipv4Addr::new(a[0], a[1], b[0], b[1]))
        }
        _ => address.to_string(),
    };
    let Some(zone) = zone else {
        return Some(address);
    };
    let valid = !zone.is_empty() && zone.len() <= ZONE_MAX && !zone.contains(is_invalid);
    valid.then(|| format!("{address}%{zone}"))
}

/// `16843009`, `0x7f.1`, `0177.1.1.1` and the like. The last part has all the bytes that are left. One dot at the end is none.
fn ipv4(s: &str) -> Option<Ipv4Addr> {
    let s = s.strip_suffix('.').unwrap_or(s);
    let mut parts = [0u32; 4];
    let mut n = 0;
    for part in s.split('.') {
        let (digits, radix) = match part.as_bytes() {
            [b'0', b'x' | b'X', ..] => (&part[2..], 16),
            [b'0', ..] => (part, 8),
            _ => (part, 10),
        };
        // No signs
        if !digits.starts_with(|c: char| c.is_digit(radix)) {
            return None;
        }
        *parts.get_mut(n)? = u32::from_str_radix(digits, radix).ok()?;
        n += 1;
    }
    let (last, first) = parts[..n].split_last()?;
    if first.iter().any(|p| *p > 0xff) || last.checked_shr(8 * (5 - n as u32)).unwrap_or(0) > 0 {
        return None;
    }
    let first = first.iter().zip([24, 16, 8]);
    Some(Ipv4Addr::from_bits(
        first.fold(*last, |a, (p, shift)| a | p << shift),
    ))
}
