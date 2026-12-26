//! Where upstream passes a family along with a union, this uses [`IpAddr`], so there is no
//! `EAFNOSUPPORT` here.

use crate::parse_util::safe_atou8;
use crate::random_util::random_bytes;
use crate::{Errno, Result};
use std::cmp::Ordering;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// A network, or an address with the size of its network. See [`crate::in_addr_prefix_util`] for
/// sets of them, which hold networks only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct InAddrPrefix {
    pub address: IpAddr,
    pub prefixlen: u8,
}

impl InAddrPrefix {
    pub const fn new(address: IpAddr, prefixlen: u8) -> Self {
        Self { address, prefixlen }
    }

    /// `AF_INET` or `AF_INET6`.
    pub fn family(&self) -> i32 {
        in_addr_family(self.address)
    }
}

impl Ord for InAddrPrefix {
    fn cmp(&self, other: &Self) -> Ordering {
        let key = |p: &Self| (p.address.is_ipv6(), p.prefixlen, p.address);
        key(self).cmp(&key(other))
    }
}

impl PartialOrd for InAddrPrefix {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// `address/prefixlen`
impl std::fmt::Display for InAddrPrefix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.pad(&in_addr_prefix_to_string(
            self.address,
            self.prefixlen.into(),
        ))
    }
}

pub fn in_addr_family(a: IpAddr) -> i32 {
    if a.is_ipv4() {
        libc::AF_INET
    } else {
        libc::AF_INET6
    }
}

/// The address size in bytes.
pub fn in_addr_size(a: IpAddr) -> usize {
    if a.is_ipv4() { 4 } else { 16 }
}

fn max_prefixlen(a: IpAddr) -> u8 {
    in_addr_size(a) as u8 * 8
}

pub fn in_addr_is_null(a: IpAddr) -> bool {
    a.is_unspecified()
}

pub fn in4_addr_is_link_local(a: Ipv4Addr) -> bool {
    a.octets()[..2] == [169, 254]
}

/// Without the first and last 256 addresses, which are reserved, see RFC 3927 section 2.1.
pub fn in4_addr_is_link_local_dynamic(a: Ipv4Addr) -> bool {
    in4_addr_is_link_local(a) && !matches!(a.octets()[2], 0 | 255)
}

pub fn in6_addr_is_link_local(a: Ipv6Addr) -> bool {
    a.segments()[0] & 0xffc0 == 0xfe80
}

pub fn in_addr_is_link_local(a: IpAddr) -> bool {
    match a {
        IpAddr::V4(a) => in4_addr_is_link_local(a),
        IpAddr::V6(a) => in6_addr_is_link_local(a),
    }
}

/// `ff02::1`
pub fn in6_addr_is_link_local_all_nodes(a: Ipv6Addr) -> bool {
    a.segments() == [0xff02, 0, 0, 0, 0, 0, 0, 1]
}

pub fn in_addr_is_multicast(a: IpAddr) -> bool {
    a.is_multicast()
}

/// 224.0.0.0/24
pub fn in4_addr_is_local_multicast(a: Ipv4Addr) -> bool {
    a.octets()[..3] == [224, 0, 0]
}

/// All of 127.0.0.0/8, or `::1`.
pub fn in_addr_is_localhost(a: IpAddr) -> bool {
    a.is_loopback()
}

/// Only 127.0.0.1, or `::1`.
pub fn in_addr_is_localhost_one(a: IpAddr) -> bool {
    a == IpAddr::V4(Ipv4Addr::LOCALHOST) || a == IpAddr::V6(Ipv6Addr::LOCALHOST)
}

/// Neither null nor localhost, so suitable as a server that DHCP announces.
pub fn in4_addr_is_non_local(a: Ipv4Addr) -> bool {
    !a.is_unspecified() && !a.is_loopback()
}

pub fn in6_addr_is_ipv4_mapped_address(a: Ipv6Addr) -> bool {
    a.segments()[..6] == [0, 0, 0, 0, 0, 0xffff]
}

fn in4_mask(prefixlen: u8) -> u32 {
    u32::MAX
        .checked_shl(32 - u32::from(prefixlen.min(32)))
        .unwrap_or(0)
}

fn in6_mask(prefixlen: u8) -> u128 {
    u128::MAX
        .checked_shl(128 - u32::from(prefixlen.min(128)))
        .unwrap_or(0)
}

/// Clears everything but the network part.
pub fn in_addr_mask(a: IpAddr, prefixlen: u8) -> IpAddr {
    match a {
        IpAddr::V4(a) => IpAddr::V4((u32::from(a) & in4_mask(prefixlen)).into()),
        IpAddr::V6(a) => IpAddr::V6((u128::from(a) & in6_mask(prefixlen)).into()),
    }
}

/// Whether there are any addresses that are in both networks.
pub fn in_addr_prefix_intersect(a: IpAddr, aprefixlen: u32, b: IpAddr, bprefixlen: u32) -> bool {
    let m = aprefixlen.min(bprefixlen).min(128) as u8;
    a.is_ipv4() == b.is_ipv4() && in_addr_mask(a, m) == in_addr_mask(b, m)
}

