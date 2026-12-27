//! The private networks that null addresses are taken from.

use sd_basic::in_addr_util::{
    in_addr_family, in_addr_prefix_intersect, in_addr_prefix_to_string, in_addr_random_prefix,
};

use crate::networkd_address::Address;
use crate::prelude::*;

const RANDOM_PREFIX_TRIAL_MAX: u32 = 1024;

pub struct AddressPool {
    pub in_addr: IpAddr,
    pub prefixlen: u8,
}

pub fn address_pool_setup_default(m: &mut Manager) {
    m.address_pools.extend([
        AddressPool {
            in_addr: Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 0).into(),
            prefixlen: 8,
        },
        AddressPool {
            in_addr: Ipv4Addr::new(192, 168, 0, 0).into(),
            prefixlen: 16,
        },
        AddressPool {
            in_addr: Ipv4Addr::new(172, 16, 0, 0).into(),
            prefixlen: 12,
        },
        AddressPool {
            in_addr: Ipv4Addr::new(10, 0, 0, 0).into(),
            prefixlen: 8,
        },
    ]);
}

/// By an address of a link, by one that is only configured so far, or by one that is requested.
fn prefix_is_taken(m: &Manager, u: IpAddr, prefixlen: u8) -> bool {
    let intersects = |a: &Address| {
        a.family == in_addr_family(u)
            && in_addr_prefix_intersect(u, prefixlen.into(), a.in_addr, a.prefixlen.get().into())
    };

    m.links_by_index
        .values()
        .any(|l| l.addresses_set.borrow().iter().any(|a| intersects(a)))
        || m.networks
            .values()
            .any(|n| n.addresses_by_section.values().any(|a| intersects(a)))
        || m.request_queue
            .iter()
            .any(|req| matches!(&req.object, RequestObject::Address(a) if intersects(a)))
}

fn address_pool_acquire_one(m: &Manager, p: &AddressPool, prefixlen: u8) -> Result<Option<IpAddr>> {
    if p.prefixlen >= prefixlen {
        return Ok(None);
    }
    for _ in 0..RANDOM_PREFIX_TRIAL_MAX {
        let u = in_addr_random_prefix(p.in_addr, p.prefixlen.into(), prefixlen.into())?;
        if !prefix_is_taken(m, u, prefixlen) {
            log_debug!(
                "Found range {}",
                in_addr_prefix_to_string(u, prefixlen.into())
            );
            return Ok(Some(u));
        }
    }
    Ok(None)
}

/// `None` if all are in use.
pub fn address_pool_acquire(m: &Manager, family: i32, prefixlen: u8) -> Result<Option<IpAddr>> {
    for p in m
        .address_pools
        .iter()
        .filter(|p| p.in_addr.is_ipv4() == (family == AF_INET))
    {
        if let Some(u) = address_pool_acquire_one(m, p, prefixlen)? {
            return Ok(Some(u));
        }
    }
    Ok(None)
}

#[cfg(test)]
#[path = "tests/networkd_address_pool.rs"]
mod tests;
