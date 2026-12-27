//! `src/shared/ipvlan-util.c`, as far as we need it.

pub const IPVLAN_F_PRIVATE: u16 = 0x01;
pub const IPVLAN_F_VEPA: u16 = 0x02;

/// The names of the kernel's `IPVLAN_MODE_*`.
pub fn ipvlan_mode_to_string(mode: u16) -> Option<&'static str> {
    const NAMES: [&str; 3] = ["L2", "L3", "L3S"];
    NAMES.get(usize::from(mode)).copied()
}
