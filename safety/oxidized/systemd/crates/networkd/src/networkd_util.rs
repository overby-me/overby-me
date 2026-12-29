//! Where a piece of configuration comes from, and how far it got.

use bitflags::bitflags;
pub use libsystemd_network::network_util::AddressFamily;
use libsystemd_network::network_util::FamilyNames;
use sd_basic::conf_log_errno_field;
use sd_basic::conf_parser::config_parse_enum;
use sd_basic::escape::{UnescapeFlags, cunescape};
use sd_basic::parse_util::parse_boolean;
use sd_basic::string_table;
use sd_basic::time::usec_add;
use sd_basic::web_util::http_url_is_valid;

use crate::networkd_network::KeepConfiguration;
use crate::prelude::*;

string_table! {
    pub enum NetworkConfigSource {
        /// Configured by the kernel, or somebody else.
        Foreign = "foreign",
        Static = "static",
        Ipv4LL = "IPv4LL",
        Dhcp4 = "DHCPv4",
        Dhcp6 = "DHCPv6",
        DhcpPd = "DHCP-PD",
        NDisc = "NDisc",
        /// By a method of the bus.
        Runtime = "runtime",
        ModemManager = "ModemManager",
    }
}

bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct NetworkConfigState: u32 {
        /// The request is queued.
        const REQUESTING = 1 << 0;
        /// The kernel was asked, and has not replied yet.
        const CONFIGURING = 1 << 1;
        /// The kernel has it. An address may not be usable yet, see `address_is_ready()`.
        const CONFIGURED = 1 << 2;
        /// For garbage collection.
        const MARKED = 1 << 3;
        /// The kernel was asked to remove it, and has not replied yet.
        const REMOVING = 1 << 4;
    }
}

/// `network_config_state_to_string_alloc()`
pub fn network_config_state_to_string(s: NetworkConfigState) -> String {
    let names = [
        "requesting",
        "configuring",
        "configured",
        "marked",
        "removing",
    ];
    let set: Vec<&str> = (0..)
        .zip(names)
        .filter(|(i, _)| s.bits() & 1 << i != 0)
        .map(|(_, n)| n)
        .collect();
    set.join(",")
}

/// `DEFINE_NETWORK_CONFIG_STATE_FUNCTIONS()`: what addresses, routes and all the others have in common.
pub trait ConfigObject {
    fn state(&self) -> &Cell<NetworkConfigState>;
    fn source(&self) -> &Cell<NetworkConfigSource>;

    fn update_state(&self, mask: NetworkConfigState, value: NetworkConfigState) {
        self.state()
            .set((self.state().get() & !mask) | (value & mask));
    }

    /// Whether the kernel has it, or was asked to, and it is not being removed.
    fn exists(&self) -> bool {
        let s = self.state().get();
        s.intersects(NetworkConfigState::CONFIGURING | NetworkConfigState::CONFIGURED)
            && !s.contains(NetworkConfigState::REMOVING)
    }

    fn enter_requesting(&self) {
        self.update_state(
            NetworkConfigState::REQUESTING,
            NetworkConfigState::REQUESTING,
        );
    }

    fn cancel_requesting(&self) {
        self.update_state(NetworkConfigState::REQUESTING, NetworkConfigState::empty());
    }

    fn is_requesting(&self) -> bool {
        self.state().get().contains(NetworkConfigState::REQUESTING)
    }

    fn enter_configuring(&self) {
        self.update_state(
            NetworkConfigState::REQUESTING
                | NetworkConfigState::CONFIGURING
                | NetworkConfigState::REMOVING,
            NetworkConfigState::CONFIGURING,
        );
    }

    fn enter_configured(&self) {
        self.update_state(
            NetworkConfigState::CONFIGURING | NetworkConfigState::CONFIGURED,
            NetworkConfigState::CONFIGURED,
        );
    }

    fn mark(&self) {
        self.update_state(NetworkConfigState::MARKED, NetworkConfigState::MARKED);
    }

    fn unmark(&self) {
        self.update_state(NetworkConfigState::MARKED, NetworkConfigState::empty());
    }

    fn is_marked(&self) -> bool {
        self.state().get().contains(NetworkConfigState::MARKED)
    }

    fn enter_removing(&self) {
        self.update_state(
            NetworkConfigState::MARKED | NetworkConfigState::REMOVING,
            NetworkConfigState::REMOVING,
        );
    }

    fn enter_removed(&self) {
        self.update_state(
            NetworkConfigState::CONFIGURED | NetworkConfigState::REMOVING,
            NetworkConfigState::empty(),
        );
    }
}

/// For types with fields `state` and `source` of the right types.
macro_rules! impl_config_object {
    ($($name:ty),+) => {
        $(impl $crate::networkd_util::ConfigObject for $name {
            fn state(&self) -> &std::cell::Cell<$crate::networkd_util::NetworkConfigState> {
                &self.state
            }
            fn source(&self) -> &std::cell::Cell<$crate::networkd_util::NetworkConfigSource> {
                &self.source
            }
        })+
    };
}

pub(crate) use impl_config_object;

