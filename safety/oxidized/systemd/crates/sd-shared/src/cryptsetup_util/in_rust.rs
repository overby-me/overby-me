//! `sd-luks`, for `$SYSTEMD_OPTION_CRYPTSETUP=rust`. **That crate is under version 2 or later of the GPL**, and so is any program that has it.

pub use sd_luks::{CryptDevice, crypt_deactivate_by_name, token};

use sd_basic::Result;

/// There is nothing to load.
pub fn dlopen_cryptsetup(_log_level: i32) -> Result {
    Ok(())
}

/// What stands in for the plugins is in the program, see `sd_cryptsetup::cryptsetup_token_util::register_token_plugins()`.
pub fn crypt_token_has_external_path() -> bool {
    true
}
