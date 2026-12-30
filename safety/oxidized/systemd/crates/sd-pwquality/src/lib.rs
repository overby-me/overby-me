//! Whether a password is good enough, and suggestions for good ones: what systemd uses of libpwquality 1.4.5, with the
//! checks of cracklib, and `src/shared/password-quality-util-pwquality.c` on top of it.
//!
//! The functions for PAM modules are missing, and so are the translations of the messages, since no program that uses
//! this has a locale.

mod check;
mod cracklib;
mod dictionary;
mod error;
mod generate;
mod password_quality_util;
mod settings;

pub use cracklib::{User, fascist_check};
pub use error::{Error, Result};
pub use password_quality_util::{check_password_quality, suggest_passwords};
pub use settings::Settings;

/// What cracklib's own tests ask for, see `examples/crack_in_place.rs`. Nothing else calls these.
#[doc(hidden)]
pub mod for_tests {
    pub use crate::dictionary::Dictionary;
}

#[cfg(test)]
#[path = "tests/library.rs"]
mod library_tests;
