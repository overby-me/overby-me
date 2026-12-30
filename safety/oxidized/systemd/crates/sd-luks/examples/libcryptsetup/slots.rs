//! Key slots, tokens and everything that takes a passphrase or a key.

use std::cell::Cell;
use std::ffi::{c_char, c_int, c_void};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, Ordering};

use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result};
use sd_crypt::keyring::{read_key, request_key};
use sd_luks::luks2::metadata::PRIORITY_NORMAL;
use sd_luks::*;
use serde_json::Value;

use crate::abi::{CryptPbkdfType, CryptTokenParamsLuks2Keyring, bytes, string, text};
use crate::{Context, code, done, export, is_reencrypted, keyfile, missing, name_of};

/// `struct crypt_keyslot_context`
pub struct KeyslotContext {
    secret: Secret,
    error: Cell<c_int>,
}

impl KeyslotContext {
    pub fn passphrase(&self, cd: &Context) -> Result<Erased> {
        cd.passphrase(&self.secret)
    }
}

enum Secret {
    Passphrase(Erased),
    Keyfile {
        path: Option<String>,
        offset: u64,
        size: usize,
    },
    Token {
        id: c_int,
        kind: Option<String>,
        pin: Option<Erased>,
        usrptr: *mut c_void,
    },
    /// Without a key it is the one of the context.
    Key(Option<Erased>),
    /// The same, or a new one of this size for no volume
    New(usize),
    Signed {
        key: Erased,
        signature: Erased,
    },
    Keyring(String),
    KeyInKeyring(String),
}

/// For the functions of a token handler in C, which want a context. Nothing here has threads, and a program has no thread local variables that
/// work in a library.
static CURRENT: AtomicPtr<Context> = AtomicPtr::new(null_mut());

fn key_in_keyring(description: &str) -> Result<Erased> {
    let (kind, name) = match description.split_once("%user:") {
        Some((_, name)) => ("user", name),
        None => ("user", description),
    };
    request_key(kind, name)
        .and_then(read_key)
        .map_err(|_e| Errno::EINVAL)
}

impl Context {
    /// Volumes with LUKS1 are only opened.
    fn only_luks2(&self, what: &str) -> Result {
        if self.cd.header_type() == Some(CRYPT_LUKS1) {
            missing(&format!("{what} for LUKS1"));
            return Err(Errno::ENOTSUP);
        }
        Ok(())
    }

    fn passphrase(&self, s: &Secret) -> Result<Erased> {
        match s {
            Secret::Passphrase(p) => Ok(p.clone()),
            Secret::Keyfile { path, offset, size } => {
                keyfile::read(path.as_deref(), *offset, *size, false)
            }
            Secret::Keyring(name) => key_in_keyring(name),
            _ => Err(Errno::EINVAL),
        }
    }

    /// The volume key, and the slot
    fn volume_key(&self, s: &Secret, slot: c_int) -> Result<(c_int, Erased)> {
        match s {
            Secret::Key(Some(key)) | Secret::Signed { key, .. } => Ok((0, key.clone())),
            Secret::Key(None) | Secret::New(_) => {
                let own = self.cd.own_volume_key();
                own.map(|k| (0, k)).ok_or(Errno::EINVAL)
            }
            Secret::KeyInKeyring(name) => key_in_keyring(name).map(|k| (0, k)),
            Secret::Token {
                id,
                kind,
                pin,
                usrptr,
            } => {
                CURRENT.store(std::ptr::from_ref(self).cast_mut(), Ordering::Relaxed);
                self.luks2(|l| {
                    let opened =
                        unsafe { l.open_by_token(*id, kind.as_deref(), pin.as_deref(), *usrptr) }?;
                    Ok((opened.slot.cast_signed(), opened.key))
                })
            }
            s => self.cd.volume_key_get(slot, &self.passphrase(s)?),
        }
    }

