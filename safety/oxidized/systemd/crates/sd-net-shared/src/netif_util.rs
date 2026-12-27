//! `netif-util.c`: names and hardware addresses for network interfaces.

use sd_basic::ether_addr_util::{
    ETH_ALEN, EtherAddr, HwAddrData, INFINIBAND_ALEN, ether_addr_is_broadcast, ether_addr_is_local,
    ether_addr_is_multicast, ether_addr_is_null, ether_addr_mark_random,
};
use sd_basic::hexdecoct::urlsafe_base64char;
use sd_basic::id128::{Id128, sd_id128_get_machine};
use sd_basic::memory_util::memeqzero;
use sd_basic::siphash24::siphash24;
use sd_basic::string_util::strna;
use sd_basic::{Errno, Result, log_warning};
use sd_device::{Device, log_device_debug};

use crate::arphrd_util::{arphrd_to_hw_addr_len, arphrd_to_name};
use crate::netif_naming_scheme::{NamingSchemeFlags, naming_scheme_has};

const SHORTEN_IFNAME_HASH_KEY: Id128 = Id128::make("e190a404a8ef4b518cccc33a9f11fca2");

/// For hardware addresses made up by udev, and the seed of IPv4LL in networkd.
const HASH_KEY: Id128 = Id128::make("d31e48fa90fe4b4c9dafd5d7a1b12e8a");

/// `IF_OPER_UNKNOWN` and `IF_OPER_UP` of linux/if.h
const IF_OPER_UNKNOWN: u8 = 0;
const IF_OPER_UP: u8 = 6;

/// See Documentation/networking/operstates.txt of the kernel.
pub fn netif_has_carrier(operstate: u8, flags: u32) -> bool {
    const UP: u32 = (libc::IFF_LOWER_UP | libc::IFF_RUNNING) as u32;
    const DORMANT: u32 = libc::IFF_DORMANT as u32;
    match operstate {
        IF_OPER_UP => true,
        // Not implemented by the driver, maybe.
        IF_OPER_UNKNOWN => flags & UP == UP && flags & DORMANT == 0,
        _ => false,
    }
}

/// What Type= is compared with.
pub fn net_get_type_string(device: Option<&Device>, iftype: u16) -> Option<String> {
    device
        .and_then(|d| d.devtype().ok())
        .filter(|t| !t.is_empty())
        .or_else(|| arphrd_to_name(iftype).map(str::to_ascii_lowercase))
}

/// Something that is always the same for this device, on this machine.
pub fn net_get_persistent_name(device: &Device) -> Option<String> {
    [
        "ID_NET_NAME_ONBOARD",
        "ID_NET_NAME_SLOT",
        "ID_NET_NAME_PATH",
        "ID_NET_NAME_MAC",
    ]
    .into_iter()
    .find_map(|field| device.property_value(field).ok())
}

/// A number that depends on the device and the machine. Without other information about the device its name is used,
/// if `use_sysname`.
pub fn net_get_unique_predictable_data(device: &Device, use_sysname: bool) -> Result<u64> {
    let name =
        net_get_persistent_name(device).or_else(|| device.sysname().ok().filter(|_| use_sysname));
    let Some(name) = name else {
        log_device_debug!(device, "No stable identifying information found");
        return Err(Errno::ENODATA);
    };
    log_device_debug!(device, "Using \"{name}\" as stable identifying information");
    net_get_unique_predictable_data_from_name(&name, HASH_KEY)
}

fn hash_with_machine_id(parts: &[&[u8]], key: Id128) -> Result<u64> {
    let machine = sd_id128_get_machine()?;
    let v = [&[machine.bytes.as_slice()], parts].concat().concat();
    // In little endian, so that everybody has the same when it is used as bytes.
    Ok(siphash24(v, &key.bytes).to_le())
}

pub fn net_get_unique_predictable_data_from_name(name: &str, key: Id128) -> Result<u64> {
    hash_with_machine_id(&[name.as_bytes()], key)
}

struct Link<'a> {
    ifname: &'a str,
}

