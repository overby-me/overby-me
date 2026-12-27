//! `netdev/netdev-util.c`, and what the parsers of several kinds have in common.

use sd_basic::conf_parser::config_parse_unsigned_bounded;
use sd_basic::in_addr_util::{in_addr_is_link_local, in_addr_is_null};
use sd_basic::string_table;

use crate::networkd_address::address_is_ready;
use crate::networkd_link::link_is_ready_to_configure;
use crate::prelude::*;

string_table! {
    /// Where the local address of a tunnel is from.
    pub enum NetDevLocalAddressType {
        Ipv4LL = "ipv4_link_local",
        Ipv6LL = "ipv6_link_local",
        Dhcp4 = "dhcp4",
        Dhcp6 = "dhcp6",
        Slaac = "slaac",
        DhcpPd = "dhcp_pd",
    }
}

impl NetDevLocalAddressType {
    pub fn family(self) -> i32 {
        match self {
            Self::Ipv4LL | Self::Dhcp4 => AF_INET,
            Self::Ipv6LL | Self::Dhcp6 | Self::Slaac | Self::DhcpPd => AF_INET6,
        }
    }
}

/// The first address of this type. EBUSY if the link is not ready, ENXIO if there is none.
pub fn link_get_local_address(
    m: &Manager,
    link: &Rc<Link>,
    address_type: NetDevLocalAddressType,
) -> Result<IpAddr> {
    if !link_is_ready_to_configure(m, link, false) {
        return Err(Errno::EBUSY);
    }
    let addresses = link.addresses_set.borrow();
    addresses
        .iter()
        .find(|a| {
            address_is_ready(link, a)
                && a.family == address_type.family()
                && a.in_addr_peer.get().is_none_or(in_addr_is_null)
                && match address_type {
                    NetDevLocalAddressType::Ipv4LL => a.source.get() == NetworkConfigSource::Ipv4LL,
                    NetDevLocalAddressType::Ipv6LL => in_addr_is_link_local(a.in_addr),
                    NetDevLocalAddressType::Dhcp4 => a.source.get() == NetworkConfigSource::Dhcp4,
                    NetDevLocalAddressType::Dhcp6 => a.source.get() == NetworkConfigSource::Dhcp6,
                    NetDevLocalAddressType::Slaac => a.source.get() == NetworkConfigSource::NDisc,
                    NetDevLocalAddressType::DhcpPd => a.source.get() == NetworkConfigSource::DhcpPd,
                }
        })
        .map(|a| a.in_addr)
        .ok_or(Errno::ENXIO)
}

/// `config_parse_uint8_bounded()` and its siblings, which ignore bad values. Returns whether the value was set.
pub fn config_parse_bounded<T: Into<u32> + TryFrom<u32>>(
    c: &ParseContext<'_>,
    min: T,
    max: T,
    data: &mut T,
) -> Result<bool> {
    let mut v = 0;
    if !config_parse_unsigned_bounded(c, min.into(), max.into(), true, &mut v)? {
        return Ok(false);
    }
    *data = T::try_from(v).ok().ok_or(Errno::ERANGE)?;
    Ok(true)
}
