//! What a DHCPv4 server knows a client by, RFC 2132 section 9.14 and RFC 4361.

use sd_basic::ether_addr_util::{ETH_ALEN, HwAddrData, hw_addr_to_string};
use sd_basic::utf8::utf8_is_printable;
use sd_basic::{Errno, Result};
use sd_varlink::json::{self, DispatchFlags, Value};

use crate::sd_dhcp_duid::DhcpDuid;

pub const MIN_CLIENT_ID_LEN: usize = 2;
/// The RFC has no maximum.
pub const MAX_CLIENT_ID_LEN: usize = 255;

const TYPE_ETHERNET: u8 = 1;
const TYPE_NODE_SPECIFIC: u8 = 255;

pub fn client_id_size_is_valid(size: usize) -> bool {
    (MIN_CLIENT_ID_LEN..=MAX_CLIENT_ID_LEN).contains(&size)
}

/// `sd_dhcp_client_id`. The order is that of `client_id_compare_func()`.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DhcpClientId {
    /// The type and the data, or nothing if it is not set.
    raw: Vec<u8>,
}

impl DhcpClientId {
    pub fn clear(&mut self) {
        self.raw.clear();
    }

    pub fn is_set(&self) -> bool {
        !self.raw.is_empty()
    }

    /// The type and the data. `EINVAL` if it is not set.
    pub fn get(&self) -> Result<(u8, &[u8])> {
        self.raw
            .split_first()
            .map(|(t, data)| (*t, data))
            .ok_or(Errno::EINVAL)
    }

    /// The type along with the data. `EINVAL` if it is not set.
    pub fn get_raw(&self) -> Result<&[u8]> {
        if self.is_set() {
            Ok(&self.raw)
        } else {
            Err(Errno::EINVAL)
        }
    }

    pub fn set(&mut self, id_type: u8, data: &[u8]) -> Result {
        self.set_raw(&[&[id_type], data].concat())
    }

    /// The counterpart of `get_raw()`.
    pub fn set_raw(&mut self, raw: &[u8]) -> Result {
        if !client_id_size_is_valid(raw.len()) {
            return Err(Errno::EINVAL);
        }
        self.raw = raw.to_vec();
        Ok(())
    }

    /// `ESTALE` if the DUID is not set.
    pub fn set_iaid_duid(&mut self, iaid: u32, duid: &DhcpDuid) -> Result {
        let duid = duid.get_raw().ok().ok_or(Errno::ESTALE)?;
        self.set(TYPE_NODE_SPECIFIC, &[&iaid.to_be_bytes(), duid].concat())
    }

    /// `EINVAL` if it is not set.
    pub fn to_string(&self) -> Result<String> {
        let (id_type, data) = self.get()?;
        Ok(match id_type {
            0 => match std::str::from_utf8(data) {
                Ok(s) if utf8_is_printable(s) => s.to_owned(),
                _ => "DATA".into(),
            },
            TYPE_ETHERNET if data.len() == ETH_ALEN => hw_addr_to_string(&HwAddrData::new(data)?),
            TYPE_ETHERNET => "ETHER".into(),
            TYPE_NODE_SPECIFIC => match data.first_chunk() {
                Some(iaid) => format!("IAID:0x{:x}/DUID", u32::from_be_bytes(*iaid)),
                None => "IAID/DUID".into(),
            },
            _ => "ARP/LL".into(),
        })
    }

    pub fn to_string_from_raw(raw: &[u8]) -> Result<String> {
        let mut id = Self::default();
        id.set_raw(raw)?;
        id.to_string()
    }
}

/// `json_dispatch_client_id()`
pub fn dispatch_client_id(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    client_id: &mut DhcpClientId,
) -> Result {
    let mut raw = Vec::new();
    json::dispatch_byte_array(name, v, flags, &mut raw)?;
    client_id.set_raw(&raw).inspect_err(|e| {
        let e = sd_basic::errno::strerror(*e);
        json::json_log(
            flags,
            format_args!("Failed to set DHCP client ID from JSON field '{name}': {e}"),
        );
    })
}
