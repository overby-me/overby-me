//! `src/libsystemd/sd-network/network-util.c`: the states of links, and sets of address families.

use bitflags::bitflags;
use sd_basic::parse_util::parse_boolean;
use sd_basic::{Errno, Result, string_table};

use crate::sd_network::sd_network_link_get_operational_state;

/// `NETWORK_DIRS`
pub fn network_dirs() -> Vec<String> {
    sd_basic::constants::conf_paths("systemd/network")
}

string_table! {
    /// The order matters: a state is better than those before it.
    pub enum LinkOperationalState {
        Missing = "missing",
        Off = "off",
        NoCarrier = "no-carrier",
        Dormant = "dormant",
        DegradedCarrier = "degraded-carrier",
        Carrier = "carrier",
        Degraded = "degraded",
        Enslaved = "enslaved",
        Routable = "routable",
    }
}

string_table! {
    /// In the order of the operational states with the same names.
    pub enum LinkCarrierState {
        Off = "off",
        NoCarrier = "no-carrier",
        Dormant = "dormant",
        DegradedCarrier = "degraded-carrier",
        Carrier = "carrier",
        Enslaved = "enslaved",
    }
}

string_table! {
    pub enum LinkAddressState {
        Off = "off",
        Degraded = "degraded",
        Routable = "routable",
    }
}

string_table! {
    pub enum LinkOnlineState {
        Offline = "offline",
        Partial = "partial",
        Online = "online",
    }
}

impl From<LinkCarrierState> for LinkOperationalState {
    fn from(s: LinkCarrierState) -> Self {
        match s {
            LinkCarrierState::Off => Self::Off,
            LinkCarrierState::NoCarrier => Self::NoCarrier,
            LinkCarrierState::Dormant => Self::Dormant,
            LinkCarrierState::DegradedCarrier => Self::DegradedCarrier,
            LinkCarrierState::Carrier => Self::Carrier,
            LinkCarrierState::Enslaved => Self::Enslaved,
        }
    }
}

/// `None` in place of a range is C's `LINK_OPERSTATE_RANGE_INVALID`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkOperationalStateRange {
    pub min: LinkOperationalState,
    pub max: LinkOperationalState,
}

/// `LINK_OPERSTATE_RANGE_DEFAULT`
impl Default for LinkOperationalStateRange {
    fn default() -> Self {
        Self {
            min: LinkOperationalState::Degraded,
            max: LinkOperationalState::Routable,
        }
    }
}

impl LinkOperationalStateRange {
    /// `operational_state_is_in_range()`
    pub fn contains(&self, s: LinkOperationalState) -> bool {
        self.min <= s && s <= self.max
    }
}

/// `parse_operational_state_range()`: "min", "min:", "min:max" or ":max".
pub fn parse_operational_state_range(s: &str) -> Result<LinkOperationalStateRange> {
    if s.is_empty() || s == ":" {
        return Err(Errno::EINVAL);
    }
    let parse = |s: &str, default| match s {
        "" => Ok(default),
        s => LinkOperationalState::from_string(s).ok_or(Errno::EINVAL),
    };
    let (min, max) = s.split_once(':').unwrap_or((s, ""));
    let max = parse(max, LinkOperationalState::Routable)?;
    let min = parse(min, LinkOperationalState::Missing)?;
    if min > max {
        Err(Errno::EINVAL)
    } else {
        Ok(LinkOperationalStateRange { min, max })
    }
}

pub fn network_link_get_operational_state(ifindex: i32) -> Result<LinkOperationalState> {
    LinkOperationalState::from_string(&sd_network_link_get_operational_state(ifindex)?)
        .ok_or(Errno::EINVAL)
}

bitflags! {
    /// A set, although it usually does not feel that way.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct AddressFamily: u32 {
        const IPV4 = 1 << 0;
        const IPV6 = 1 << 1;
        const YES = Self::IPV4.bits() | Self::IPV6.bits();
    }
}

/// What a setting calls none, both, IPv4 and IPv6.
pub type FamilyNames = [Option<&'static str>; 4];

const LINK_REQUIRED_NAMES: FamilyNames = [Some("any"), Some("both"), Some("ipv4"), Some("ipv6")];

impl AddressFamily {
    pub const NO: Self = Self::empty();
    const ALL: [Self; 4] = [Self::NO, Self::YES, Self::IPV4, Self::IPV6];
    const NAMES: FamilyNames = [Some("no"), Some("yes"), Some("ipv4"), Some("ipv6")];

    /// `AF_TO_ADDRESS_FAMILY()`
    pub fn from_af(af: i32) -> Self {
        match af {
            libc::AF_INET => Self::IPV4,
            libc::AF_INET6 => Self::IPV6,
            _ => Self::NO,
        }
    }

    pub fn name_in(self, names: FamilyNames) -> Option<&'static str> {
        Self::ALL
            .iter()
            .position(|f| *f == self)
            .and_then(|i| names[i])
    }

    pub fn find_in(s: &str, names: FamilyNames) -> Option<Self> {
        names
            .iter()
            .position(|n| *n == Some(s))
            .map(|i| Self::ALL[i])
    }

    /// `address_family_to_string()`
    pub fn as_str(self) -> &'static str {
        self.name_in(Self::NAMES).unwrap_or_default()
    }

    /// `address_family_from_string()`, which takes booleans, too.
    pub fn from_string(s: &str) -> Option<Self> {
        Self::find_in(s, Self::NAMES).or_else(|| {
            parse_boolean(s)
                .ok()
                .map(|b| if b { Self::YES } else { Self::NO })
        })
    }
}

pub fn link_required_address_family_to_string(f: AddressFamily) -> &'static str {
    f.name_in(LINK_REQUIRED_NAMES).unwrap_or_default()
}

pub fn link_required_address_family_from_string(s: &str) -> Option<AddressFamily> {
    AddressFamily::find_in(s, LINK_REQUIRED_NAMES)
}