/// Whether the kernel would take the address for this type of interface. Corrects what can be corrected.
/// Complains if the address was configured, `is_static`. `ib_hw_addr` is the current address or that of the parent,
/// for Infiniband.
pub fn net_verify_hardware_address(
    ifname: &str,
    is_static: bool,
    iftype: u16,
    ib_hw_addr: &HwAddrData,
    new_hw_addr: &mut HwAddrData,
) -> Result {
    let link = Link { ifname };
    macro_rules! warn {
        ($($arg:tt)+) => { if is_static { crate::log_link_warning!(link, $($arg)+) } };
    }

    let mut bytes = new_hw_addr.bytes().to_vec();
    if bytes.is_empty() {
        return Ok(());
    }
    let expected = arphrd_to_hw_addr_len(iftype);
    if bytes.len() != expected {
        warn!(
            "Specified MAC address with invalid length ({}, expected {expected}), refusing.",
            bytes.len()
        );
        return Err(Errno::EINVAL);
    }

    match iftype {
        libc::ARPHRD_ETHER => {
            // See eth_random_addr() in the kernel.
            let ether = new_hw_addr.ether().ok_or(Errno::EINVAL)?;
            if ether_addr_is_null(&ether) {
                warn!("Specified MAC address is null, refusing.");
                return Err(Errno::EINVAL);
            }
            if ether_addr_is_broadcast(&ether) {
                warn!("Specified MAC address is broadcast, refusing.");
                return Err(Errno::EINVAL);
            }
            if ether_addr_is_multicast(&ether) {
                warn!("Specified MAC address has the multicast bit set, clearing the bit.");
                bytes[0] &= 0xfe;
            }
            if !is_static && !ether_addr_is_local(&ether) {
                bytes[0] |= 0x02;
            }
        }
        libc::ARPHRD_INFINIBAND => {
            // See ipoib_check_lladdr() in the kernel.
            const FIXED: usize = INFINIBAND_ALEN - 8;
            let ib = ib_hw_addr.bytes().get(..FIXED).ok_or(Errno::EINVAL)?;
            if !memeqzero(&bytes[..FIXED]) || bytes[..FIXED] != *ib {
                warn!(
                    "Only the last 8 bytes of the InifniBand MAC address can be changed, ignoring the first 12 bytes."
                );
            }
            if memeqzero(&bytes[FIXED..]) {
                warn!("The last 8 bytes of the InfiniBand MAC address cannot be null, refusing.");
                return Err(Errno::EINVAL);
            }
            bytes[..FIXED].copy_from_slice(ib);
        }
        _ => {
            warn!(
                "Unsupported interface type {}{iftype} to set MAC address, refusing.",
                strna(arphrd_to_name(iftype))
            );
            return Err(Errno::EINVAL);
        }
    }
    *new_hw_addr = HwAddrData::new(&bytes)?;
    Ok(())
}

/// An address that depends on this machine, the name of the container, and `idx` if there are several.
pub fn net_generate_mac(machine_name: &str, hash_key: Id128, idx: u64) -> Result<EtherAddr> {
    let idx = idx.to_le_bytes();
    let idx: &[u8] = if idx == [0; 8] { &[] } else { &idx };
    let result = hash_with_machine_id(&[machine_name.as_bytes(), idx], hash_key)?.to_ne_bytes();
    let mut mac = [0; ETH_ALEN];
    mac.copy_from_slice(&result[..ETH_ALEN]);
    ether_addr_mark_random(&mut mac);
    Ok(mac)
}

/// Returns another name if it is too long. With `check_naming_scheme` that may be a truncated one.
pub fn net_shorten_ifname(ifname: &str, check_naming_scheme: bool) -> Option<String> {
    if ifname.len() < libc::IFNAMSIZ {
        return None;
    }
    let cut = |n: usize| ifname.bytes().take(n).collect::<Vec<_>>();
    let new_ifname =
        if !check_naming_scheme || naming_scheme_has(NamingSchemeFlags::NSPAWN_LONG_HASH) {
            let h = siphash24(ifname, &SHORTEN_IFNAME_HASH_KEY.bytes);
            // The last four characters are 24 bits of the hash.
            let mut name = cut(libc::IFNAMSIZ - 5);
            name.extend([18, 12, 6, 0].map(|shift| urlsafe_base64char((h >> shift) as u8)));
            name
        } else {
            cut(libc::IFNAMSIZ - 1)
        };
    let new_ifname = String::from_utf8_lossy(&new_ifname).into_owned();
    log_warning!(
        "Network interface name '{ifname}' has been changed to '{new_ifname}' to fit length constraints."
    );
    Some(new_ifname)
}
