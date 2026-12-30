//! Upstream's PAM modules. They are crates of their own, which only have the functions that libpam looks for: systemd-executor has the modules linked
//! in, and there cannot be two functions of one name in a program.

pub mod home;
pub mod loadkey;
pub mod systemd;

use std::ffi::c_int;

use sd_basic::pam_util::PamModule;

/// For modules that have no credentials.
pub fn setcred(_: PamModule, _: c_int, _: &[String]) -> Result<(), c_int> {
    Ok(())
}
