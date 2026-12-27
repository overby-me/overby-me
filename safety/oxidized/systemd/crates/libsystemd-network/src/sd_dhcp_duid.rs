//! Unique identifiers of DHCP clients and servers, RFC 8415 section 11.

use sd_basic::ether_addr_util::{ETH_ALEN, HwAddrData, INFINIBAND_ALEN};
use sd_basic::hexdecoct::hexmem;
use sd_basic::id128::{Id128, sd_id128_get_machine, sd_id128_get_machine_app_specific};
use sd_basic::siphash24::siphash24;
use sd_basic::time::{USEC_PER_SEC, Usec, usec_sub_unsigned};
use sd_basic::{Errno, Result};
use sd_device::Device;
use sd_net_shared::netif_util::net_get_persistent_name;

use crate::network_common::network_test_mode_enabled;

pub const SD_DUID_TYPE_LLT: u16 = 1;
pub const SD_DUID_TYPE_EN: u16 = 2;
pub const SD_DUID_TYPE_LL: u16 = 3;
pub const SD_DUID_TYPE_UUID: u16 = 4;

const TYPE_SIZE: usize = 2;
pub const MAX_DUID_DATA_LEN: usize = 128;
pub const MAX_DUID_LEN: usize = TYPE_SIZE + MAX_DUID_DATA_LEN;

/// The enterprise number of systemd.
pub const SYSTEMD_PEN: u32 = 43793;

const HASH_KEY: Id128 = Id128::make("80118cc2fe4a03ee3ed60c6f36391409");
const APPLICATION_ID: Id128 = Id128::make("a50ad112bf604577a2fb741ab1955b03");
pub(crate) const TEST_MACHINE_ID: Id128 = Id128::make("0102030405060708090a0b0c0d0e0f10");
/// 2000-01-01 00:00:00 UTC
const USEC_2000: Usec = 946_684_800_000_000;

pub fn duid_type_to_string(duid_type: u16) -> Option<&'static str> {
    match duid_type {
        SD_DUID_TYPE_LLT => Some("DUID-LLT"),
        SD_DUID_TYPE_EN => Some("DUID-EN/Vendor"),
        SD_DUID_TYPE_LL => Some("DUID-LL"),
        SD_DUID_TYPE_UUID => Some("UUID"),
        _ => None,
    }
}

pub fn duid_data_size_is_valid(size: usize) -> bool {
    (1..=MAX_DUID_DATA_LEN).contains(&size)
}

/// `sd_dhcp_duid`
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DhcpDuid {
    /// The type and the data, or nothing if it is not set.
    raw: Vec<u8>,
}

fn verify_hw_addr(hw_addr: &[u8], arp_type: u16) -> Result {
    let expected = match arp_type {
        libc::ARPHRD_ETHER => ETH_ALEN,
        libc::ARPHRD_INFINIBAND => INFINIBAND_ALEN,
        _ => return Err(Errno::EOPNOTSUPP),
    };
    if hw_addr.len() == expected {
        Ok(())
    } else {
        Err(Errno::EINVAL)
    }
}

impl DhcpDuid {
    pub fn clear(&mut self) {
        self.raw.clear();
    }

    pub fn is_set(&self) -> bool {
        !self.raw.is_empty()
    }

    /// The type and the data. `EINVAL` if it is not set.
    pub fn get(&self) -> Result<(u16, &[u8])> {
        let (duid_type, data) = self.raw.split_first_chunk().ok_or(Errno::EINVAL)?;
        Ok((u16::from_be_bytes(*duid_type), data))
    }

    /// The type, in network byte order, along with the data. `EINVAL` if it is not set.
    pub fn get_raw(&self) -> Result<&[u8]> {
        if self.is_set() {
            Ok(&self.raw)
        } else {
            Err(Errno::EINVAL)
        }
    }

    pub fn set(&mut self, duid_type: u16, data: &[u8]) -> Result {
        if !duid_data_size_is_valid(data.len()) {
            return Err(Errno::EINVAL);
        }
        self.raw = [&duid_type.to_be_bytes(), data].concat();
        Ok(())
    }

