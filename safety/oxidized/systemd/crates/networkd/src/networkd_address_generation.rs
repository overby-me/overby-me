//! Makes IPv6 addresses from a prefix, as Token= says.

use sd_basic::conf_log_errno_field;
use sd_basic::ether_addr_util::{HW_ADDR_MAX_SIZE, INFINIBAND_ALEN};
use sd_basic::id128::{Id128, id128_from_string_nonzero, sd_id128_get_machine_app_specific};
use sd_basic::in_addr_util::in_addr_prefix_covers;
use sd_basic::siphash24::Siphash;
use sd_basic::string_util::strna;
use sd_net_shared::arphrd_util::arphrd_to_name;
use sd_netlink::linux::{ARPHRD_ETHER, ARPHRD_INFINIBAND};

use crate::networkd_address::Address;
use crate::prelude::*;

const DAD_CONFLICTS_IDGEN_RETRIES_RFC7217: u8 = 3;

/// From <https://www.iana.org/assignments/ipv6-interface-ids/ipv6-interface-ids.xml>: subnet-router anycast addresses, reserved
/// interface identifiers and reserved subnet anycast addresses.
const RESERVED: [(Ipv6Addr, u8); 3] = [
    (Ipv6Addr::UNSPECIFIED, 64),
    (Ipv6Addr::new(0x0200, 0x5eff, 0xfe00, 0, 0, 0, 0, 0), 40),
    (
        Ipv6Addr::new(0xfdff, 0xffff, 0xffff, 0xff80, 0, 0, 0, 0),
        57,
    ),
];

const DHCP_PD_APP_ID: Id128 = Id128::make("fbb937ca4aed4a4db0707faa71c0c985");
const NDISC_APP_ID: Id128 = Id128::make("13ac81a7d53f497892795d0c293abc7e");
const RADV_APP_ID: Id128 = Id128::make("1f1e90c85c784fdc8e612d590d53c125");

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AddressGenerationType {
    Eui64,
    Static,
    PrefixStable,
}

/// How to make addresses from a prefix.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Ipv6Token {
    pub generation_type: AddressGenerationType,
    /// The second half of the addresses if they are static, or the only prefix that the token is for.
    pub address: Ipv6Addr,
    pub secret_key: Id128,
}

fn in6_addr_mask(a: Ipv6Addr, prefixlen: u8) -> Ipv6Addr {
    let host = u128::MAX.checked_shr(prefixlen.into()).unwrap_or(0);
    Ipv6Addr::from_bits(a.to_bits() & !host)
}

/// The first half of the one, the second half of the other.
fn combine(prefix: Ipv6Addr, interface: u64) -> Ipv6Addr {
    Ipv6Addr::from_bits(in6_addr_mask(prefix, 64).to_bits() | u128::from(interface))
}

/// With zeros behind the address.
fn hw_addr_octets(link: &Link) -> [u8; HW_ADDR_MAX_SIZE] {
    let mut octets = [0; HW_ADDR_MAX_SIZE];
    for (to, from) in octets.iter_mut().zip(link.hw_addr.borrow().bytes()) {
        *to = *from;
    }
    octets
}

/// The last half is all of the address that does not change.
fn infiniband_octets(link: &Link) -> [u8; 8] {
    let octets = hw_addr_octets(link);
    std::array::from_fn(|i| octets[INFINIBAND_ALEN - 8 + i])
}

fn generate_eui64_address(link: &Link, prefix: Ipv6Addr) -> Result<Ipv6Addr> {
    let mut interface = match link.iftype {
        // RFC 4391 section 8.
        ARPHRD_INFINIBAND => infiniband_octets(link),
        // RFC 4291 section 2.5.1.
        ARPHRD_ETHER => {
            let [a, b, c, d, e, f, ..] = hw_addr_octets(link);
            [a, b, c, 0xff, 0xfe, d, e, f]
        }
        iftype => {
            log_link_debug!(
                link,
                "Token=eui64 is not supported for interface type {}, ignoring.",
                strna(arphrd_to_name(iftype))
            );
            return Err(Errno::EINVAL);
        }
    };
    interface[0] ^= 1 << 1;
    Ok(combine(prefix, u64::from_be_bytes(interface)))
}

fn stable_private_address_is_valid(addr: Ipv6Addr) -> bool {
    !RESERVED.iter().any(|(reserved, prefixlen)| {
        in_addr_prefix_covers((*reserved).into(), *prefixlen, addr.into())
    })
}