    fn activate(&self, name: Option<&str>, slot: c_int, s: &Secret, flags: u32) -> Result<c_int> {
        const REFRESH: u32 = 1 << 18;
        if flags & REFRESH != 0 {
            missing("CRYPT_ACTIVATE_REFRESH");
            return Err(Errno::ENOTSUP);
        }
        // IV_LARGE_SECTORS, RECALCULATE_RESET, TASKLETS and ERROR_AS_CORRUPTION
        if flags & (1 << 22 | 1 << 26 | 1 << 27 | 1 << 29) != 0 {
            missing("flags to activate that systemd does not use");
            return Err(Errno::ENOTSUP);
        }
        if flags & 1 << 16 != 0 {
            return self.open_unbound(name, slot, s);
        }
        let crashed =
            self.luks2(|l| Ok(l.metadata().reencryption() == luks2::reencrypt::Status::Crash));
        if crashed == Ok(true) {
            missing("a reencryption that was interrupted");
        }
        match s {
            Secret::New(_) => self.cd.activate_by_volume_key(name, &[], flags).map(|()| 0),
            Secret::Key(key) => {
                let key = key.as_deref().unwrap_or_default();
                self.cd.activate_by_volume_key(name, key, flags).map(|()| 0)
            }
            Secret::Signed { key, signature } => {
                let name = name.unwrap_or_default();
                self.cd
                    .activate_by_signed_key(name, key, signature, flags)
                    .map(|()| 0)
            }
            Secret::KeyInKeyring(key) => {
                let key = key_in_keyring(key)?;
                self.cd
                    .activate_by_volume_key(name, &key, flags)
                    .map(|()| 0)
            }
            Secret::Token {
                id,
                kind,
                pin,
                usrptr,
            } => {
                CURRENT.store(std::ptr::from_ref(self).cast_mut(), Ordering::Relaxed);
                let kind = kind
                    .as_ref()
                    .map(|k| std::ffi::CString::new(k.as_str()).unwrap());
                unsafe {
                    self.cd.activate_by_token(
                        name,
                        *id,
                        kind.as_deref(),
                        pin.as_deref(),
                        *usrptr,
                        flags,
                    )
                }
            }
            s => self
                .cd
                .activate_by_passphrase(name, slot, &self.passphrase(s)?, flags),
        }
    }

    /// Only `cryptsetup open --unbound --test-passphrase` wants to know whether a passphrase is one for a key that is not that of the volume.
    fn open_unbound(&self, name: Option<&str>, slot: c_int, s: &Secret) -> Result<c_int> {
        if name.is_some() {
            return Err(Errno::EINVAL);
        }
        if !matches!(
            s,
            Secret::Passphrase(_) | Secret::Keyfile { .. } | Secret::Keyring(_)
        ) || self.cd.header_type() != Some(CRYPT_LUKS2)
        {
            missing("CRYPT_ACTIVATE_ALLOW_UNBOUND_KEY with this secret or header");
            return Err(Errno::ENOTSUP);
        }
        let passphrase = self.passphrase(s)?;
        let opened = self.luks2(|l| l.open(slot, &passphrase, true))?;
        Ok(opened.slot.cast_signed())
    }

    fn resume(&self, name: &str, slot: c_int, s: &Secret) -> Result<c_int> {
        let (slot, key) = self.volume_key(s, slot)?;
        self.cd.resume_by_volume_key(name, &key).map(|()| slot)
    }

    fn add(
        &self,
        old_slot: c_int,
        old: &Secret,
        slot: c_int,
        new: &Secret,
        flags: u32,
    ) -> Result<c_int> {
        const NO_SEGMENT: u32 = 1;
        const SET: u32 = 2;
        const REUSE: u32 = 4;
        if flags & (NO_SEGMENT | SET) == NO_SEGMENT | SET {
            return Err(Errno::EINVAL);
        }
        if flags & SET != 0 {
            missing("another volume key for the volume");
            return Err(Errno::ENOTSUP);
        }
        if let Secret::Token { .. } = new {
            missing("a new slot for a token");
            return Err(Errno::ENOTSUP);
        }
        self.only_luks2("a new slot")?;
        let key = match old {
            // One that is made here
            Secret::New(size) if flags & NO_SEGMENT != 0 => {
                sd_basic::random_util::crypto_random_bytes_allocate_iovec(*size)?.into()
            }
            _ => self.volume_key(old, old_slot)?.1,
        };
        let passphrase = self.passphrase(new)?;
        if flags & NO_SEGMENT == 0 {
            return self.cd.keyslot_add_by_volume_key(slot, &key, &passphrase);
        }
        let known = |l: &mut luks2::Luks2| {
            let m = l.metadata();
            let mut ids = m.all("digests").map(|(id, _)| id);
            Ok(ids.any(|id| luks2::keyslot::verify_digest(m, id, &key).is_ok()))
        };
        if flags & REUSE == 0 && self.luks2(known)? {
            missing("a second digest for the same key");
            return Err(Errno::ENOTSUP);
        }
        self.cd.keyslot_add_by_key(slot, &key, true, &passphrase)
    }

