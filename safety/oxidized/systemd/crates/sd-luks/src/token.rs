//! What knows how to get a passphrase from a token of LUKS2: `lib/luks2/luks2_token.c` and `luks2_token_keyring.c`.
//!
//! libcryptsetup loads a plugin `libcryptsetup-token-TYPE.so` for each type of token. Here a program registers what it has, and nothing is
//! loaded: a plugin would call libcryptsetup in turn, which is not there.

use std::collections::BTreeMap;
use std::ffi::{c_int, c_void};
use std::sync::RwLock;

use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_debug, log_debug_errno};
use sd_crypt::keyring::{read_key, request_key};
use serde_json::Value;

const BUILTIN_PREFIX: &str = "luks2-";
const KEYRING: &str = "luks2-keyring";

/// `struct crypt_token_handler`, for one type of token
pub trait Handler: Send + Sync {
    /// The passphrase that a token stands for. `ENOANO` if it takes a PIN, or another one, `EAGAIN` if a device is missing. `ENOENT`, `EPERM`
    /// and `EINVAL` are for a token that cannot be used here.
    ///
    /// # Safety
    /// `usrptr` is what whoever wants the token opened has for this type, or NULL.
    unsafe fn open(
        &self,
        token: c_int,
        json: &str,
        pin: Option<&[u8]>,
        usrptr: *mut c_void,
    ) -> Result<Erased>;

    /// Whether it is a token that this understands.
    fn validate(&self, json: &str) -> bool;
}

static HANDLERS: RwLock<BTreeMap<String, &'static dyn Handler>> = RwLock::new(BTreeMap::new());

/// `crypt_token_register()`. `EINVAL` if there is one for this type already.
pub fn register(kind: &str, handler: &'static dyn Handler) -> Result {
    let mut handlers = HANDLERS.write().map_err(|_e| Errno::EINVAL)?;
    if is_builtin(kind) || handlers.contains_key(kind) {
        return Err(Errno::EINVAL);
    }
    handlers.insert(kind.to_owned(), handler);
    Ok(())
}

fn handler(kind: &str) -> Option<&'static dyn Handler> {
    HANDLERS.read().ok()?.get(kind).copied()
}

/// Whether the type is one of those that LUKS2 has itself, or will have.
pub fn is_builtin(kind: &str) -> bool {
    kind.starts_with(BUILTIN_PREFIX)
}

/// Whether there is something that knows what to do with tokens of this type.
pub fn is_known(kind: &str) -> bool {
    kind == KEYRING || handler(kind).is_some()
}

/// `keyring_validate()`: the description of the key, if the token has one and nothing that does not belong there.
fn key_description(json: &str) -> Option<String> {
    let json: Value = serde_json::from_str(json).ok()?;
    let description = json
        .as_object()
        .filter(|o| o.len() == 3)?
        .get("key_description")?;
    description
        .as_str()
        .filter(|d| !d.is_empty())
        .map(str::to_owned)
}

/// Whether the token can be put into a header. One that nobody here knows about can.
pub fn validate(kind: &str, json: &str) -> Result {
    let valid = match handler(kind) {
        _ if kind == KEYRING => key_description(json).is_some(),
        Some(h) => h.validate(json),
        None if is_builtin(kind) => {
            log_debug!("{kind} is builtin token candidate with missing handler");
            false
        }
        None => true,
    };
    if valid {
        return Ok(());
    }
    log_debug!("Token type {kind} validation failed.");
    Err(Errno::EINVAL)
}

/// `luks2-keyring`: the passphrase is a key of the type `user` in the kernel's keyring.
fn open_keyring_token(json: &str) -> Result<Erased> {
    let description = key_description(json).ok_or(Errno::ENOENT)?;
    request_key("user", &description)
        .and_then(read_key)
        .map_err(|e| {
            log_debug_errno!(e, "There is no key {description} for the token");
            if e == Errno::ENOSYS {
                Errno::ENOENT
            } else {
                Errno::EPERM
            }
        })
}

/// `token_open()`: the passphrase that a token stands for
///
/// # Safety
/// As for [`Handler::open()`].
pub unsafe fn open(
    token: c_int,
    kind: &str,
    json: &str,
    pin: Option<&[u8]>,
    usrptr: *mut c_void,
) -> Result<Erased> {
    if kind == KEYRING {
        return if pin.is_some() {
            Err(Errno::ENOENT)
        } else {
            open_keyring_token(json)
        };
    }
    let handler = handler(kind).ok_or(Errno::ENOENT)?;
    if !handler.validate(json) {
        log_debug!("Token {token} ({kind}) validation failed.");
        return Err(Errno::ENOENT);
    }
    // SAFETY: as the caller says.
    unsafe { handler.open(token, json, pin, usrptr) }.map_err(|e| {
        log_debug_errno!(e, "Token {token} ({kind}) open failed");
        // These are about the slot when they do not come from a handler.
        if matches!(e, Errno::EINVAL | Errno::EPERM) {
            Errno::ENOENT
        } else {
            e
        }
    })
}

#[cfg(test)]
#[path = "tests/token.rs"]
mod tests;