    /// The counterpart of `get_raw()`.
    pub fn set_raw(&mut self, raw: &[u8]) -> Result {
        if !duid_data_size_is_valid(raw.len().saturating_sub(TYPE_SIZE)) {
            return Err(Errno::EINVAL);
        }
        self.raw = raw.to_vec();
        Ok(())
    }

    /// `arp_type` is one of the `ARPHRD_` constants. `EOPNOTSUPP` for all but Ethernet and InfiniBand.
    pub fn set_llt(&mut self, hw_addr: &[u8], arp_type: u16, usec: Usec) -> Result {
        verify_hw_addr(hw_addr, arp_type)?;
        // The field has 32 bits, but upstream cuts the time off to 16, and changing it would change the identifier.
        let time = (usec_sub_unsigned(usec, USEC_2000) / USEC_PER_SEC) as u16;
        self.set(
            SD_DUID_TYPE_LLT,
            &[
                &arp_type.to_be_bytes(),
                &u32::from(time).to_be_bytes()[..],
                hw_addr,
            ]
            .concat(),
        )
    }

    /// As [`Self::set_llt`], without a time.
    pub fn set_ll(&mut self, hw_addr: &[u8], arp_type: u16) -> Result {
        verify_hw_addr(hw_addr, arp_type)?;
        self.set(
            SD_DUID_TYPE_LL,
            &[&arp_type.to_be_bytes(), hw_addr].concat(),
        )
    }

    /// Made from the ID of the machine.
    pub fn set_en(&mut self) -> Result {
        // Tests want something reproducible.
        self.set_en_for(if network_test_mode_enabled() {
            TEST_MACHINE_ID
        } else {
            sd_id128_get_machine()?
        })
    }

    pub(crate) fn set_en_for(&mut self, machine_id: Id128) -> Result {
        // A hash, as the ID itself is not to be known to others.
        let hash = siphash24(machine_id.bytes, &HASH_KEY.bytes);
        self.set(
            SD_DUID_TYPE_EN,
            &[&SYSTEMD_PEN.to_be_bytes()[..], &hash.to_le_bytes()].concat(),
        )
    }

    pub fn set_uuid(&mut self) -> Result {
        let id = sd_id128_get_machine_app_specific(APPLICATION_ID)?;
        self.set(SD_DUID_TYPE_UUID, &id.bytes)
    }

    /// `EINVAL` if it is not set.
    pub fn to_string(&self) -> Result<String> {
        let (duid_type, data) = self.get()?;
        dhcp_duid_to_string_internal(duid_type, data)
    }
}

pub fn dhcp_duid_to_string_internal(duid_type: u16, data: &[u8]) -> Result<String> {
    if !duid_data_size_is_valid(data.len()) {
        return Err(Errno::EINVAL);
    }
    let x = hexmem(data);
    Ok(match duid_type_to_string(duid_type) {
        Some(t) => format!("{t}:{x}"),
        // The byte order is upstream's.
        None => format!("{:04x}:{x}", duid_type.to_be()),
    })
}

/// A number for an interface, from its persistent name, or its address if it has none. The bytes of the result as they are in memory
/// are what goes into packets.
pub fn dhcp_identifier_set_iaid(
    dev: Option<&Device>,
    hw_addr: &HwAddrData,
    legacy_unstable_byteorder: bool,
) -> u32 {
    let id = match dev.and_then(net_get_persistent_name) {
        Some(name) => siphash24(name, &HASH_KEY.bytes),
        None => siphash24(hw_addr.bytes(), &HASH_KEY.bytes),
    };
    let id32 = id as u32 ^ (id >> 32) as u32;
    // The result used to depend on the byte order of the machine by mistake. The fixed one is what little endian machines had.
    if legacy_unstable_byteorder {
        id32.swap_bytes()
    } else {
        u32::from_be(id32)
    }
}