/// RFC 7217 section 5.1: RID = F(Prefix, Net_Iface, Network_ID, DAD_Counter, secret_key)
fn generate_stable_private_address_one(
    link: &Link,
    secret_key: Id128,
    prefix: Ipv6Addr,
    dad_counter: u8,
) -> Ipv6Addr {
    let mut state = Siphash::new(&secret_key.bytes);
    state.compress(&prefix.octets()[..8]);
    state.compress_string(&link.ifname());
    if link.iftype == ARPHRD_INFINIBAND {
        state.compress(infiniband_octets(link));
    } else {
        state.compress(link.hw_addr.borrow().bytes());
    }
    if let Some(ssid) = &*link.ssid.borrow() {
        state.compress_string(ssid);
    }
    state.compress_byte(dad_counter);
    combine(prefix, u64::from_be_bytes(state.finalize().to_le_bytes()))
}

/// If there is a `previous` address, which was in use already, this is the next one. EADDRNOTAVAIL if that is none of ours,
/// EADDRINUSE if there are no more.
fn generate_stable_private_address(
    link: &Link,
    app_id: Id128,
    secret_key: Id128,
    prefix: Ipv6Addr,
    previous: Option<Ipv6Addr>,
) -> Result<Ipv6Addr> {
    let secret_key = if secret_key.is_null() {
        sd_id128_get_machine_app_specific(app_id).map_err(|e| {
            log_link_debug_errno!(
                link,
                e,
                "Failed to generate secret key for IPv6 stable private address"
            )
        })?
    } else {
        secret_key
    };

    // Whether an address is in use is not known here, the counter only skips those that are invalid or were rejected.
    let mut found = previous.is_none();
    for dad_counter in 0..DAD_CONFLICTS_IDGEN_RETRIES_RFC7217 {
        let addr = generate_stable_private_address_one(link, secret_key, prefix, dad_counter);
        if !stable_private_address_is_valid(addr) {
            continue;
        }
        if found {
            return Ok(addr);
        }
        found = previous == Some(addr);
    }
    if !found {
        return Err(Errno::EADDRNOTAVAIL);
    }
    log_link_debug!(link, "Failed to generate stable private address.");
    Err(Errno::EADDRINUSE)
}

/// The addresses, with how each was made.
fn generate_addresses(
    link: &Link,
    tokens: &IndexSet<Rc<Ipv6Token>>,
    app_id: Id128,
    prefix: Ipv6Addr,
    prefixlen: u8,
) -> Result<IndexMap<Ipv6Addr, Rc<Ipv6Token>>> {
    let masked = in6_addr_mask(prefix, prefixlen);
    let mut tokens_by_address = IndexMap::new();

    for token in tokens {
        let address = match token.generation_type {
            AddressGenerationType::Eui64 => generate_eui64_address(link, masked),
            AddressGenerationType::Static => Ok(combine(masked, token.address.to_bits() as u64)),
            AddressGenerationType::PrefixStable => {
                if !token.address.is_unspecified() && token.address != masked {
                    continue;
                }
                generate_stable_private_address(link, app_id, token.secret_key, masked, None)
            }
        };
        if let Ok(address) = address {
            tokens_by_address
                .entry(address)
                .or_insert_with(|| Rc::clone(token));
        }
    }

    if tokens_by_address.is_empty() {
        let (generation_type, address) = if matches!(link.iftype, ARPHRD_ETHER | ARPHRD_INFINIBAND)
        {
            (
                AddressGenerationType::Eui64,
                generate_eui64_address(link, masked)?,
            )
        } else {
            let address = generate_stable_private_address(link, app_id, Id128::NULL, masked, None)?;
            (AddressGenerationType::PrefixStable, address)
        };
        let token = Ipv6Token {
            generation_type,
            address: Ipv6Addr::UNSPECIFIED,
            secret_key: Id128::NULL,
        };
        tokens_by_address.insert(address, Rc::new(token));
    }
    Ok(tokens_by_address)
}

pub fn dhcp_pd_generate_addresses(
    link: &Link,
    prefix: Ipv6Addr,
) -> Result<IndexMap<Ipv6Addr, Rc<Ipv6Token>>> {
    let network = link.network().ok_or(Errno::EINVAL)?;
    generate_addresses(link, &network.dhcp_pd_tokens, DHCP_PD_APP_ID, prefix, 64)
}

pub fn ndisc_generate_addresses(
    link: &Link,
    prefix: Ipv6Addr,
    prefixlen: u8,
) -> Result<IndexMap<Ipv6Addr, Rc<Ipv6Token>>> {
    let network = link.network().ok_or(Errno::EINVAL)?;
    generate_addresses(link, &network.ndisc_tokens, NDISC_APP_ID, prefix, prefixlen)
}

