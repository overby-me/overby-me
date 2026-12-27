//! `src/shared/bridge-util.c`

pub const BR_STATE_BLOCKING: u8 = 4;

/// The names of the kernel's `BR_STATE_*`. Blocking has none.
pub fn bridge_state_to_string(state: u8) -> Option<&'static str> {
    const NAMES: [&str; 4] = ["disabled", "listening", "learning", "forwarding"];
    NAMES.get(usize::from(state)).copied()
}
