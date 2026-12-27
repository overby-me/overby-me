//! `src/shared/macvlan-util.c`

/// The names of the kernel's `MACVLAN_MODE_*`.
pub fn macvlan_mode_to_string(mode: u32) -> Option<&'static str> {
    Some(match mode {
        1 => "private",
        2 => "vepa",
        4 => "bridge",
        8 => "passthru",
        16 => "source",
        _ => return None,
    })
}
