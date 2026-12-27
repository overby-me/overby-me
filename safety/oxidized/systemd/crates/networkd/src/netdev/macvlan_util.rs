//! `src/shared/macvlan-util.c`

use sd_basic::string_table;
use sd_netlink::linux::{
    MACVLAN_MODE_BRIDGE, MACVLAN_MODE_PASSTHRU, MACVLAN_MODE_PRIVATE, MACVLAN_MODE_SOURCE,
    MACVLAN_MODE_VEPA,
};

string_table! {
    pub enum MacVlanMode {
        Private = "private",
        Vepa = "vepa",
        Bridge = "bridge",
        Passthru = "passthru",
        Source = "source",
    }
}

impl MacVlanMode {
    /// `MACVLAN_MODE_*`
    pub fn number(self) -> u32 {
        match self {
            Self::Private => MACVLAN_MODE_PRIVATE,
            Self::Vepa => MACVLAN_MODE_VEPA,
            Self::Bridge => MACVLAN_MODE_BRIDGE,
            Self::Passthru => MACVLAN_MODE_PASSTHRU,
            Self::Source => MACVLAN_MODE_SOURCE,
        }
    }
}
