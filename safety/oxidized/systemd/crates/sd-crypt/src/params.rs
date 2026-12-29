//! The parameters of the interface, and flags that only this crate deals with.

pub use sd_basic::cryptsetup_params::*;

// These are not for callers. They only have to differ from the ones above.
pub const CRYPT_ACTIVATE_RECOVERY: u32 = 1 << 13;
pub const CRYPT_ACTIVATE_RECALCULATE: u32 = 1 << 17;
pub const CRYPT_ACTIVATE_HIGH_PRIORITY: u32 = 1 << 28;
pub const CRYPT_ACTIVATE_INLINE_MODE: u32 = 1 << 30;
/// Others may use the device below as well.
pub const CRYPT_ACTIVATE_SHARED: u32 = 1 << 2;
