//! LUKS2 volumes and the security tokens that unlock them: what `src/shared` has for cryptsetup, cryptenroll and
//! homework, on libcryptsetup, libfido2 and p11-kit, which are loaded at run time.

#[macro_use(println)]
extern crate sd_basic;

pub mod cryptsetup_fido2;
pub mod cryptsetup_token_util;
pub mod fido2_util;
pub mod libfido2_util;
pub mod luks2_fido2;
pub mod luks2_pkcs11;
pub mod pkcs11;
pub mod pkcs11_util;

pub use sd_basic::{Errno, Result, dlopen_notes};
pub use sd_shared::cryptsetup_util;

/// As `log_error_synthetic!` of sd-shared, at debug level
#[macro_export]
macro_rules! log_debug_synthetic {
    ($errno:expr, $($arg:tt)+) => { sd_shared::log_full_synthetic!(sd_basic::log::LOG_DEBUG, $errno, $($arg)+) };
}
