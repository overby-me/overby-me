//! The kernel's key retention service. The volume key goes to dm-crypt through it, so that no table has the key in it.

use std::ffi::CString;

use sd_basic::memory_util::Erased;
use sd_basic::random_util::random_u32;
use sd_basic::{Errno, Result, log_debug, log_debug_errno};

pub type KeySerial = i32;

const KEY_SPEC_THREAD_KEYRING: KeySerial = -1;
const KEYCTL_UPDATE: libc::c_long = 2;
const KEYCTL_REVOKE: libc::c_long = 3;
const KEYCTL_UNLINK: libc::c_long = 9;
const KEYCTL_SEARCH: libc::c_long = 10;
const KEYCTL_READ: libc::c_long = 11;

fn cstring(s: &str) -> Result<CString> {
    CString::new(s).map_err(|_e| Errno::EINVAL)
}

fn serial(r: libc::c_long) -> Result<KeySerial> {
    Errno::result(r).map(|r| r as KeySerial)
}

pub fn add_key(
    kind: &str,
    description: &str,
    payload: &[u8],
    ring: KeySerial,
) -> Result<KeySerial> {
    let (kind, description) = (cstring(kind)?, cstring(description)?);
    let data = if payload.is_empty() {
        std::ptr::null()
    } else {
        payload.as_ptr()
    };
    // SAFETY: both strings end with a NUL, and the size is that of the payload.
    serial(unsafe {
        libc::syscall(
            libc::SYS_add_key,
            kind.as_ptr(),
            description.as_ptr(),
            data,
            payload.len(),
            libc::c_long::from(ring),
        )
    })
}

pub fn unlink(key: KeySerial, ring: KeySerial) -> Result {
    let (key, ring) = (libc::c_long::from(key), libc::c_long::from(ring));
    // SAFETY: only integers are passed.
    serial(unsafe { libc::syscall(libc::SYS_keyctl, KEYCTL_UNLINK, key, ring) }).map(drop)
}

/// Looks in all keyrings of the process, without asking user space for the key.
pub fn request_key(kind: &str, description: &str) -> Result<KeySerial> {
    let (kind, description) = (cstring(kind)?, cstring(description)?);
    // SAFETY: both strings end with a NUL. Without the third argument nothing is asked for.
    serial(unsafe {
        libc::syscall(
            libc::SYS_request_key,
            kind.as_ptr(),
            description.as_ptr(),
            std::ptr::null::<libc::c_char>(),
            0,
        )
    })
}

fn search(ring: KeySerial, kind: &str, description: &str) -> Result<KeySerial> {
    let (kind, description) = (cstring(kind)?, cstring(description)?);
    // SAFETY: both strings end with a NUL. 0 stands for no keyring to link the result to.
    serial(unsafe {
        libc::syscall(
            libc::SYS_keyctl,
            KEYCTL_SEARCH,
            libc::c_long::from(ring),
            kind.as_ptr(),
            description.as_ptr(),
            0,
        )
    })
}

/// What a key of the type `user` has in it.
pub fn read_key(key: KeySerial) -> Result<Erased> {
    let mut size = 0;
    loop {
        let mut buffer = Erased::from(vec![0u8; size]);
        let p = buffer.as_mut_ptr();
        // SAFETY: the size is that of the buffer.
        let n = serial(unsafe {
            libc::syscall(
                libc::SYS_keyctl,
                KEYCTL_READ,
                libc::c_long::from(key),
                p,
                size,
            )
        })?
        .cast_unsigned() as usize;
        if n <= size {
            return Ok(Erased::from(buffer[..n].to_vec()));
        }
        size = n;
    }
}

/// Whether the kernel has this service, and lets us use it.
pub fn is_supported() -> bool {
    request_key("logon", "dummy") != Err(Errno::ENOSYS)
}

/// A keyring of ours in that of the thread. The keys go away with it, or with the thread.
pub struct ThreadKeyring {
    id: KeySerial,
}

impl ThreadKeyring {
    /// Part of the UUID is in the name, for whoever looks at `/proc/keys`.
    pub fn new(uuid: Option<&str>) -> Result<Self> {
        let prefix: String = uuid.unwrap_or("00000000").chars().take(8).collect();
        let name = format!("cryptsetup-{prefix}-{:08x}", random_u32());
        let id = add_key("keyring", &name, &[], KEY_SPEC_THREAD_KEYRING)
            .map_err(|e| log_debug_errno!(e, "Failed to add the keyring {name} for the thread"))?;
        Ok(Self { id })
    }