/// The network after this one; `ERANGE` after the last.
pub fn in_addr_prefix_next(a: IpAddr, prefixlen: u32) -> Result<IpAddr> {
    in_addr_prefix_nth(a, prefixlen, 1)
}

/// The nth network of that size, counting from the one that contains the address. `ERANGE` if it
/// does not exist, or `prefixlen` is 0 or too large.
pub fn in_addr_prefix_nth(a: IpAddr, prefixlen: u32, mut nth: u64) -> Result<IpAddr> {
    if prefixlen == 0 || prefixlen > max_prefixlen(a).into() {
        return Err(Errno::ERANGE);
    }
    match a {
        IpAddr::V4(a) => {
            // Truncates, like upstream.
            let t = (nth << (32 - prefixlen)) as u32;
            let n = u32::from(a).checked_add(t).ok_or(Errno::ERANGE)?;
            Ok(IpAddr::V4((n & in4_mask(prefixlen as u8)).into()))
        }
        IpAddr::V6(a) => {
            // Byte by byte, since the result for an nth that does not fit the partial byte
            // depends on it.
            let mut bytes = a.octets();
            let mut overflow = false;
            for (j, byte) in bytes.iter_mut().enumerate().rev() {
                let p = j as u32 * 8;
                if p >= prefixlen {
                    *byte = 0;
                    continue;
                }
                let bits = prefixlen - p;
                let t = if bits < 8 {
                    *byte &= 0xff << (8 - bits);
                    let t = u32::from(*byte) + ((nth as u32 & 0xff) << (8 - bits));
                    nth >>= bits;
                    t
                } else {
                    let t = u32::from(*byte) + (nth as u32 & 0xff) + u32::from(overflow);
                    nth >>= 8;
                    t
                };
                overflow = t > 0xff;
                *byte = t as u8;
            }
            if overflow || nth != 0 {
                Err(Errno::ERANGE)
            } else {
                Ok(IpAddr::V6(bytes.into()))
            }
        }
    }
}

/// Fills in the bits between the two lengths at random and clears those after. `EINVAL` if there
/// are none in between.
pub fn in_addr_random_prefix(
    a: IpAddr,
    prefixlen_fixed_part: u32,
    prefixlen: u32,
) -> Result<IpAddr> {
    if prefixlen == 0 {
        return Ok(a);
    }
    let max = max_prefixlen(a);
    let fixed = prefixlen_fixed_part.min(max.into()) as u8;
    let len = prefixlen.min(max.into()) as u8;
    if fixed >= len {
        return Err(Errno::EINVAL);
    }
    let mut n = [0u8; 16];
    random_bytes(&mut n);
    let n = u128::from_ne_bytes(n);
    Ok(match a {
        IpAddr::V4(a) => {
            let mask = in4_mask(len) & !in4_mask(fixed);
            IpAddr::V4((u32::from(a) & in4_mask(fixed) | n as u32 & mask).into())
        }
        IpAddr::V6(a) => {
            let mask = in6_mask(len) & !in6_mask(fixed);
            IpAddr::V6((u128::from(a) & in6_mask(fixed) | n & mask).into())
        }
    })
}

/// The first address of the network, and the first after it.
pub fn in_addr_prefix_range(a: IpAddr, prefixlen: u32) -> Result<(IpAddr, IpAddr)> {
    Ok((
        in_addr_prefix_nth(a, prefixlen, 0)?,
        in_addr_prefix_nth(a, prefixlen, 1)?,
    ))
}

/// What `inet_ntop()` prints.
pub fn in_addr_to_string(a: IpAddr) -> String {
    match a {
        // The standard library writes these in hexadecimal.
        IpAddr::V6(v6) if v6.segments()[..6] == [0; 6] && v6.segments()[6] != 0 => {
            format!("::{}", Ipv4Addr::from(u128::from(v6) as u32))
        }
        _ => a.to_string(),
    }
}

pub fn in_addr_prefix_to_string(a: IpAddr, prefixlen: u32) -> String {
    format!("{}/{prefixlen}", in_addr_to_string(a))
}

/// `address%ifindex#name`, or `address:port%ifindex#name` with brackets around IPv6 addresses.
/// Port and interface may be 0, the name empty. The interface only shows for link-local IPv6.
pub fn in_addr_port_ifindex_name_to_string(
    a: IpAddr,
    port: u16,
    ifindex: i32,
    server_name: Option<&str>,
) -> String {
    let mut x = in_addr_to_string(a);
    if port > 0 {
        x = if a.is_ipv6() {
            format!("[{x}]:{port}")
        } else {
            format!("{x}:{port}")
        };
    }
    if matches!(a, IpAddr::V6(v6) if in6_addr_is_link_local(v6)) && ifindex > 0 {
        x += &format!("%{ifindex}");
    }
    if let Some(name) = server_name.filter(|n| !n.is_empty()) {
        x += &format!("#{name}");
    }
    x
}