/// A lifetime in seconds, as the kernel and packets have it, to a point in time.
pub fn sec_to_usec(sec: u32, timestamp_usec: Usec) -> Usec {
    match sec {
        0 => 0,
        u32::MAX => USEC_INFINITY,
        sec => usec_add(timestamp_usec, Usec::from(sec) * USEC_PER_SEC),
    }
}

/// And back.
pub fn usec_to_sec(usec: Usec, now_usec: Usec) -> u32 {
    if usec == USEC_INFINITY {
        return u32::MAX;
    }
    u32::try_from(usec.saturating_sub(now_usec).div_ceil(USEC_PER_SEC)).unwrap_or(u32::MAX)
}

const ROUTING_POLICY_RULE_NAMES: FamilyNames = [None, Some("both"), Some("ipv4"), Some("ipv6")];
const DUPLICATE_ADDRESS_DETECTION_NAMES: FamilyNames =
    [Some("none"), Some("both"), Some("ipv4"), Some("ipv6")];
const DHCP_DEPRECATED_NAMES: FamilyNames = [Some("none"), Some("both"), Some("v4"), Some("v6")];
const IP_MASQUERADE_NAMES: FamilyNames = [Some("no"), Some("both"), Some("ipv4"), Some("ipv6")];

pub fn link_local_address_family_from_string(s: &str) -> Option<AddressFamily> {
    match s {
        // Compatibility.
        "fallback" => Some(AddressFamily::YES),
        "fallback-ipv4" => Some(AddressFamily::IPV4),
        s => AddressFamily::from_string(s),
    }
}

pub fn routing_policy_rule_address_family_from_string(s: &str) -> Option<AddressFamily> {
    AddressFamily::find_in(s, ROUTING_POLICY_RULE_NAMES)
}

pub fn duplicate_address_detection_address_family_from_string(s: &str) -> Option<AddressFamily> {
    AddressFamily::find_in(s, DUPLICATE_ADDRESS_DETECTION_NAMES)
}

pub fn dhcp_deprecated_address_family_from_string(s: &str) -> Option<AddressFamily> {
    AddressFamily::find_in(s, DHCP_DEPRECATED_NAMES)
}

/// Whether a piece of configuration is to be dropped unless it is requested again.
pub fn link_should_mark_config(
    link: &Link,
    only_static: bool,
    source: NetworkConfigSource,
    protocol: u8,
) -> bool {
    if source == NetworkConfigSource::Static {
        return true;
    }
    // What was assigned dynamically is up to those who did that.
    if only_static || source != NetworkConfigSource::Foreign {
        return false;
    }
    let Some(network) = link.network() else {
        return false;
    };
    let keep = network.keep_configuration;
    if keep.contains(KeepConfiguration::YES) {
        return false;
    }
    if keep.contains(KeepConfiguration::STATIC) && protocol == libc::RTPROT_STATIC {
        return false;
    }
    const RTPROT_RA: u8 = 9;
    const RTPROT_DHCP: u8 = 16;
    let dynamic = matches!(protocol, RTPROT_DHCP | RTPROT_RA | libc::RTPROT_REDIRECT);
    !(keep.contains(KeepConfiguration::DYNAMIC) && dynamic)
}

pub fn config_parse_link_local_address_family(
    c: &ParseContext<'_>,
    data: &mut AddressFamily,
) -> Result<bool> {
    config_parse_enum(c, data, link_local_address_family_from_string)
}

pub fn config_parse_ip_masquerade(c: &ParseContext<'_>, data: &mut AddressFamily) -> Result<bool> {
    let rvalue = c.rvalue;
    if rvalue.is_empty() {
        *data = AddressFamily::NO;
        return Ok(false);
    }
    if let Ok(b) = parse_boolean(rvalue) {
        if b {
            conf_log!(
                c,
                LOG_WARNING,
                "IPMasquerade={rvalue} is deprecated, and it is handled as \"ipv4\" instead of \"both\". Please use \
                 \"ipv4\" or \"both\"."
            );
        }
        *data = if b {
            AddressFamily::IPV4
        } else {
            AddressFamily::NO
        };
        return Ok(false);
    }
    match AddressFamily::find_in(rvalue, IP_MASQUERADE_NAMES) {
        Some(f) => *data = f,
        None => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                Errno::EINVAL,
                "Failed to parse IPMasquerade= setting, ignoring assignment: {rvalue}"
            );
        }
    }
    Ok(false)
}

pub fn config_parse_mud_url(c: &ParseContext<'_>, data: &mut Option<String>) -> Result<bool> {
    let rvalue = c.rvalue;
    if rvalue.is_empty() {
        *data = None;
        return Ok(false);
    }
    let unescaped = match cunescape(rvalue, UnescapeFlags::empty()) {
        Ok(u) => u,
        Err(e) => {
            conf_log_errno_field!(
                c,
                LOG_WARNING,
                e,
                "Failed to unescape MUD URL, ignoring: {rvalue}"
            );
            return Ok(false);
        }
    };
    if unescaped.len() > usize::from(u8::MAX) || !http_url_is_valid(&unescaped) {
        conf_log!(c, LOG_WARNING, "Invalid MUD URL, ignoring: {rvalue}");
        return Ok(false);
    }
    *data = Some(unescaped);
    Ok(false)
}