pub fn radv_generate_addresses(
    link: &Link,
    tokens: &IndexSet<Rc<Ipv6Token>>,
    prefix: Ipv6Addr,
    prefixlen: u8,
) -> Result<IndexMap<Ipv6Addr, Rc<Ipv6Token>>> {
    generate_addresses(link, tokens, RADV_APP_ID, prefix, prefixlen)
}

/// Another address after a conflict. False if this one is not of the kind that there are others of.
pub fn regenerate_address(address: &mut Address, link: &Link) -> Result<bool> {
    let secret_key = match &*address.token.borrow() {
        Some(token) if token.generation_type == AddressGenerationType::PrefixStable => {
            token.secret_key
        }
        _ => return Ok(false),
    };
    let app_id = match address.source.get() {
        NetworkConfigSource::Static => RADV_APP_ID,
        NetworkConfigSource::DhcpPd => DHCP_PD_APP_ID,
        NetworkConfigSource::NDisc => NDISC_APP_ID,
        _ => return Err(Errno::EINVAL),
    };
    let IpAddr::V6(previous) = address.in_addr else {
        return Err(Errno::EINVAL);
    };
    let masked = in6_addr_mask(previous, address.prefixlen.get());
    address.in_addr =
        generate_stable_private_address(link, app_id, secret_key, masked, Some(previous))?.into();
    Ok(true)
}

pub fn config_parse_address_generation_type(
    c: &ParseContext<'_>,
    tokens: &mut IndexSet<Rc<Ipv6Token>>,
) -> Result<bool> {
    let ParseContext { lvalue, rvalue, .. } = *c;
    if rvalue.is_empty() {
        tokens.clear();
        return Ok(true);
    }

    let mut secret_key = Id128::NULL;
    let (generation_type, addr) = if let Some(rest) = rvalue.strip_prefix("prefixstable") {
        let (addr, key) = if rest.is_empty() {
            (None, None)
        } else if let Some(rest) = rest.strip_prefix(':') {
            rest.split_once(',')
                .map_or((Some(rest), None), |(addr, key)| (Some(addr), Some(key)))
        } else if let Some(key) = rest.strip_prefix(',') {
            (None, Some(key))
        } else {
            conf_log!(
                c,
                LOG_WARNING,
                "Invalid IPv6 token mode in {lvalue}=, ignoring assignment: {rvalue}"
            );
            return Ok(false);
        };
        if let Some(key) = key {
            secret_key = match id128_from_string_nonzero(key) {
                Ok(key) => key,
                Err(e) => {
                    let why = if e == Errno::ENXIO {
                        format!("Secret key in {lvalue}= cannot be null")
                    } else {
                        format!("Failed to parse secret key in {lvalue}=")
                    };
                    conf_log!(c, LOG_WARNING, "{why}, ignoring assignment: {rvalue}");
                    return Ok(false);
                }
            };
        }
        (AddressGenerationType::PrefixStable, addr)
    } else if rvalue == "eui64" {
        (AddressGenerationType::Eui64, None)
    } else {
        (
            AddressGenerationType::Static,
            Some(rvalue.strip_prefix("static:").unwrap_or(rvalue)),
        )
    };

    let address = match addr.map(str::parse::<Ipv6Addr>) {
        None => Ipv6Addr::UNSPECIFIED,
        Some(Ok(address)) => address,
        Some(Err(_)) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                Errno::EINVAL,
                "Failed to parse IP address in {lvalue}=, ignoring assignment: {rvalue}"
            );
            return Ok(false);
        }
    };
    let address = match generation_type {
        AddressGenerationType::Eui64 => address,
        AddressGenerationType::Static => {
            let interface = combine(Ipv6Addr::UNSPECIFIED, address.to_bits() as u64);
            if interface.is_unspecified() {
                conf_log!(
                    c,
                    LOG_WARNING,
                    "IPv6 address in {lvalue}= cannot be the ANY address, ignoring assignment: {rvalue}"
                );
                return Ok(false);
            }
            interface
        }
        AddressGenerationType::PrefixStable => in6_addr_mask(address, 64),
    };

    tokens.insert(Rc::new(Ipv6Token {
        generation_type,
        address,
        secret_key,
    }));
    Ok(true)
}

#[cfg(test)]
#[path = "tests/networkd_address_generation.rs"]
mod tests;
