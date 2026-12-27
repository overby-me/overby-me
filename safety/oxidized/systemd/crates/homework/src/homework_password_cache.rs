//! `src/home/homework-password-cache.c`

use std::ops::Deref;

use sd_basic::memory_util::Erased;
use sd_basic::{Errno, log_info, log_warning_errno};
use sd_home_shared::erase_string;
use sd_userdb::UserRecord;

use crate::keyring_util::{keyring_read, request_key};

/// Passwords, wiped from memory when dropped.
#[derive(Default)]
pub struct Secrets(Vec<String>);

impl Secrets {
    pub fn push(&mut self, s: impl Into<String>) {
        self.0.push(s.into());
    }
}

impl Deref for Secrets {
    type Target = [String];
    fn deref(&self) -> &[String] {
        &self.0
    }
}

impl Drop for Secrets {
    fn drop(&mut self) {
        self.0.iter_mut().for_each(|s| erase_string(s));
    }
}

#[derive(Default)]
pub struct PasswordCache {
    /// The volume key from the kernel keyring.
    pub volume_key: Option<Erased>,

    /// Getting a password from a security token is slow and typically requires the user to do something, so
    /// what was found out already is kept.
    pub pkcs11_passwords: Secrets,
    pub fido2_passwords: Secrets,
}

/// Whether the password came from a security token. Then its entropy is high, and a minimal PBKDF will do.
pub fn password_cache_contains(cache: &PasswordCache, p: &str) -> bool {
    [&cache.pkcs11_passwords, &cache.fido2_passwords]
        .iter()
        .any(|l| l.iter().any(|s| s == p))
}

pub fn password_cache_load_keyring(h: &UserRecord, cache: &mut PasswordCache) {
    let name = format!(
        "homework-user-{}",
        h.user_name.as_deref().unwrap_or_default()
    );
    let serial = match request_key("user", &name) {
        Ok(serial) => serial,
        Err(Errno::ENOKEY) => {
            log_info!("Home volume key is not available in kernel keyring.");
            return;
        }
        Err(e) => {
            log_warning_errno!(e, "Failed to request key '{name}', ignoring");
            return;
        }
    };
    match keyring_read(serial) {
        Ok(vk) => {
            log_info!("Successfully acquired home volume key from kernel keyring.");
            cache.volume_key = Some(vk);
        }
        Err(e) => {
            log_warning_errno!(e, "Failed to read keyring key '{name}', ignoring");
        }
    }
}
