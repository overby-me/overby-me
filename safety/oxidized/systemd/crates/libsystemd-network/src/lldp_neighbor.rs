//! What a neighbor tells about itself.

use std::cell::Cell;
use std::net::IpAddr;

use sd_basic::escape::cescape;
use sd_basic::ether_addr_util::{EtherAddr, ether_addr_to_string};
use sd_basic::hexdecoct::hexmem;
use sd_basic::in_addr_util::in_addr_to_string;
use sd_basic::time::{TripleTimestamp, USEC_PER_SEC, Usec, now, timestamp_is_set, usec_add};
use sd_basic::{Errno, Result, log_debug};
use sd_varlink::json::{Builder, Value};

use crate::icmp6_packet::triple_timestamp_get;
use crate::lldp_network::ETH_P_LLDP;
use crate::sd_lldp::*;

/// `sizeof(struct ether_header)`
const ETHER_HEADER_SIZE: usize = 14;

/// The "MSAP identifier" of the specification. Both parts start with a subtype.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct LldpNeighborId {
    pub chassis_id: Vec<u8>,
    pub port_id: Vec<u8>,
}

#[derive(Debug)]
pub struct LldpNeighbor {
    pub(crate) timestamp: Cell<TripleTimestamp>,
    /// When it is to be forgotten, on `CLOCK_BOOTTIME`.
    pub(crate) until: Cell<Usec>,
    source_address: EtherAddr,
    destination_address: EtherAddr,
    pub id: LldpNeighborId,
    raw: Vec<u8>,
    /// Where the current TLV starts in `raw`.
    rindex: Cell<usize>,
    ttl: u16,
    /// Supported and enabled.
    capabilities: Option<(u16, u16)>,
    port_description: Option<String>,
    system_name: Option<String>,
    system_description: Option<String>,
    mud_url: Option<String>,
    port_vlan_id: Option<u16>,
}

/// The first string of a kind counts. Characters that are not harmless are escaped.
fn parse_string(s: &mut Option<String>, q: &[u8]) {
    if s.is_some() {
        log_debug!("LLDP Rx: Found duplicate string, ignoring field.");
        return;
    }
    let end = q.iter().rposition(|c| *c != 0).map_or(0, |i| i + 1);
    let p = q.get(..end).unwrap_or_default();
    if p.is_empty() {
        return;
    }
    if p.contains(&0) {
        log_debug!("LLDP Rx: Found inner NUL in string, ignoring field.");
        return;
    }
    *s = Some(cescape(p));
}

/// Type and contents of the TLV at the start of the data, and what follows it. `None` if it is truncated.
fn split_tlv(data: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&[a, b], rest) = data.split_first_chunk()?;
    let (value, rest) = rest.split_at_checked(usize::from(u16::from_be_bytes([a & 1, b])))?;
    Some((a >> 1, value, rest))
}

