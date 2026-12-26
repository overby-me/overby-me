use crate::hexdecoct::unhexchar;
use crate::in_addr_util::{in_addr_from_string, in_addr_from_string_auto};
use crate::{Errno, Result};
use std::net::IpAddr;

pub const ETH_ALEN: usize = 6;
pub const INFINIBAND_ALEN: usize = 20;
/// The kernel's `MAX_ADDR_LEN`.
pub const HW_ADDR_MAX_SIZE: usize = 32;

pub type EtherAddr = [u8; ETH_ALEN];

pub const ETHER_ADDR_NULL: EtherAddr = [0; ETH_ALEN];

/// A hardware address of any kind of interface; for tunnels these are IP addresses.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HwAddrData {
    bytes: Vec<u8>,
}

impl HwAddrData {
    /// `hw_addr_set()`; `EINVAL` if it is too long for an address.
    pub fn new(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > HW_ADDR_MAX_SIZE {
            Err(Errno::EINVAL)
        } else {
            Ok(Self {
                bytes: bytes.to_vec(),
            })
        }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn ether(&self) -> Option<EtherAddr> {
        self.bytes.as_slice().try_into().ok()
    }
}

impl From<IpAddr> for HwAddrData {
    fn from(a: IpAddr) -> Self {
        let bytes = match a {
            IpAddr::V4(a) => a.octets().to_vec(),
            IpAddr::V6(a) => a.octets().to_vec(),
        };
        Self { bytes }
    }
}

pub fn hw_addr_to_string(addr: &HwAddrData) -> String {
    hw_addr_to_string_full(addr, true)
}

pub fn hw_addr_to_string_full(addr: &HwAddrData, colon: bool) -> String {
    let octets: Vec<String> = addr.bytes.iter().map(|b| format!("{b:02x}")).collect();
    octets.join(if colon { ":" } else { "" })
}

pub fn hw_addr_is_null(addr: &HwAddrData) -> bool {
    addr.bytes.iter().all(|b| *b == 0)
}

/// Whether an interface of that type, one of the `ARPHRD_` constants, can have the address.
pub fn hw_addr_is_valid(addr: &HwAddrData, iftype: u16) -> bool {
    match iftype {
        libc::ARPHRD_ETHER => addr
            .ether()
            .is_some_and(|a| a != ETHER_ADDR_NULL && !ether_addr_is_broadcast(&a)),
        libc::ARPHRD_INFINIBAND => {
            addr.bytes.len() == INFINIBAND_ALEN
                && addr.bytes[INFINIBAND_ALEN - 8..].iter().any(|b| *b != 0)
        }
        _ => false,
    }
}

/// Sets the default for the type of interface unless there is an address already.
pub fn hw_addr_ensure_broadcast(bcast_addr: &mut HwAddrData, arp_type: u16) -> Result {
    if !hw_addr_is_null(bcast_addr) {
        return Ok(());
    }
    bcast_addr.bytes = match arp_type {
        libc::ARPHRD_ETHER => vec![0xff; ETH_ALEN],
        libc::ARPHRD_INFINIBAND => {
            let mut a = vec![0; INFINIBAND_ALEN];
            a[1..8].copy_from_slice(&[0xff, 0xff, 0xff, 0xff, 0x12, 0x40, 0x1b]);
            a[16..].fill(0xff);
            a
        }
        _ => return Err(Errno::EAFNOSUPPORT),
    };
    Ok(())
}

pub fn ether_addr_to_string(addr: &EtherAddr) -> String {
    hw_addr_to_string(&HwAddrData {
        bytes: addr.to_vec(),
    })
}

pub fn ether_addr_is_null(addr: &EtherAddr) -> bool {
    *addr == ETHER_ADDR_NULL
}

pub fn ether_addr_is_broadcast(addr: &EtherAddr) -> bool {
    *addr == [0xff; ETH_ALEN]
}

pub fn ether_addr_is_multicast(addr: &EtherAddr) -> bool {
    addr[0] & 0x01 != 0
}

pub fn ether_addr_is_unicast(addr: &EtherAddr) -> bool {
    !ether_addr_is_multicast(addr)
}

/// Assigned locally rather than by the manufacturer.
pub fn ether_addr_is_local(addr: &EtherAddr) -> bool {
    addr[0] & 0x02 != 0
}

pub fn ether_addr_is_global(addr: &EtherAddr) -> bool {
    !ether_addr_is_local(addr)
}

/// Makes a random address a valid one: unicast and locally assigned.
pub fn ether_addr_mark_random(addr: &mut EtherAddr) {
    addr[0] = addr[0] & 0xfe | 0x02;
}

/// Which lengths [`parse_hw_addr_full`] accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HwAddrLength {
    /// 4 (IPv4), 6 (Ethernet), 16 (IPv6), or 20 (InfiniBand).
    Known,
    /// Any, but there has to be a separator.
    Any,
    Exactly(usize),
}

/// `xx:yy:zz`, `xx-yy-zz` or `xxyy.zzaa`, or an IP address if the length is right for that.
pub fn parse_hw_addr_full(s: &str, expected: HwAddrLength) -> Result<HwAddrData> {
    let ip = match expected {
        HwAddrLength::Known => in_addr_from_string_auto(s).ok(),
        HwAddrLength::Exactly(4) => in_addr_from_string(libc::AF_INET, s).ok(),
        HwAddrLength::Exactly(16) => in_addr_from_string(libc::AF_INET6, s).ok(),
        _ => None,
    };
    if let Some(ip) = ip {
        return Ok(ip.into());
    }
    let max_len = match expected {
        HwAddrLength::Known => INFINIBAND_ALEN,
        HwAddrLength::Any => HW_ADDR_MAX_SIZE,
        HwAddrLength::Exactly(n) => n,
    };
    let sep = s
        .bytes()
        .find(|c| !c.is_ascii_hexdigit())
        .ok_or(Errno::EINVAL)?;
    let field_size = match sep {
        b'.' => 2,
        b':' | b'-' => 1,
        _ => return Err(Errno::EINVAL),
    };
    if max_len % field_size != 0 {
        return Err(Errno::EINVAL);
    }

    let mut bytes = Vec::new();
    for field in s.as_bytes().split(|c| *c == sep) {
        if field.is_empty() || field.len() > field_size * 2 || bytes.len() >= max_len {
            return Err(Errno::EINVAL);
        }
        let mut data = 0u16;
        for c in field {
            data = data << 4 | u16::from(unhexchar(*c).ok_or(Errno::EINVAL)?);
        }
        bytes.extend_from_slice(&data.to_be_bytes()[2 - field_size..]);
    }
    let acceptable = match expected {
        HwAddrLength::Known => matches!(bytes.len(), 4 | 16 | ETH_ALEN | INFINIBAND_ALEN),
        HwAddrLength::Any => true,
        HwAddrLength::Exactly(n) => bytes.len() == n,
    };
    if acceptable {
        Ok(HwAddrData { bytes })
    } else {
        Err(Errno::EINVAL)
    }
}

pub fn parse_hw_addr(s: &str) -> Result<HwAddrData> {
    parse_hw_addr_full(s, HwAddrLength::Known)
}

pub fn parse_ether_addr(s: &str) -> Result<EtherAddr> {
    parse_hw_addr_full(s, HwAddrLength::Exactly(ETH_ALEN))?
        .ether()
        .ok_or(Errno::EINVAL)
}

#[cfg(test)]
#[path = "tests/ether_addr_util.rs"]
mod tests;
