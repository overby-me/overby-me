//! Volumes that are active.

use std::ffi::{c_char, c_int, c_void};

use sd_basic::{Errno, Result};
use sd_crypt::dm::Dm;
use sd_crypt::table::{CryptKey, CryptTable};
use sd_luks::*;

use crate::abi::{CryptActiveDevice, ProgressCallback, string};
use crate::{Context, device, done, export, missing, name_of};

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_status(_cd: *mut Context, name: *const c_char) -> c_int {
    match Dm::open().and_then(|dm| dm.open_count(&name_of(name))) {
        Err(_e) => 0,
        Ok(None) => 1,
        Ok(Some(0)) => 2,
        Ok(Some(_)) => 3,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_deactivate_by_name(
    cd: *mut Context,
    name: *const c_char,
    flags: u32,
) -> c_int {
    if flags & 4 != 0 {
        return missing("CRYPT_DEACTIVATE_DEFERRED_CANCEL");
    }
    let name = &name_of(name);
    done(match unsafe { cd.as_ref() } {
        Some(cd) => cd.cd.deactivate_by_name(name, flags),
        None => sd_luks::crypt_deactivate_by_name(name, flags),
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_deactivate(cd: *mut Context, name: *const c_char) -> c_int {
    unsafe { crypt_deactivate_by_name(cd, name, 0) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_wipe(
    _cd: *mut Context,
    path: *const c_char,
    pattern: c_int,
    offset: u64,
    length: u64,
    _block: usize,
    _flags: u32,
    _progress: Option<ProgressCallback>,
    _usrptr: *mut c_void,
) -> c_int {
    if pattern != 0 {
        return missing("crypt_wipe() with something else than zeros");
    }
    done(device(string(path).unwrap_or_default()).and_then(|d| {
        let length = if length == 0 {
            d.size()? - offset
        } else {
            length
        };
        d.zero(offset, length)
    }))
}

fn active(name: &str) -> Result<CryptActiveDevice> {
    let info = Dm::open()?.table(name)?.ok_or(Errno::ENODEV)?;
    let target = info.targets.first().ok_or(Errno::EINVAL)?;
    let table = CryptTable::parse(target).ok_or_else(|| {
        missing("the state of a device that is not one of dm-crypt");
        Errno::ENOTSUP
    })?;
    let mut flags = table.flags;
    for (set, flag) in [
        (info.readonly, CRYPT_ACTIVATE_READONLY),
        (info.suspended, 1 << 21),
        (
            matches!(table.key, CryptKey::Keyring { .. }),
            CRYPT_ACTIVATE_KEYRING_KEY,
        ),
    ] {
        if set {
            flags |= flag;
        }
    }
    let has_tags = table.integrity.is_some_and(|i| i.tag_size > 0);
    if has_tags && sd_crypt::crypt::integrity_name(&Dm::open()?, name).is_none() {
        flags |= CRYPT_ACTIVATE_INLINE_MODE;
    }
    let size = info.targets.iter().map(|t| t.size).sum();
    Ok(CryptActiveDevice {
        offset: table.offset,
        iv_offset: table.iv_offset,
        size,
        flags,
    })
}

export! {
    fn crypt_get_active_device(_cd, name: *const c_char, out: *mut CryptActiveDevice) -> c_int {
        done(active(&name_of(name)).map(|a| unsafe { out.write(a) }))
    }

    fn crypt_get_active_integrity_failures(_cd, _name: *const c_char) -> u64 {
        missing("crypt_get_active_integrity_failures");
        0
    }

    fn crypt_resize(cd, name: *const c_char, size: u64) -> c_int {
        done(cd.cd.resize(&name_of(name), size))
    }

    fn crypt_suspend(cd, name: *const c_char) -> c_int {
        done(cd.cd.suspend(&name_of(name)))
    }

    fn crypt_persistent_flags_get(cd, kind: c_int, flags: *mut u32) -> c_int {
        let found = cd.luks2(|l| Ok(if kind == 0 { l.flags() } else { l.metadata().requirements().bits() }));
        done(found.map(|f| unsafe { flags.write(f) }))
    }

    fn crypt_persistent_flags_set(cd, kind: c_int, flags: u32) -> c_int {
        if kind != 0 {
            return missing("crypt_persistent_flags_set() of requirements");
        }
        done(cd.cd.set_persistent_activation_flags(flags))
    }
}
