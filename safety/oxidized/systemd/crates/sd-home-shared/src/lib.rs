//! What systemd-homed, systemd-homework, homectl and pam_systemd_home have in common.

#[macro_use(print)]
extern crate sd_basic;

pub mod home_util;
mod secret;
pub mod user_record_password_quality;
pub mod user_record_sign;
pub mod user_record_util;

pub use home_util::*;
pub use secret::*;
pub use user_record_password_quality::user_record_check_password_quality;
pub use user_record_sign::*;
pub use user_record_util::*;

#[cfg(test)]
mod tests;
