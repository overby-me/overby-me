//! `src/shared/bond-util.c`, as far as we need it.

/// The names of the kernel's `BOND_MODE_*`.
pub fn bond_mode_to_string(mode: u8) -> Option<&'static str> {
    const NAMES: [&str; 7] = [
        "balance-rr",
        "active-backup",
        "balance-xor",
        "broadcast",
        "802.3ad",
        "balance-tlb",
        "balance-alb",
    ];
    NAMES.get(usize::from(mode)).copied()
}
