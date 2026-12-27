//! `src/shared/ipvlan-util.c`

use sd_basic::string_table;

string_table! {
    /// Numbered as by the kernel. The same goes for the flags.
    pub enum IpVlanMode {
        L2 = "L2",
        L3 = "L3",
        L3S = "L3S",
    }
}

string_table! {
    pub enum IpVlanFlags {
        Bridge = "bridge",
        Private = "private",
        Vepa = "vepa",
    }
}