impl LldpNeighbor {
    /// `lldp_neighbor_new()` and `lldp_neighbor_parse()`, for a whole frame.
    pub fn parse(raw: Vec<u8>, timestamp: TripleTimestamp) -> Result<Self> {
        macro_rules! bad {
            ($message:literal) => {{
                log_debug!(concat!("LLDP Rx: ", $message));
                return Err(Errno::EBADMSG);
            }};
        }

        let Some((header, mut left)) = raw.split_first_chunk::<ETHER_HEADER_SIZE>() else {
            bad!("Received truncated packet, ignoring.");
        };
        let &[d0, d1, d2, d3, d4, d5, s0, s1, s2, s3, s4, s5, t0, t1] = header;
        if u16::from_be_bytes([t0, t1]) != ETH_P_LLDP {
            bad!("Received packet with wrong type, ignoring.");
        }
        let destination_address = [d0, d1, d2, d3, d4, d5];
        if !matches!(
            destination_address,
            [0x01, 0x80, 0xc2, 0x00, 0x00, 0x00 | 0x03 | 0x0e]
        ) {
            bad!("Received packet with wrong destination address, ignoring.");
        }

        let mut n = Self {
            timestamp: Cell::new(timestamp),
            until: Cell::new(0),
            source_address: [s0, s1, s2, s3, s4, s5],
            destination_address,
            id: LldpNeighborId::default(),
            raw: Vec::new(),
            rindex: Cell::new(ETHER_HEADER_SIZE),
            ttl: 0,
            capabilities: None,
            port_description: None,
            system_name: None,
            system_description: None,
            mud_url: None,
            port_vlan_id: None,
        };
        let mut has_ttl = false;
        loop {
            if left.len() < 2 {
                bad!("TLV lacks header, ignoring.");
            }
            let Some((tlv_type, value, rest)) = split_tlv(left) else {
                bad!("TLV truncated, ignoring datagram.");
            };
            match tlv_type {
                SD_LLDP_TYPE_END => {
                    if !value.is_empty() {
                        bad!("End marker TLV not zero-sized, ignoring datagram.");
                    }
                    // Padding can follow, see IEEE 802.1AB-2016, section 8.5.12.
                    break;
                }
                SD_LLDP_TYPE_CHASSIS_ID => {
                    // One more byte than the ID, for the subtype.
                    if !(2..=256).contains(&value.len()) {
                        bad!("Chassis ID field size out of range, ignoring datagram.");
                    }
                    if !n.id.chassis_id.is_empty() {
                        bad!("Duplicate chassis ID field, ignoring datagram.");
                    }
                    n.id.chassis_id = value.to_vec();
                }
                SD_LLDP_TYPE_PORT_ID => {
                    if !(2..=256).contains(&value.len()) {
                        bad!("Port ID field size out of range, ignoring datagram.");
                    }
                    if !n.id.port_id.is_empty() {
                        bad!("Duplicate port ID field, ignoring datagram.");
                    }
                    n.id.port_id = value.to_vec();
                }
                SD_LLDP_TYPE_TTL => {
                    let &[a, b] = value else {
                        bad!("TTL field has wrong size, ignoring datagram.");
                    };
                    if has_ttl {
                        bad!("Duplicate TTL field, ignoring datagram.");
                    }
                    n.ttl = u16::from_be_bytes([a, b]);
                    has_ttl = true;
                }
                SD_LLDP_TYPE_PORT_DESCRIPTION => parse_string(&mut n.port_description, value),
                SD_LLDP_TYPE_SYSTEM_NAME => parse_string(&mut n.system_name, value),
                SD_LLDP_TYPE_SYSTEM_DESCRIPTION => parse_string(&mut n.system_description, value),
                SD_LLDP_TYPE_SYSTEM_CAPABILITIES => {
                    let &[a, b, c, d] = value else {
                        bad!("System capabilities field has wrong size.");
                    };
                    n.capabilities = Some((u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d])));
                }
                SD_LLDP_TYPE_PRIVATE => {
                    let Some((oui, value)) = value.split_first_chunk() else {
                        bad!("Found private TLV that is too short, ignoring.");
                    };
                    if *oui == SD_LLDP_OUI_IANA_MUD {
                        parse_string(&mut n.mud_url, value);
                    }
                    if *oui == SD_LLDP_OUI_802_1_VLAN_ID {
                        let &[a, b] = value else {
                            bad!("Found 802.1 VLAN ID TLV with wrong length, ignoring.");
                        };
                        n.port_vlan_id = Some(u16::from_be_bytes([a, b]));
                    }
                }
                _ => {}
            }
            left = rest;
        }
        if n.id.chassis_id.is_empty() || n.id.port_id.is_empty() || !has_ttl {
            bad!("One or more mandatory TLV missing in datagram. Ignoring.");
        }
        n.raw = raw;
        Ok(n)
    }

    /// `lldp_neighbor_start_ttl()`, without the expiry queue that depends on it.
    pub(crate) fn start_ttl(&self) {
        if self.ttl == 0 {
            self.until.set(0);
            return;
        }
        let base = self.timestamp.get().by_clock(libc::CLOCK_BOOTTIME);
        let base = if timestamp_is_set(base) {
            base
        } else {
            now(libc::CLOCK_BOOTTIME)
        };
        self.until
            .set(usec_add(base, Usec::from(self.ttl) * USEC_PER_SEC));
    }

    /// `lldp_neighbor_equal()`
    pub(crate) fn is_same_frame(&self, other: &Self) -> bool {
        self.raw == other.raw
    }

    pub fn get_source_address(&self) -> EtherAddr {
        self.source_address
    }

    pub fn get_destination_address(&self) -> EtherAddr {
        self.destination_address
    }

    /// When the frame, or the last one that was the same, was received.
    pub fn get_timestamp(&self, clock: libc::clockid_t) -> Result<Usec> {
        triple_timestamp_get(&self.timestamp.get(), clock)
    }

    /// The subtype, and the ID without it.
    pub fn get_chassis_id(&self) -> (u8, &[u8]) {
        split_id(&self.id.chassis_id)
    }

    pub fn get_chassis_id_as_string(&self) -> String {
        let id = self.id.chassis_id.as_slice();
        let (subtype, data) = split_id(id);
        let formatted = match subtype {
            SD_LLDP_CHASSIS_SUBTYPE_CHASSIS_COMPONENT
            | SD_LLDP_CHASSIS_SUBTYPE_INTERFACE_ALIAS
            | SD_LLDP_CHASSIS_SUBTYPE_PORT_COMPONENT
            | SD_LLDP_CHASSIS_SUBTYPE_INTERFACE_NAME
            | SD_LLDP_CHASSIS_SUBTYPE_LOCALLY_ASSIGNED => Some(cescape(data)),
            SD_LLDP_CHASSIS_SUBTYPE_MAC_ADDRESS => format_mac_address(data),
            SD_LLDP_CHASSIS_SUBTYPE_NETWORK_ADDRESS => format_network_address(data),
            _ => None,
        };
        formatted.unwrap_or_else(|| hexmem(id))
    }

    /// The subtype, and the ID without it.
    pub fn get_port_id(&self) -> (u8, &[u8]) {
        split_id(&self.id.port_id)
    }

    pub fn get_port_id_as_string(&self) -> String {
        let id = self.id.port_id.as_slice();
        let (subtype, data) = split_id(id);
        let formatted = match subtype {
            SD_LLDP_PORT_SUBTYPE_INTERFACE_ALIAS
            | SD_LLDP_PORT_SUBTYPE_PORT_COMPONENT
            | SD_LLDP_PORT_SUBTYPE_INTERFACE_NAME
            | SD_LLDP_PORT_SUBTYPE_LOCALLY_ASSIGNED => Some(cescape(data)),
            SD_LLDP_PORT_SUBTYPE_MAC_ADDRESS => format_mac_address(data),
            SD_LLDP_PORT_SUBTYPE_NETWORK_ADDRESS => format_network_address(data),
            _ => None,
        };
        formatted.unwrap_or_else(|| hexmem(id))
    }

    /// In seconds.
    pub fn get_ttl(&self) -> u16 {
        self.ttl
    }

    pub fn get_system_name(&self) -> Result<&str> {
        self.system_name.as_deref().ok_or(Errno::ENODATA)
    }

    pub fn get_system_description(&self) -> Result<&str> {
        self.system_description.as_deref().ok_or(Errno::ENODATA)
    }

    pub fn get_port_description(&self) -> Result<&str> {
        self.port_description.as_deref().ok_or(Errno::ENODATA)
    }

    pub fn get_mud_url(&self) -> Result<&str> {
        self.mud_url.as_deref().ok_or(Errno::ENODATA)
    }

    /// `SD_LLDP_SYSTEM_CAPABILITIES_*`
    pub fn get_system_capabilities(&self) -> Result<u16> {
        self.capabilities
            .map(|(supported, _)| supported)
            .ok_or(Errno::ENODATA)
    }

    pub fn get_enabled_capabilities(&self) -> Result<u16> {
        self.capabilities
            .map(|(_, enabled)| enabled)
            .ok_or(Errno::ENODATA)
    }

    pub fn get_port_vlan_id(&self) -> Result<u16> {
        self.port_vlan_id.ok_or(Errno::ENODATA)
    }

    /// Goes to the first TLV. Returns whether there is one, like [`Self::tlv_next`].
    pub fn tlv_rewind(&self) -> bool {
        self.rindex.set(ETHER_HEADER_SIZE);
        ETHER_HEADER_SIZE < self.raw.len()
    }

    /// The current TLV and the rest of the frame. `ESPIPE` at the end.
    fn current(&self) -> Result<&[u8]> {
        match self.raw.get(self.rindex.get()..) {
            Some([]) => Err(Errno::ESPIPE),
            Some(data) if data.len() >= 2 => Ok(data),
            _ => Err(Errno::EBADMSG),
        }
    }

    fn tlv(&self) -> Result<(u8, &[u8])> {
        split_tlv(self.current()?)
            .map(|(t, value, _)| (t, value))
            .ok_or(Errno::EBADMSG)
    }

    pub fn tlv_next(&self) -> Result<bool> {
        let (_, value) = self.tlv()?;
        self.rindex.set(self.rindex.get() + 2 + value.len());
        Ok(self.rindex.get() < self.raw.len())
    }

    pub fn tlv_get_type(&self) -> Result<u8> {
        self.current().map(|data| data[0] >> 1)
    }

    pub fn tlv_is_type(&self, tlv_type: u8) -> Result<bool> {
        self.tlv_get_type().map(|t| t == tlv_type)
    }

    /// Organization and subtype of a private TLV. `ENXIO` if it is another one.
    pub fn tlv_get_oui(&self) -> Result<([u8; 3], u8)> {
        if !self.tlv_is_type(SD_LLDP_TYPE_PRIVATE)? {
            return Err(Errno::ENXIO);
        }
        let (_, value) = self.tlv()?;
        let &[a, b, c, subtype] = value.first_chunk().ok_or(Errno::EBADMSG)?;
        Ok(([a, b, c], subtype))
    }

    pub fn tlv_is_oui(&self, oui: [u8; 3], subtype: u8) -> Result<bool> {
        match self.tlv_get_oui() {
            Err(Errno::ENXIO) => Ok(false),
            r => r.map(|k| k == (oui, subtype)),
        }
    }

    /// With the header.
    pub fn tlv_get_raw(&self) -> Result<&[u8]> {
        let (_, value) = self.tlv().ok().ok_or(Errno::EBADMSG)?;
        let start = self.rindex.get();
        self.raw
            .get(start..start + 2 + value.len())
            .ok_or(Errno::EBADMSG)
    }

    pub fn build_json(&self) -> Value {
        let mut json = Builder::new()
            .string_non_empty("ChassisID", self.get_chassis_id_as_string().as_str())
            .byte_array("RawChassisID", &self.id.chassis_id)
            .string_non_empty("PortID", self.get_port_id_as_string().as_str())
            .byte_array("RawPortID", &self.id.port_id)
            .string_non_empty("PortDescription", self.port_description.as_deref())
            .string_non_empty("SystemName", self.system_name.as_deref())
            .string_non_empty("SystemDescription", self.system_description.as_deref());
        if let Ok(cc) = self.get_enabled_capabilities() {
            json = json.unsigned("EnabledCapabilities", cc);
        }
        json = json.string_non_empty("MUDURL", self.mud_url.as_deref());
        if let Some(vlan_id) = self.port_vlan_id {
            json = json.unsigned("VlanID", vlan_id);
        }
        json.build()
    }
}

fn split_id(id: &[u8]) -> (u8, &[u8]) {
    id.split_first()
        .map_or((0, id), |(subtype, data)| (*subtype, data))
}

fn format_mac_address(data: &[u8]) -> Option<String> {
    data.try_into()
        .ok()
        .map(|a: EtherAddr| ether_addr_to_string(&a))
}

/// The number of the address family is in front, as IANA assigns them.
fn format_network_address(data: &[u8]) -> Option<String> {
    let address = match data.split_first()? {
        (1, a) => IpAddr::from(<[u8; 4]>::try_from(a).ok()?),
        (2, a) => IpAddr::from(<[u8; 16]>::try_from(a).ok()?),
        _ => return None,
    };
    Some(in_addr_to_string(address))
}