pub fn in_addr_ifindex_to_string(a: IpAddr, ifindex: i32) -> String {
    in_addr_port_ifindex_name_to_string(a, 0, ifindex, None)
}

pub fn in_addr_port_to_string(a: IpAddr, port: u16) -> String {
    in_addr_port_ifindex_name_to_string(a, port, 0, None)
}

/// `EAFNOSUPPORT` for other families than `AF_INET` and `AF_INET6`.
pub fn in_addr_from_string(family: i32, s: &str) -> Result<IpAddr> {
    match family {
        libc::AF_INET => s.parse().map(IpAddr::V4).map_err(|_e| Errno::EINVAL),
        libc::AF_INET6 => s.parse().map(IpAddr::V6).map_err(|_e| Errno::EINVAL),
        _ => Err(Errno::EAFNOSUPPORT),
    }
}

pub fn in_addr_from_string_auto(s: &str) -> Result<IpAddr> {
    s.parse().map_err(|_e| Errno::EINVAL)
}

pub fn in4_addr_netmask_to_prefixlen(addr: Ipv4Addr) -> u8 {
    32 - u32::from(addr).trailing_zeros() as u8
}

/// For example 255.0.0.0 for 8, or `ffff::` for 16.
pub fn in_addr_prefixlen_to_netmask(family: i32, prefixlen: u8) -> Result<IpAddr> {
    match family {
        libc::AF_INET => Ok(IpAddr::V4(in4_mask(prefixlen).into())),
        libc::AF_INET6 => Ok(IpAddr::V6(in6_mask(prefixlen).into())),
        _ => Err(Errno::EAFNOSUPPORT),
    }
}

/// By address class; `ERANGE` for classes D and E.
pub fn in4_addr_default_prefixlen(addr: Ipv4Addr) -> Result<u8> {
    match addr.octets()[0] {
        0..128 => Ok(8),
        128..192 => Ok(16),
        192..224 => Ok(24),
        _ => Err(Errno::ERANGE),
    }
}

pub fn in4_addr_default_subnet_mask(addr: Ipv4Addr) -> Result<Ipv4Addr> {
    in4_addr_default_prefixlen(addr).map(|l| in4_mask(l).into())
}

/// Whether the second network is part of the first.
pub fn in_addr_prefix_covers_full(
    prefix: IpAddr,
    prefixlen: u8,
    address: IpAddr,
    address_prefixlen: u8,
) -> bool {
    prefixlen <= address_prefixlen
        && prefix.is_ipv4() == address.is_ipv4()
        && in_addr_mask(prefix, prefixlen) == in_addr_mask(address, prefixlen)
}

pub fn in_addr_prefix_covers(prefix: IpAddr, prefixlen: u8, address: IpAddr) -> bool {
    in_addr_prefix_covers_full(prefix, prefixlen, address, max_prefixlen(address))
}

pub fn in_addr_parse_prefixlen(family: i32, p: &str) -> Result<u8> {
    let max = match family {
        libc::AF_INET => 32,
        libc::AF_INET6 => 128,
        _ => return Err(Errno::EAFNOSUPPORT),
    };
    let u = safe_atou8(p)?;
    if u > max { Err(Errno::ERANGE) } else { Ok(u) }
}

/// What to do about an address without a prefix length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InAddrPrefixLenMode {
    /// It is a single address.
    Full,
    /// Fail with `ENOANO`.
    Refuse,
}

fn prefix_from_string(
    p: &str,
    mode: InAddrPrefixLenMode,
    parse: impl Fn(&str) -> Result<IpAddr>,
) -> Result<InAddrPrefix> {
    let (address, prefixlen) = p.split_once('/').map_or((p, None), |(a, l)| (a, Some(l)));
    let address = parse(address)?;
    let prefixlen = match (prefixlen, mode) {
        (Some(l), _) => in_addr_parse_prefixlen(in_addr_family(address), l)?,
        (None, InAddrPrefixLenMode::Full) => max_prefixlen(address),
        (None, InAddrPrefixLenMode::Refuse) => return Err(Errno::ENOANO),
    };
    Ok(InAddrPrefix { address, prefixlen })
}

pub fn in_addr_prefix_from_string(p: &str, family: i32) -> Result<InAddrPrefix> {
    prefix_from_string(p, InAddrPrefixLenMode::Full, |s| {
        in_addr_from_string(family, s)
    })
}

pub fn in_addr_prefix_from_string_auto_full(
    p: &str,
    mode: InAddrPrefixLenMode,
) -> Result<InAddrPrefix> {
    prefix_from_string(p, mode, in_addr_from_string_auto)
}

pub fn in_addr_prefix_from_string_auto(p: &str) -> Result<InAddrPrefix> {
    in_addr_prefix_from_string_auto_full(p, InAddrPrefixLenMode::Full)
}

#[cfg(test)]
#[path = "tests/in_addr_util.rs"]
mod tests;