    /// `crypt_keyslot_change_by_passphrase()`: the new slot takes the place of the old one.
    fn change(&self, old: c_int, new: c_int, from: &[u8], to: &[u8]) -> Result<c_int> {
        self.only_luks2("another passphrase")?;
        let (old, key) = self.cd.volume_key_get(old, from)?;
        let in_place = new == CRYPT_ANY_SLOT || new == old;
        let has_room = self
            .luks2(|l| Ok(luks2::keyslot::find_area(l.metadata(), key.len() as u32).is_some()))?;
        if in_place && !has_room {
            missing("another passphrase in a slot if there is no room for a second one");
            return Err(Errno::ENOTSUP);
        }
        // It need not be the key of the volume.
        let added = self.cd.keyslot_add_by_key(
            if in_place { CRYPT_ANY_SLOT } else { new },
            &key,
            true,
            to,
        )?;
        let (a, b) = (old.cast_unsigned(), added.cast_unsigned());
        self.luks2(|l| {
            l.change(|m| {
                let tokens: Vec<u32> = m.all("tokens").map(|(id, _)| id).collect();
                for t in tokens {
                    if json::has(m.get("tokens", t).and_then(|t| t.get("keyslots")), a) {
                        m.assign_token(t, b, true)?;
                    }
                }
                if in_place {
                    let [x, y] =
                        [a, b].map(|s| Value::Object(m.get("keyslots", s).unwrap().clone()));
                    m.insert("keyslots", a, y)?;
                    m.insert("keyslots", b, x)?;
                }
                Ok(())
            })
        })?;
        self.cd
            .keyslot_destroy(if in_place { added } else { old })?;
        Ok(if in_place { old } else { added })
    }
}

fn erased(p: *const c_char, size: usize) -> Erased {
    Erased::from(bytes(p, size).to_vec())
}

fn signed_key(
    key: *const c_char,
    size: usize,
    signature: *const c_char,
    signature_size: usize,
) -> Secret {
    if signature.is_null() {
        volume_key(key, size)
    } else {
        Secret::Signed {
            key: erased(key, size),
            signature: erased(signature, signature_size),
        }
    }
}

fn volume_key(key: *const c_char, size: usize) -> Secret {
    if key.is_null() {
        Secret::New(size)
    } else {
        Secret::Key(Some(erased(key, size)))
    }
}

fn file(path: *const c_char, size: usize, offset: u64) -> Secret {
    Secret::Keyfile {
        path: string(path).map(str::to_owned),
        offset,
        size,
    }
}