    /// Returns nothing that anybody would need: tables refer to a key by its description.
    pub fn load(&self, kind: &str, description: &str, key: &[u8]) -> Result<KeySerial> {
        log_debug!("The kernel gets the key {description} of the type {kind}.");
        add_key(kind, description, key, self.id)
            .map_err(|e| log_debug_errno!(e, "Failed to load the key {description}"))
    }
}

impl ThreadKeyring {
    pub fn forget(&self, kind: &str, description: &str) -> Result {
        search(self.id, kind, description).and_then(|key| unlink(key, self.id))
    }
}

impl Drop for ThreadKeyring {
    fn drop(&mut self) {
        if let Err(e) = unlink(self.id, KEY_SPEC_THREAD_KEYRING) {
            log_debug_errno!(e, "Failed to unlink the keyring of the thread, ignoring");
        }
    }
}

/// Adds a key of the type `user` for as long as the result lives.
pub struct ThreadKey(KeySerial);

impl ThreadKey {
    pub fn new(description: &str, payload: &[u8]) -> Result<Self> {
        add_key("user", description, payload, KEY_SPEC_THREAD_KEYRING).map(Self)
    }
}

impl Drop for ThreadKey {
    fn drop(&mut self) {
        if let Err(e) = unlink(self.0, KEY_SPEC_THREAD_KEYRING) {
            log_debug_errno!(
                e,
                "Failed to unlink a key from the keyring of the thread, ignoring"
            );
        }
    }
}

/// `/proc/keys` for keyrings that no other one of ours links to.
fn find_keyring_by_name(name: &str) -> Option<KeySerial> {
    let keys = sd_basic::fileio::read_full_virtual_file_string("/proc/keys").ok()?;
    keys.lines().find_map(|line| {
        // serial flags usage timeout permissions uid gid type description
        let mut fields = line.split_ascii_whitespace();
        let id = fields.next()?;
        let mut rest = fields.skip(6);
        if rest.next()? != "keyring" {
            return None;
        }
        // The description is followed by the number of keys in it.
        let description = rest.collect::<Vec<_>>().join(" ");
        let (description, _) = description.rsplit_once(':')?;
        (description == name)
            .then(|| u32::from_str_radix(id, 16).ok())
            .flatten()
            .map(u32::cast_signed)
    })
}

/// A keyring as keyctl(1) has it: `@u`, `%:NAME`, `%keyring:NAME` or a number.
pub fn parse_keyring(s: &str) -> Result<KeySerial> {
    if let Some(name) = s.strip_prefix("%:").or_else(|| s.strip_prefix("%keyring:")) {
        return request_key("keyring", name)
            .ok()
            .or_else(|| find_keyring_by_name(name))
            .ok_or(Errno::EINVAL);
    }
    Ok(match s {
        "@t" => KEY_SPEC_THREAD_KEYRING,
        "@p" => -2,
        "@s" => -3,
        "@u" => -4,
        "@us" => -5,
        "@g" => -6,
        _ => {
            let id = match s.strip_prefix("0x") {
                Some(hex) => i64::from_str_radix(hex, 16).ok(),
                None => s.parse().ok(),
            };
            id.and_then(|id| KeySerial::try_from(id).ok())
                // The negative ones are those above by their numbers, as for keyctl(1).
                .filter(|id| *id >= -6 && *id != 0)
                .ok_or(Errno::EINVAL)?
        }
    })
}

/// Puts a key into a keyring of the user, or a new value into the key that is there.
pub fn update_or_add_key(
    kind: &str,
    description: &str,
    payload: &[u8],
    ring: KeySerial,
) -> Result<KeySerial> {
    if let Ok(key) = search(ring, kind, description) {
        // SAFETY: the size is that of the payload.
        let r = unsafe {
            libc::syscall(
                libc::SYS_keyctl,
                KEYCTL_UPDATE,
                libc::c_long::from(key),
                payload.as_ptr(),
                payload.len(),
            )
        };
        if serial(r).is_ok() {
            return Ok(key);
        }
    }
    add_key(kind, description, payload, ring)
}

pub fn revoke(key: KeySerial) -> Result {
    let key = libc::c_long::from(key);
    // SAFETY: only integers are passed.
    serial(unsafe { libc::syscall(libc::SYS_keyctl, KEYCTL_REVOKE, key) }).map(drop)
}

#[cfg(test)]
#[path = "tests/keyring.rs"]
mod tests;
