//! LUKS2 volumes and the security tokens that unlock them: what `src/shared` has for cryptsetup, cryptenroll and
//! homework, on libcryptsetup and libfido2, which are loaded at run time, and on `sd-pkcs11`.

#[macro_use(println)]
extern crate sd_basic;

pub mod cryptsetup_fido2;
pub mod cryptsetup_token_util;
pub mod fido2_util;
pub mod libfido2_util;
pub mod luks2_fido2;
pub mod luks2_pkcs11;
pub mod luks2_tpm2;
pub mod pkcs11_util;

pub use sd_pkcs11 as pkcs11;

pub use sd_basic::{Errno, Result, dlopen_notes};
pub use sd_shared::cryptsetup_util;

pub use sd_basic::log_debug_synthetic;