fn context(out: *mut *mut KeyslotContext, secret: Secret) -> c_int {
    let c = Box::new(KeyslotContext {
        secret,
        error: Cell::new(0),
    });
    unsafe { out.write(Box::into_raw(c)) };
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_keyslot_context_init_by_passphrase(
    _cd: *mut Context,
    passphrase: *const c_char,
    size: usize,
    out: *mut *mut KeyslotContext,
) -> c_int {
    context(out, Secret::Passphrase(erased(passphrase, size)))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_keyslot_context_init_by_keyfile(
    _cd: *mut Context,
    path: *const c_char,
    size: usize,
    offset: u64,
    out: *mut *mut KeyslotContext,
) -> c_int {
    context(out, file(path, size, offset))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_keyslot_context_init_by_token(
    _cd: *mut Context,
    id: c_int,
    kind: *const c_char,
    pin: *const c_char,
    pin_size: usize,
    usrptr: *mut c_void,
    out: *mut *mut KeyslotContext,
) -> c_int {
    let pin = (!pin.is_null()).then(|| erased(pin, pin_size));
    context(
        out,
        Secret::Token {
            id,
            kind: string(kind).map(str::to_owned),
            pin,
            usrptr,
        },
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_keyslot_context_init_by_volume_key(
    _cd: *mut Context,
    key: *const c_char,
    size: usize,
    out: *mut *mut KeyslotContext,
) -> c_int {
    context(out, volume_key(key, size))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_keyslot_context_init_by_signed_key(
    _cd: *mut Context,
    key: *const c_char,
    size: usize,
    signature: *const c_char,
    signature_size: usize,
    out: *mut *mut KeyslotContext,
) -> c_int {
    context(out, signed_key(key, size, signature, signature_size))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_keyslot_context_init_by_keyring(
    _cd: *mut Context,
    name: *const c_char,
    out: *mut *mut KeyslotContext,
) -> c_int {
    context(
        out,
        Secret::Keyring(string(name).unwrap_or_default().to_owned()),
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_keyslot_context_init_by_vk_in_keyring(
    _cd: *mut Context,
    name: *const c_char,
    out: *mut *mut KeyslotContext,
) -> c_int {
    context(
        out,
        Secret::KeyInKeyring(string(name).unwrap_or_default().to_owned()),
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_keyslot_context_free(kc: *mut KeyslotContext) {
    if !kc.is_null() {
        drop(unsafe { Box::from_raw(kc) });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_keyslot_context_get_error(kc: *mut KeyslotContext) -> c_int {
    unsafe { kc.as_ref() }.map_or(-libc::EINVAL, |k| k.error.get())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_keyslot_context_set_pin(
    _cd: *mut Context,
    new: *const c_char,
    size: usize,
    kc: *mut KeyslotContext,
) -> c_int {
    match unsafe { kc.as_mut() }.map(|k| &mut k.secret) {
        Some(Secret::Token { pin, .. }) => {
            *pin = Some(erased(new, size));
            0
        }
        _ => -libc::EINVAL,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_keyslot_context_get_type(kc: *const KeyslotContext) -> c_int {
    match unsafe { kc.as_ref() }.map(|k| &k.secret) {
        None => -libc::EINVAL,
        Some(Secret::Passphrase(_)) => 1,
        Some(Secret::Keyfile { .. }) => 2,
        Some(Secret::Token { .. }) => 3,
        Some(Secret::Key(_) | Secret::New(_)) => 4,
        Some(Secret::Keyring(_)) => 5,
        Some(Secret::KeyInKeyring(_)) => 6,
        Some(Secret::Signed { .. }) => 7,
    }
}

fn with(kc: *mut KeyslotContext, f: impl FnOnce(&Secret) -> Result<c_int>) -> c_int {
    let Some(kc) = (unsafe { kc.as_ref() }) else {
        return -libc::EINVAL;
    };
    let r = code(f(&kc.secret));
    kc.error.set(r.min(0));
    r
}

type Kc = *mut KeyslotContext;
type Str = *const c_char;

export! {
    fn crypt_activate_by_keyslot_context(cd, name: Str, slot: c_int, kc: Kc, _more: c_int, _more_kc: Kc, flags: u32) -> c_int {
        with(kc, |s| {
            if is_reencrypted(cd) && matches!(s, Secret::Key(_) | Secret::New(_) | Secret::KeyInKeyring(_)) {
                missing("two volume keys");
            }
            cd.activate(string(name), slot, s, flags)
        })
    }

    fn crypt_activate_by_passphrase(cd, name: Str, slot: c_int, passphrase: Str, size: usize, flags: u32) -> c_int {
        code(cd.activate(string(name), slot, &Secret::Passphrase(erased(passphrase, size)), flags))
    }

    fn crypt_activate_by_keyfile_device_offset(
        cd, name: Str, slot: c_int, path: Str, size: usize, offset: u64, flags: u32,
    ) -> c_int {
        code(cd.activate(string(name), slot, &file(path, size, offset), flags))
    }

    fn crypt_activate_by_keyfile_offset(cd, name: Str, slot: c_int, path: Str, size: usize, offset: usize, flags: u32) -> c_int {
        code(cd.activate(string(name), slot, &file(path, size, offset as u64), flags))
    }

    fn crypt_activate_by_keyfile(cd, name: Str, slot: c_int, path: Str, size: usize, flags: u32) -> c_int {
        code(cd.activate(string(name), slot, &file(path, size, 0), flags))
    }

    fn crypt_activate_by_volume_key(cd, name: Str, key: Str, size: usize, flags: u32) -> c_int {
        let key = (!key.is_null()).then(|| erased(key, size));
        code(cd.activate(string(name), CRYPT_ANY_SLOT, &Secret::Key(key), flags))
    }

    fn crypt_activate_by_signed_key(
        cd, name: Str, key: Str, size: usize, signature: Str, signature_size: usize, flags: u32,
    ) -> c_int {
        let secret = signed_key(key, size, signature, signature_size);
        code(cd.activate(string(name), CRYPT_ANY_SLOT, &secret, flags))
    }

    fn crypt_activate_by_keyring(cd, name: Str, key: Str, slot: c_int, flags: u32) -> c_int {
        code(cd.activate(string(name), slot, &Secret::Keyring(string(key).unwrap_or_default().to_owned()), flags))
    }

    fn crypt_activate_by_token(cd, name: Str, id: c_int, usrptr: *mut c_void, flags: u32) -> c_int {
        code(cd.activate(string(name), CRYPT_ANY_SLOT, &Secret::Token { id, kind: None, pin: None, usrptr }, flags))
    }

    fn crypt_activate_by_token_pin(
        cd, name: Str, kind: Str, id: c_int, pin: Str, pin_size: usize, usrptr: *mut c_void, flags: u32,
    ) -> c_int {
        let pin = (!pin.is_null()).then(|| erased(pin, pin_size));
        let secret = Secret::Token { id, kind: string(kind).map(str::to_owned), pin, usrptr };
        code(cd.activate(string(name), CRYPT_ANY_SLOT, &secret, flags))
    }

    fn crypt_resume_by_keyslot_context(cd, name: Str, slot: c_int, kc: Kc) -> c_int {
        with(kc, |s| cd.resume(&name_of(name), slot, s))
    }

    fn crypt_resume_by_passphrase(cd, name: Str, slot: c_int, passphrase: Str, size: usize) -> c_int {
        let secret = Secret::Passphrase(erased(passphrase, size));
        code(cd.resume(&name_of(name), slot, &secret))
    }

    fn crypt_resume_by_keyfile_device_offset(cd, name: Str, slot: c_int, path: Str, size: usize, offset: u64) -> c_int {
        code(cd.resume(&name_of(name), slot, &file(path, size, offset)))
    }

    fn crypt_resume_by_keyfile_offset(cd, name: Str, slot: c_int, path: Str, size: usize, offset: usize) -> c_int {
        code(cd.resume(&name_of(name), slot, &file(path, size, offset as u64)))
    }

    fn crypt_resume_by_keyfile(cd, name: Str, slot: c_int, path: Str, size: usize) -> c_int {
        code(cd.resume(&name_of(name), slot, &file(path, size, 0)))
    }

    fn crypt_resume_by_volume_key(cd, name: Str, key: Str, size: usize) -> c_int {
        done(cd.cd.resume_by_volume_key(&name_of(name), bytes(key, size)))
    }

    fn crypt_resume_by_token_pin(
        cd, name: Str, kind: Str, id: c_int, pin: Str, pin_size: usize, usrptr: *mut c_void,
    ) -> c_int {
        let pin = (!pin.is_null()).then(|| erased(pin, pin_size));
        let secret = Secret::Token { id, kind: string(kind).map(str::to_owned), pin, usrptr };
        code(cd.resume(&name_of(name), CRYPT_ANY_SLOT, &secret))
    }

    fn crypt_volume_key_get(cd, slot: c_int, key: *mut c_char, size: *mut usize, passphrase: Str, passphrase_size: usize) -> c_int {
        let found = if passphrase.is_null() {
            cd.volume_key(&Secret::Key(None), slot)
        } else {
            cd.cd.volume_key_get(slot, bytes(passphrase, passphrase_size))
        };
        code(give_key(found, key, size))
    }

    fn crypt_volume_key_get_by_keyslot_context(cd, slot: c_int, key: *mut c_char, size: *mut usize, kc: Kc) -> c_int {
        if kc.is_null() {
            return code(give_key(cd.volume_key(&Secret::Key(None), slot), key, size));
        }
        with(kc, |s| match s {
            Secret::Key(_) | Secret::New(_) => Err(Errno::EINVAL),
            s => give_key(cd.volume_key(s, slot), key, size),
        })
    }

    fn crypt_volume_key_verify(cd, key: Str, size: usize) -> c_int {
        done(cd.cd.verify_volume_key(bytes(key, size)))
    }

    // Slots

    fn crypt_keyslot_add_by_keyslot_context(cd, old: c_int, kc: Kc, slot: c_int, new_kc: Kc, flags: u32) -> c_int {
        with(kc, |from| Ok(with(new_kc, |to| cd.add(old, from, slot, to, flags))))
    }

    fn crypt_keyslot_add_by_passphrase(cd, slot: c_int, old: Str, old_size: usize, new: Str, new_size: usize) -> c_int {
        let (old, new) = (Secret::Passphrase(erased(old, old_size)), Secret::Passphrase(erased(new, new_size)));
        code(cd.add(CRYPT_ANY_SLOT, &old, slot, &new, 0))
    }

    fn crypt_keyslot_add_by_keyfile_device_offset(
        cd, slot: c_int, old: Str, old_size: usize, old_offset: u64, new: Str, new_size: usize, new_offset: u64,
    ) -> c_int {
        code(cd.add(CRYPT_ANY_SLOT, &file(old, old_size, old_offset), slot, &file(new, new_size, new_offset), 0))
    }

    fn crypt_keyslot_add_by_keyfile_offset(
        cd, slot: c_int, old: Str, old_size: usize, old_offset: usize, new: Str, new_size: usize, new_offset: usize,
    ) -> c_int {
        let (old, new) = (file(old, old_size, old_offset as u64), file(new, new_size, new_offset as u64));
        code(cd.add(CRYPT_ANY_SLOT, &old, slot, &new, 0))
    }

    fn crypt_keyslot_add_by_keyfile(cd, slot: c_int, old: Str, old_size: usize, new: Str, new_size: usize) -> c_int {
        code(cd.add(CRYPT_ANY_SLOT, &file(old, old_size, 0), slot, &file(new, new_size, 0), 0))
    }

    fn crypt_keyslot_add_by_volume_key(cd, slot: c_int, key: Str, size: usize, passphrase: Str, passphrase_size: usize) -> c_int {
        let new = Secret::Passphrase(erased(passphrase, passphrase_size));
        code(cd.add(CRYPT_ANY_SLOT, &volume_key(key, size), slot, &new, 0))
    }

    fn crypt_keyslot_add_by_key(
        cd, slot: c_int, key: Str, size: usize, passphrase: Str, passphrase_size: usize, flags: u32,
    ) -> c_int {
        let new = Secret::Passphrase(erased(passphrase, passphrase_size));
        code(cd.add(CRYPT_ANY_SLOT, &volume_key(key, size), slot, &new, flags))
    }

    fn crypt_keyslot_change_by_passphrase(
        cd, old: c_int, new: c_int, from: Str, from_size: usize, to: Str, to_size: usize,
    ) -> c_int {
        code(cd.change(old, new, bytes(from, from_size), bytes(to, to_size)))
    }

    fn crypt_keyslot_destroy(cd, slot: c_int) -> c_int {
        done(cd.only_luks2("destroying a slot").and_then(|()| cd.cd.keyslot_destroy(slot)))
    }

    fn crypt_keyslot_status(cd, slot: c_int) -> c_int {
        cd.cd.keyslot_status(slot)
    }

    fn crypt_keyslot_get_priority(cd, slot: c_int) -> c_int {
        let priority = cd.luks2(|l| Ok(l.metadata().priority(slot.cast_unsigned())));
        priority.ok().flatten().map_or(-1, |p| p as c_int)
    }

    fn crypt_keyslot_set_priority(cd, slot: c_int, priority: c_int) -> c_int {
        if !(0..=2).contains(&priority) {
            return -libc::EINVAL;
        }
        done(cd.luks2(|l| l.change(|m| {
            let mut k = m.get("keyslots", slot.cast_unsigned()).ok_or(Errno::EINVAL)?.clone();
            if i64::from(priority) == PRIORITY_NORMAL {
                k.shift_remove("priority");
            } else {
                k.insert("priority".to_owned(), priority.into());
            }
            m.insert("keyslots", slot.cast_unsigned(), Value::Object(k))
        })))
    }

    fn crypt_keyslot_area(cd, slot: c_int, offset: *mut u64, size: *mut u64) -> c_int {
        done(cd.luks2(|l| {
            let area = l.metadata().area(slot.cast_unsigned()).ok_or(Errno::ENOENT)?;
            unsafe { offset.write(area.offset) };
            unsafe { size.write(area.size) };
            Ok(())
        }))
    }

    fn crypt_keyslot_get_key_size(cd, slot: c_int) -> c_int {
        let size = cd.luks2(|l| l.metadata().key_size_of_slot(slot.cast_unsigned()).ok_or(Errno::EINVAL));
        code(size.map(u32::cast_signed))
    }

    fn crypt_keyslot_set_encryption(cd, cipher: Str, key_size: usize) -> c_int {
        let cipher = string(cipher).unwrap_or_default();
        done(cd.cd.set_slot_cipher(cipher, key_size).map(|()| {
            cd.slot_cipher.replace(Some(luks2::keyslot::SlotCipher { cipher: cipher.to_owned(), key_size }));
        }))
    }

    fn crypt_keyslot_get_encryption(cd, slot: c_int, key_size: *mut usize) -> Str {
        let own = cd.cd.volume_key_size().ok();
        let found = cd.luks2(|l| {
            if slot == CRYPT_ANY_SLOT {
                let c = cd.slot_cipher.borrow().clone().unwrap_or_else(|| l.slot_cipher(own));
                return Ok((c.cipher, c.key_size));
            }
            let area = l.metadata().get("keyslots", slot.cast_unsigned()).and_then(|k| k.get("area"));
            let area = area.ok_or(Errno::ENOENT)?;
            let size = area["key_size"].as_u64().unwrap_or(0) as usize;
            Ok((area["encryption"].as_str().unwrap_or_default().to_owned(), size))
        });
        let Ok((cipher, size)) = found else { return std::ptr::null() };
        unsafe { key_size.write(size) };
        cd.keep("crypt_keyslot_get_encryption", Some(cipher))
    }

    fn crypt_keyslot_get_pbkdf(cd, slot: c_int, pbkdf: *mut CryptPbkdfType) -> c_int {
        if slot == CRYPT_ANY_SLOT || pbkdf.is_null() {
            return -libc::EINVAL;
        }
        let found = cd.luks2(|l| {
            let slot = l.metadata().get("keyslots", slot.cast_unsigned()).ok_or(Errno::ENOENT)?;
            Ok(slot["kdf"].clone())
        });
        let kdf = match found {
            Ok(k) => k,
            Err(e) => return -(e as c_int),
        };
        let number = |name: &str| kdf[name].as_u64().unwrap_or(0) as u32;
        let is_pbkdf2 = kdf["type"] == "pbkdf2";
        let new = CryptPbkdfType {
            kind: cd.keep("crypt_keyslot_get_pbkdf", kdf["type"].as_str().map(str::to_owned)),
            hash: cd.keep("crypt_keyslot_get_pbkdf, hash", kdf["hash"].as_str().map(str::to_owned)),
            time_ms: 0,
            iterations: number(if is_pbkdf2 { "iterations" } else { "time" }),
            max_memory_kb: number("memory"),
            parallel_threads: number("cpus"),
            flags: 0,
        };
        unsafe { pbkdf.write(new) };
        0
    }

    // Tokens

    fn crypt_token_json_get(cd, id: c_int, json: *mut Str) -> c_int {
        match cd.cd.token_json_get(id) {
            Ok(t) => {
                unsafe { json.write(cd.keep("crypt_token_json_get", Some(t))) };
                id
            }
            Err(e) => -(e as c_int),
        }
    }

    fn crypt_token_json_set(cd, id: c_int, json: Str) -> c_int {
        code(cd.cd.token_json_set(id, string(json)))
    }

    fn crypt_token_status(cd, id: c_int, kind: *mut Str) -> c_int {
        let (status, name) = cd.cd.token_status(id);
        if !kind.is_null() && name.is_some() {
            unsafe { kind.write(cd.keep("crypt_token_status", name)) };
        }
        status
    }

    fn crypt_token_luks2_keyring_set(cd, id: c_int, params: *const CryptTokenParamsLuks2Keyring) -> c_int {
        let name = unsafe { params.as_ref() }.and_then(|p| string(p.key_description)).unwrap_or_default();
        let json = serde_json::json!({"type": "luks2-keyring", "keyslots": [], "key_description": name});
        code(cd.cd.token_json_set(id, Some(&json.to_string())))
    }

    fn crypt_token_luks2_keyring_get(cd, id: c_int, params: *mut CryptTokenParamsLuks2Keyring) -> c_int {
        let json = cd.cd.token_json_get(id).ok().and_then(|j| serde_json::from_str::<Value>(&j).ok());
        let Some(name) = json.as_ref().and_then(|j| j.get("key_description")?.as_str()) else {
            return -libc::EINVAL;
        };
        let name = cd.keep("crypt_token_luks2_keyring_get", Some(name.to_owned()));
        unsafe { (*params).key_description = name };
        id
    }

    fn crypt_token_assign_keyslot(cd, id: c_int, slot: c_int) -> c_int {
        assign(cd, id, slot, true)
    }

    fn crypt_token_unassign_keyslot(cd, id: c_int, slot: c_int) -> c_int {
        assign(cd, id, slot, false)
    }

    fn crypt_token_is_assigned(cd, id: c_int, slot: c_int) -> c_int {
        // cryptsetup looks for the end of the tokens with this.
        if !(0..32).contains(&id) || !(0..32).contains(&slot) {
            return -libc::EINVAL;
        }
        done(cd.luks2(|l| {
            let token = l.metadata().get("tokens", id.cast_unsigned()).ok_or(Errno::ENOENT)?;
            let assigned = json::has(token.get("keyslots"), slot.cast_unsigned());
            if assigned { Ok(()) } else { Err(Errno::ENOENT) }
        }))
    }

    fn crypt_set_keyring_to_link(cd, name: Str, old_name: Str, kind: Str, keyring: Str) -> c_int {
        if !old_name.is_null() || name.is_null() {
            return missing("crypt_set_keyring_to_link() for two keys, or none");
        }
        done(cd.cd.set_keyring_to_link(string(name).unwrap_or_default(), string(kind), string(keyring)))
    }
}

fn assign(cd: &Context, id: c_int, slot: c_int, there: bool) -> c_int {
    let slots: Vec<c_int> = if slot == CRYPT_ANY_SLOT {
        let all = cd.luks2(|l| {
            Ok(l.metadata()
                .all("keyslots")
                .map(|(s, _)| s.cast_signed())
                .collect())
        });
        all.unwrap_or_default()
    } else {
        vec![slot]
    };
    let r = cd.luks2(|l| slots.iter().try_for_each(|s| l.assign_token(id, *s, there)));
    code(r.map(|()| id))
}

fn give_key(r: Result<(c_int, Erased)>, key: *mut c_char, size: *mut usize) -> Result<c_int> {
    let (slot, k) = r?;
    if k.len() > unsafe { *size } {
        return Err(Errno::ENOMEM);
    }
    unsafe {
        key.cast::<u8>()
            .copy_from_nonoverlapping(k.as_ptr(), k.len())
    };
    unsafe { size.write(k.len()) };
    Ok(slot)
}

#[unsafe(no_mangle)]
pub extern "C" fn crypt_keyslot_max(kind: Str) -> c_int {
    match text(kind) {
        Some(k) if k == CRYPT_LUKS2 => 32,
        Some(k) if k == CRYPT_LUKS1 => 8,
        _ => -libc::EINVAL,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn crypt_token_max(kind: Str) -> c_int {
    if text(kind) == Some(CRYPT_LUKS2) {
        32
    } else {
        -libc::EINVAL
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn crypt_token_external_path() -> Str {
    std::ptr::null()
}

#[unsafe(no_mangle)]
pub extern "C" fn crypt_token_set_external_path(_path: Str) -> c_int {
    missing("plugins for tokens")
}

#[unsafe(no_mangle)]
pub extern "C" fn crypt_token_external_disable() {}

/// `crypt_token_handler`
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CryptTokenHandler {
    name: Str,
    open: Option<
        unsafe extern "C" fn(
            *mut Context,
            c_int,
            *mut *mut c_char,
            *mut usize,
            *mut c_void,
        ) -> c_int,
    >,
    buffer_free: Option<unsafe extern "C" fn(*mut c_void, usize)>,
    validate: Option<unsafe extern "C" fn(*mut Context, Str) -> c_int>,
    dump: *const c_void,
}

unsafe impl Send for CryptTokenHandler {}
unsafe impl Sync for CryptTokenHandler {}

impl token::Handler for CryptTokenHandler {
    unsafe fn open(
        &self,
        id: c_int,
        _json: &str,
        pin: Option<&[u8]>,
        usrptr: *mut c_void,
    ) -> Result<Erased> {
        if pin.is_some() {
            return Err(Errno::ENOENT);
        }
        let (mut buffer, mut size) = (null_mut(), 0);
        let r = unsafe {
            self.open.unwrap()(
                CURRENT.load(Ordering::Relaxed),
                id,
                &raw mut buffer,
                &raw mut size,
                usrptr,
            )
        };
        if r != 0 {
            return Err(Errno::from_raw(r.abs()));
        }
        let key = erased(buffer, size);
        match self.buffer_free {
            Some(f) => unsafe { f(buffer.cast(), size) },
            None => unsafe { libc::free(buffer.cast()) },
        }
        Ok(key)
    }

    fn validate(&self, json: &str) -> bool {
        let json = std::ffi::CString::new(json).unwrap();
        self.validate
            .is_none_or(|f| unsafe { f(CURRENT.load(Ordering::Relaxed), json.as_ptr()) } == 0)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_token_register(handler: *const CryptTokenHandler) -> c_int {
    let handler = unsafe { *handler };
    let (Some(name), true) = (string(handler.name), handler.open.is_some()) else {
        return -libc::EINVAL;
    };
    done(token::register(name, Box::leak(Box::new(handler))))
}
