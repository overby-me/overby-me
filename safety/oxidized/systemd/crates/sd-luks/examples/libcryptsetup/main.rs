//! `libcryptsetup.so.12` on top of this crate, so that cryptsetup's programs and its own tests can run with it: docs/TESTING.md. It is only
//! for that, is never installed, and is not a replacement for the library: what systemd does not use is not there. A function that is
//! missing says so on the standard error output, `not in sd-luks: NAME`, so that a test that wants it is not taken for one that passed.
//!
//! With `$SD_LUKS_LOG` a program that needs such a function starts again from the beginning, with the real library, and that file has a
//! line for each program: `ours` or `library`, what was missing, and the arguments. So the scripts of cryptsetup run as they are.
//!
//! It is linked like a shared library, since rustc passes a version script of its own for a `cdylib`: build.rs.

#![no_main]
#![allow(
    clippy::missing_safety_doc,
    clippy::undocumented_unsafe_blocks,
    clippy::multiple_unsafe_ops_per_block,
    clippy::too_many_arguments,
    clippy::unwrap_used,
    reason = "the contract of every function here is that of libcryptsetup.h, and nobody but tests calls them"
)]

mod abi;
mod again;
mod dump;
mod keyfile;
mod slots;
mod state;

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::{null, null_mut};
use std::rc::Rc;

use abi::*;
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result};
use sd_crypt::device::Device;
use sd_luks::luks2::NewVolume;
use sd_luks::*;

/// `struct crypt_device`
pub struct Context {
    pub cd: CryptDevice,
    /// What the pointers that were returned last point to, by the function that did
    strings: RefCell<HashMap<&'static str, CString>>,
    pbkdf: RefCell<Option<(PbkdfType, Box<CryptPbkdfType>)>>,
    log: Option<(LogCallback, *mut c_void)>,
    confirm: Option<(Confirm, *mut c_void)>,
    header_device: Option<String>,
    rng: c_int,
    /// What somebody has set for the next slots
    pub slot_cipher: RefCell<Option<luks2::keyslot::SlotCipher>>,
    /// What somebody has set for the next header
    sizes: std::cell::Cell<(u64, u64)>,
}

type Confirm = unsafe extern "C" fn(*const c_char, *mut c_void) -> c_int;

static LOG: std::sync::Mutex<Option<(LogCallback, usize)>> = std::sync::Mutex::new(None);

pub fn missing(name: &str) -> c_int {
    again::with_the_library(name);
    eprintln!("not in sd-luks: {name}");
    -libc::ENOTSUP
}

pub fn code(r: Result<c_int>) -> c_int {
    r.unwrap_or_else(|e| -(e as c_int))
}

pub fn done(r: Result) -> c_int {
    code(r.map(|()| 0))
}

impl Context {
    pub fn new(cd: CryptDevice) -> *mut Self {
        Box::into_raw(Box::new(Self {
            cd,
            strings: RefCell::default(),
            pbkdf: RefCell::default(),
            log: None,
            confirm: None,
            header_device: None,
            rng: 0,
            slot_cipher: RefCell::default(),
            sizes: std::cell::Cell::default(),
        }))
    }

    /// Keeps a string for the caller until the next call of the same function.
    pub fn keep(&self, function: &'static str, s: Option<String>) -> *const c_char {
        let Some(s) = s.and_then(|s| CString::new(s).ok()) else {
            return null();
        };
        let mut strings = self.strings.borrow_mut();
        strings.insert(function, s);
        strings[function].as_ptr()
    }

    /// `EINVAL` without a message for something else
    pub fn luks2<T>(&self, f: impl FnOnce(&mut luks2::Luks2) -> Result<T>) -> Result<T> {
        if self.cd.header_type() != Some(CRYPT_LUKS2) {
            return Err(Errno::EINVAL);
        }
        self.cd.with_luks2(f)
    }
}

pub fn log(cd: Option<&Context>, level: c_int, message: &str) {
    let message = CString::new(message).unwrap_or_default();
    let own = cd.and_then(|c| c.log);
    let default = LOG.lock().unwrap().map(|(f, p)| (f, p as *mut c_void));
    match own.or(default) {
        Some((f, p)) => unsafe { f(level, message.as_ptr(), p) },
        None => eprintln!("{}", message.to_string_lossy().trim_end()),
    }
}

/// Functions with the names and the types of the library. `cd` is the context in each of them.
macro_rules! export {
    ($(fn $name:ident($cd:ident $(, $arg:ident: $t:ty)* $(,)?) -> $r:ty $body:block)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name($cd: *mut $crate::Context $(, $arg: $t)*) -> $r {
            let $cd = unsafe { $cd.as_ref() }.expect("a function was called without a context");
            $body
        }
    )*};
}
pub(crate) use export;

fn setup() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    again::began();
    ONCE.call_once(sd_basic::log::log_setup);
}

fn init(out: *mut *mut Context, f: impl FnOnce() -> Result<CryptDevice>) -> c_int {
    setup();
    match f() {
        Ok(cd) => {
            unsafe { out.write(Context::new(cd)) };
            0
        }
        Err(e) => -(e as c_int),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_init(out: *mut *mut Context, device: *const c_char) -> c_int {
    if device.is_null() {
        return missing("crypt_init() without a device");
    }
    init(out, || {
        CryptDevice::init(string(device).ok_or(Errno::EINVAL)?)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_init_data_device(
    out: *mut *mut Context,
    device: *const c_char,
    data_device: *const c_char,
) -> c_int {
    let device = string(device).unwrap_or_default();
    let r = init(out, || match string(data_device) {
        Some(data) => CryptDevice::init_data_device(device, data),
        None => CryptDevice::init(device),
    });
    if r == 0 && !data_device.is_null() {
        unsafe { (**out).header_device = Some(device.to_owned()) };
    }
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_init_by_name_and_header(
    out: *mut *mut Context,
    name: *const c_char,
    header: *const c_char,
) -> c_int {
    let r = init(out, || {
        let name = &name_of(name);
        if is_moving(name) {
            missing("an active volume that is being reencrypted");
        }
        let Some(header) = string(header) else {
            return CryptDevice::init_by_name(name);
        };
        // Nothing is read from the device with the data then, which may be suspended.
        let cd = sd_crypt::CryptDevice::init_by_name(name)?;
        let has_own = sd_crypt::crypt::integrity_name(&sd_crypt::dm::Dm::open()?, name).is_some();
        let data = cd.data_device()?;
        let below = has_own.then(|| sd_crypt::crypt::device_below(&data));
        let data = below.flatten().unwrap_or(data).path().to_owned();
        let new = || CryptDevice::init_data_device(header, &data);
        let with_header = new()?;
        let loaded = with_header.load(None);
        let of_header = with_header.uuid().unwrap_or_default().replace('-', "");
        let of_volume = cd.active_uuid().unwrap_or_default();
        if loaded.is_ok() && of_volume.contains(&of_header) {
            Ok(with_header)
        } else {
            new()
        }
    });
    if r == 0
        && let Some(header) = string(header)
    {
        unsafe { (**out).header_device = Some(header.to_owned()) };
    }
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_init_by_name(out: *mut *mut Context, name: *const c_char) -> c_int {
    unsafe { crypt_init_by_name_and_header(out, name, null()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_free(cd: *mut Context) {
    if !cd.is_null() {
        drop(unsafe { Box::from_raw(cd) });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_set_log_callback(
    cd: *mut Context,
    f: Option<LogCallback>,
    p: *mut c_void,
) {
    match unsafe { cd.as_mut() } {
        Some(cd) => cd.log = f.map(|f| (f, p)),
        None => *LOG.lock().unwrap() = f.map(|f| (f, p as usize)),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_set_confirm_callback(
    cd: *mut Context,
    f: Option<Confirm>,
    p: *mut c_void,
) {
    if let Some(cd) = unsafe { cd.as_mut() } {
        cd.confirm = f.map(|f| (f, p));
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_log(cd: *mut Context, level: c_int, message: *const c_char) {
    log(
        unsafe { cd.as_ref() },
        level,
        string(message).unwrap_or_default(),
    );
}

unsafe extern "C" {
    fn vsnprintf(
        buffer: *mut c_char,
        size: usize,
        format: *const c_char,
        arguments: std::ffi::VaList<'_>,
    ) -> c_int;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_logf(
    cd: *mut Context,
    level: c_int,
    format: *const c_char,
    arguments: ...
) {
    let mut buffer = [0 as c_char; 4096];
    let n = unsafe { vsnprintf(buffer.as_mut_ptr(), buffer.len() - 1, format, arguments) };
    // All but what is printed as it is ends with a newline.
    if level != 0 && (1..4094).contains(&n) {
        buffer[n as usize] = b'\n' as c_char;
    }
    unsafe { crypt_log(cd, level, buffer.as_ptr()) };
}

#[unsafe(no_mangle)]
pub extern "C" fn crypt_set_debug_level(level: c_int) {
    setup();
    let level = if level == 0 {
        sd_basic::log::LOG_INFO
    } else {
        sd_basic::log::LOG_DEBUG
    };
    sd_basic::log::log_set_max_level(level);
}

#[unsafe(no_mangle)]
pub extern "C" fn crypt_get_dir() -> *const c_char {
    c"/dev/mapper".as_ptr()
}

#[unsafe(no_mangle)]
pub extern "C" fn crypt_get_default_type() -> *const c_char {
    CRYPT_LUKS2.as_ptr()
}

#[unsafe(no_mangle)]
pub extern "C" fn crypt_memory_lock(_cd: *mut Context, _lock: c_int) -> c_int {
    0
}

// Memory that is erased

#[unsafe(no_mangle)]
pub extern "C" fn crypt_safe_alloc(size: usize) -> *mut c_void {
    if size == 0 {
        null_mut()
    } else {
        unsafe { libc::calloc(1, size) }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_safe_memzero(p: *mut c_void, size: usize) {
    if !p.is_null() {
        unsafe { libc::explicit_bzero(p, size) };
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_safe_free(p: *mut c_void) {
    if !p.is_null() {
        unsafe { libc::explicit_bzero(p, libc::malloc_usable_size(p)) };
        unsafe { libc::free(p) };
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_safe_realloc(p: *mut c_void, size: usize) -> *mut c_void {
    let new = crypt_safe_alloc(size);
    if !p.is_null() && !new.is_null() {
        let old = unsafe { libc::malloc_usable_size(p) };
        unsafe {
            new.cast::<u8>()
                .copy_from_nonoverlapping(p.cast(), old.min(size))
        };
    }
    unsafe { crypt_safe_free(p) };
    new
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_safe_memcpy(
    to: *mut c_void,
    from: *const c_void,
    size: usize,
) -> *mut c_void {
    unsafe { libc::memcpy(to, from, size) }
}

/// A copy that the caller frees with `crypt_safe_free()`
pub fn give(data: &[u8]) -> *mut c_char {
    let p = crypt_safe_alloc(data.len().max(1)).cast::<u8>();
    unsafe { p.copy_from_nonoverlapping(data.as_ptr(), data.len()) };
    p.cast()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_keyfile_device_read(
    _cd: *mut Context,
    path: *const c_char,
    key: *mut *mut c_char,
    key_size: *mut usize,
    offset: u64,
    size: usize,
    flags: u32,
) -> c_int {
    setup();
    unsafe { key.write(null_mut()) };
    unsafe { key_size.write(0) };
    match keyfile::read(string(path), offset, size, flags & 1 != 0) {
        Ok(k) => {
            unsafe { key.write(give(&k)) };
            unsafe { key_size.write(k.len()) };
            0
        }
        Err(e) => -(e as c_int),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_keyfile_read(
    cd: *mut Context,
    path: *const c_char,
    key: *mut *mut c_char,
    key_size: *mut usize,
    offset: usize,
    size: usize,
    flags: u32,
) -> c_int {
    unsafe { crypt_keyfile_device_read(cd, path, key, key_size, offset as u64, size, flags) }
}

// Headers

/// `CRYPT_COMPAT_LEGACY_INTEGRITY_DISCARD`, unless the superblock says otherwise
fn compatibility(cd: &Context) -> u32 {
    let mut b = [0; 28];
    let device = cd.cd.metadata_device();
    let is_integrity = cd.cd.header_type() == Some(CRYPT_INTEGRITY);
    if !is_integrity || device.and_then(|d| d.read_at(&mut b, 0)).is_err() || b[24] & 1 << 6 != 0 {
        0
    } else {
        1 << 3
    }
}

/// Only as systemd-repart does it: the data move towards the end to make room for the header
fn encrypt(
    cd: &Context,
    name: *const c_char,
    passphrase: &[u8],
    p: &CryptParamsReencrypt,
) -> c_int {
    let ours = name.is_null()
        && (p.mode, p.direction) == (1, 1)
        && string(p.resilience) == Some("datashift");
    if !ours {
        return missing("crypt_reencrypt_init_by_passphrase() other than offline encryption");
    }
    let new = Luks2NewKey {
        uuid: "",
        volume_key_size: 0,
        sector_size: unsafe { p.luks2.as_ref() }.map_or(512, |l| l.sector_size.max(512)),
        label: "",
        data_device: None,
        integrity: None,
    };
    let only = p.flags & 1 != 0;
    done(
        cd.cd
            .reencrypt_init_encrypt(passphrase, &new, p.data_shift, only),
    )
}

/// While `cryptsetup reencrypt` is at work there are devices of its own between the volume and the disk.
fn is_moving(name: &str) -> bool {
    use sd_crypt::dm::Dm;
    let Ok(dm) = Dm::open() else { return false };
    let Ok(Some(info)) = dm.table(name) else {
        return false;
    };
    info.targets.iter().any(|t| {
        let numbers = t.text().unwrap_or_default().split(' ');
        numbers.filter(|n| n.contains(':')).any(|n| {
            let below = sd_crypt::crypt::name_of(&format!("/dev/block/{n}"));
            let info = dm.table(&below).ok().flatten();
            !below.ends_with("_dif") && info.is_some_and(|i| i.uuid.starts_with("CRYPT-SUBDEV-"))
        })
    })
}

pub fn is_reencrypted(cd: &Context) -> bool {
    let online = luks2::metadata::Requirements::ONLINE_REENCRYPT;
    cd.luks2(|l| Ok(l.metadata().requirements().contains(online))) == Ok(true)
}

fn load_other(cd: &Context, kind: &CStr, params: *mut c_void) -> Result {
    if kind == CRYPT_VERITY {
        let Some(p) = (unsafe { params.cast::<CryptParamsVerity>().as_ref() }) else {
            return cd.cd.load(kind);
        };
        if p.flags & 2 != 0 {
            missing("checking verity in the program");
            return Err(Errno::ENOTSUP);
        }
        let salt = bytes(p.salt, p.salt_size as usize);
        let data_device = string(p.data_device).unwrap_or_default();
        let without = VerityWithoutHeader {
            hash_name: string(p.hash_name),
            data_device,
            salt: (!p.salt.is_null()).then_some(salt),
            salt_size: p.salt_size,
            hash_type: p.hash_type,
            data_block_size: p.data_block_size,
            hash_block_size: p.hash_block_size,
            data_size: p.data_size,
            uuid: None,
        };
        let verity = VerityParams {
            fec_device: string(p.fec_device),
            hash_area_offset: p.hash_area_offset,
            fec_area_offset: p.fec_area_offset,
            fec_roots: p.fec_roots,
        };
        let no_header = p.flags & 1 != 0;
        cd.cd.load_verity(&verity, no_header.then_some(&without))?;
        if !no_header && !data_device.is_empty() {
            cd.cd.set_data_device(data_device)?;
        }
        return Ok(());
    }
    if kind == CRYPT_INTEGRITY {
        let p = unsafe { params.cast::<CryptParamsIntegrity>().as_ref() };
        let ours = p.filter(|p| p.journal_integrity.is_null() && p.journal_crypt.is_null());
        let Some((p, algorithm)) = ours.and_then(|p| Some((p, string(p.integrity)?))) else {
            missing("crypt_load() of INTEGRITY without an algorithm, or with keys for the journal");
            return Err(Errno::ENOTSUP);
        };
        let (watermark, time) = (p.journal_watermark, p.journal_commit_time);
        return cd.cd.load_integrity(watermark, time, algorithm);
    }
    if kind == CRYPT_TCRYPT {
        let p = unsafe { params.cast::<CryptParamsTcrypt>().as_ref() }.ok_or(Errno::EINVAL)?;
        let files = 0..p.keyfiles_count as usize;
        let keyfiles: Vec<String> = files
            .filter_map(|i| Some(string(unsafe { *p.keyfiles.add(i) })?.to_owned()))
            .collect();
        return cd.cd.load_tcrypt(&TcryptParams {
            passphrase: bytes(p.passphrase, p.passphrase_size),
            keyfiles: &keyfiles,
            flags: p.flags,
            veracrypt_pim: p.veracrypt_pim,
        });
    }
    cd.cd.load(kind)
}

/// Only as systemd-repart does it: SHA-256, with a header, for a whole device
fn format_verity(cd: &Context, uuid: Option<&str>, params: *mut c_void) -> c_int {
    let Some(p) = (unsafe { params.cast::<CryptParamsVerity>().as_ref() }) else {
        return -libc::EINVAL;
    };
    let ours = string(p.hash_name) == Some("sha256")
        && (p.hash_type, p.hash_area_offset, p.data_size, p.flags) == (1, 0, 0, 0)
        && p.fec_device.is_null()
        && (!p.salt.is_null() || p.salt_size == 0);
    let Some(data) = string(p.data_device).filter(|_| ours) else {
        return missing("crypt_format() of VERITY as systemd does not do it");
    };
    let new = sd_basic::id128::sd_id128_randomize().to_uuid_string();
    let salt = bytes(p.salt, p.salt_size as usize);
    done(cd.cd.format_verity(
        uuid.unwrap_or(&new),
        data,
        p.data_block_size,
        p.hash_block_size,
        salt,
    ))
}

export! {
    fn crypt_load(cd, kind: *const c_char, params: *mut c_void) -> c_int {
        let r = match text(kind) {
            None => cd.cd.load(None),
            Some(k) if k == CRYPT_LUKS1 || k == CRYPT_LUKS2 => cd.cd.load(k),
            Some(k) if k == CRYPT_FVAULT2 => return missing("crypt_load() of FVAULT2"),
            Some(k) => load_other(cd, k, params),
        };
        if cd.cd.header_type() == Some(CRYPT_LUKS1) {
            again::loaded_luks1();
        }
        if r.is_ok() && is_reencrypted(cd) {
            again::loaded_reencryption();
        }
        done(r)
    }

    fn crypt_repair(cd, kind: *const c_char, _params: *mut c_void) -> c_int {
        let version = cd.cd.metadata_device().map(|d| luks2::header::version(&d));
        if version == Ok(1) {
            return missing("crypt_repair() of LUKS1");
        }
        if text(kind) == Some(CRYPT_LUKS1) {
            return -libc::EINVAL;
        }
        let r = cd.cd.repair();
        if is_reencrypted(cd) {
            again::loaded_reencryption();
        }
        done(r)
    }

    fn crypt_set_data_device(cd, device: *const c_char) -> c_int {
        done(cd.cd.set_data_device(string(device).unwrap_or_default()))
    }

    fn crypt_set_data_offset(cd, offset: u64) -> c_int {
        done(cd.cd.set_data_offset(offset))
    }

    fn crypt_set_metadata_size(cd, metadata: u64, keyslots: u64) -> c_int {
        let r = cd.cd.set_metadata_size(metadata, keyslots);
        if r.is_ok() {
            cd.sizes.set((metadata, keyslots));
        }
        done(r)
    }

    fn crypt_set_uuid(cd, uuid: *const c_char) -> c_int {
        let new = sd_basic::id128::sd_id128_randomize().to_uuid_string();
        let uuid = string(uuid).unwrap_or(&new);
        if uuid.len() != 36 || sd_basic::id128::sd_id128_from_string(uuid).is_err() {
            return -libc::EINVAL;
        }
        if cd.cd.header_type() == Some(CRYPT_LUKS1) {
            return missing("crypt_set_uuid() of LUKS1");
        }
        done(cd.luks2(|l| l.change_header(|h| { h.set_uuid(uuid); Ok(()) })))
    }

    fn crypt_set_label(cd, label: *const c_char, subsystem: *const c_char) -> c_int {
        let (label, subsystem) = (string(label).unwrap_or_default(), string(subsystem).unwrap_or_default());
        done(cd.luks2(|l| l.change_header(|h| h.set_labels(label, subsystem))))
    }

    fn crypt_header_restore(cd, kind: *const c_char, file: *const c_char) -> c_int {
        let file_version = device(string(file).unwrap_or_default()).map(|d| luks2::header::version(&d));
        if text(kind).is_some_and(|k| k != CRYPT_LUKS2) || file_version == Ok(1) {
            return missing("crypt_header_restore() of LUKS1");
        }
        if let Some((f, p)) = cd.confirm
            && unsafe { f(c"Restore?".as_ptr(), p) } == 0
        {
            return -libc::EINVAL;
        }
        done(cd.cd.header_restore(string(file).unwrap_or_default()))
    }

    fn crypt_header_backup(cd, kind: *const c_char, file: *const c_char) -> c_int {
        if cd.cd.header_type().is_none()
            && let Err(e) = cd.cd.load(None)
        {
            return -(e as c_int);
        }
        if text(kind).is_some_and(|k| k != CRYPT_LUKS2) || cd.cd.header_type() == Some(CRYPT_LUKS1) {
            return missing("crypt_header_backup() of LUKS1");
        }
        done(cd.luks2(|l| {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut header = vec![0; l.metadata().size().next_multiple_of(4096) as usize];
            l.device().read_at(&mut header, 0)?;
            let mut options = std::fs::OpenOptions::new();
            let file = options.write(true).create_new(true).mode(0o400).open(string(file).unwrap_or_default());
            file.and_then(|mut f| f.write_all(&header)).map_err(|_e| Errno::EINVAL)
        }))
    }

    fn crypt_format(
        cd,
        kind: *const c_char,
        cipher: *const c_char,
        mode: *const c_char,
        uuid: *const c_char,
        key: *const c_char,
        key_size: usize,
        params: *mut c_void,
    ) -> c_int {
        let kind = text(kind).unwrap_or_default();
        if kind == CRYPT_VERITY {
            return format_verity(cd, string(uuid), params);
        }
        if kind == CRYPT_INTEGRITY {
            return missing("crypt_format() of INTEGRITY");
        }
        if cipher.is_null() || mode.is_null() {
            return -libc::EINVAL;
        }
        let (cipher, mode) = (string(cipher).unwrap_or_default(), string(mode).unwrap_or_default());
        if kind == CRYPT_PLAIN {
            let p = unsafe { params.cast::<CryptParamsPlain>().as_ref() };
            if p.is_some_and(|p| p.size != 0) {
                return missing("a plain volume that is smaller than its device");
            }
            return done(cd.cd.format_plain(&PlainParams {
                cipher,
                cipher_mode: mode,
                hash: p.and_then(|p| string(p.hash)),
                volume_key_size: key_size,
                offset: p.map_or(0, |p| p.offset),
                skip: p.map_or(0, |p| p.skip),
                sector_size: p.map_or(0, |p| p.sector_size),
            }));
        }
        if kind != CRYPT_LUKS2 {
            return missing(&format!("crypt_format() of {}", kind.to_string_lossy()));
        }
        let random = sd_basic::random_util::crypto_random_bytes_allocate_iovec(key_size).map(Erased::from);
        let key = if key.is_null() { random } else { Ok(Erased::from(bytes(key, key_size).to_vec())) };
        let Ok(key) = key else { return -libc::EINVAL };
        let mut new = NewVolume { uuid: string(uuid), ..NewVolume::new(cipher, mode, &key) };
        let mut pbkdf = None;
        if let Some(p) = unsafe { params.cast::<CryptParamsLuks2>().as_ref() } {
            pbkdf = unsafe { p.pbkdf.as_ref() }.map(CryptPbkdfType::get);
            new.label = string(p.label).unwrap_or_default();
            new.subsystem = string(p.subsystem).unwrap_or_default();
            new.sector_size = p.sector_size;
            new.data_alignment = p.data_alignment as u64;
            new.integrity = string(p.integrity);
            let i = unsafe { p.integrity_params.as_ref() };
            new.integrity_key_size = i.map(|i| i.integrity_key_size).filter(|s| *s != 0);
            if let Some(data) = string(p.data_device) {
                let data = match Device::new(data) {
                    Ok(d) => d,
                    Err(e) => return -(e as c_int),
                };
                cd.cd.set_devices_for_format(data);
            }
        }
        done(cd.cd.format(pbkdf.as_ref(), &new))
    }

    // The volume

    fn crypt_get_type(cd) -> *const c_char {
        cd.cd.header_type().map_or(null(), CStr::as_ptr)
    }

    fn crypt_get_cipher(cd) -> *const c_char {
        let cipher = cd.cd.cipher();
        if cd.cd.header_type().is_none() && cipher.as_ref().is_some_and(|c| c.starts_with("capi:")) {
            missing("the cipher of an active volume with tags, without its header");
        }
        cd.keep("crypt_get_cipher", cipher)
    }

    fn crypt_get_cipher_mode(cd) -> *const c_char {
        cd.keep("crypt_get_cipher_mode", cd.cd.cipher_mode())
    }

    fn crypt_get_uuid(cd) -> *const c_char {
        cd.keep("crypt_get_uuid", cd.cd.uuid())
    }

    fn crypt_get_label(cd) -> *const c_char {
        cd.keep("crypt_get_label", cd.luks2(|l| Ok(l.header.label())).ok())
    }

    fn crypt_get_subsystem(cd) -> *const c_char {
        cd.keep("crypt_get_subsystem", cd.luks2(|l| Ok(l.header.subsystem())).ok())
    }

    fn crypt_get_metadata_device_name(cd) -> *const c_char {
        let (Ok(a), Ok(b)) = (cd.cd.metadata_device(), cd.cd.data_device()) else {
            return null();
        };
        let separate = (!a.is_same(&b)).then(|| a.path().to_owned());
        cd.keep("crypt_get_metadata_device_name", cd.header_device.clone().or(separate))
    }

    fn crypt_header_is_detached(cd) -> c_int {
        let (Ok(a), Ok(b)) = (cd.cd.metadata_device(), cd.cd.data_device()) else {
            return -libc::EINVAL;
        };
        c_int::from(!a.is_same(&b))
    }

    fn crypt_get_data_offset(cd) -> u64 {
        cd.cd.data_offset()
    }

    fn crypt_get_iv_offset(cd) -> u64 {
        cd.cd.iv_offset()
    }

    fn crypt_get_volume_key_size(cd) -> c_int {
        cd.cd.volume_key_size().map_or(0, |s| s as c_int)
    }

    fn crypt_get_old_volume_key_size(_cd) -> c_int {
        0
    }

    fn crypt_get_sector_size(cd) -> c_int {
        cd.cd.sector_size() as c_int
    }

    fn crypt_get_hw_encryption_type(_cd) -> c_int {
        0
    }

    fn crypt_get_hw_encryption_key_size(_cd) -> c_int {
        0
    }

    fn crypt_get_metadata_size(cd, metadata: *mut u64, keyslots: *mut u64) -> c_int {
        let sizes = if cd.cd.header_type().is_none() {
            Ok(cd.sizes.get())
        } else if cd.cd.header_type() == Some(CRYPT_LUKS1) {
            return missing("crypt_get_metadata_size() of LUKS1");
        } else {
            cd.luks2(|l| Ok((l.metadata().metadata_size(), l.metadata().keyslots_size())))
        };
        done(sizes.map(|(m, k)| {
            if !metadata.is_null() {
                unsafe { metadata.write(m) };
            }
            if !keyslots.is_null() {
                unsafe { keyslots.write(k) };
            }
        }))
    }

    fn crypt_get_integrity_info(cd, info: *mut CryptParamsIntegrity) -> c_int {
        if cd.cd.header_type() == Some(CRYPT_INTEGRITY) {
            return missing("crypt_get_integrity_info() of INTEGRITY");
        }
        let found = cd.luks2(|l| {
            let segment = l.metadata().default_segment().ok_or(Errno::EINVAL)?.1;
            let (kind, size) = segment.integrity().unwrap_or_default();
            Ok((kind.to_owned(), size, l.tag_size(), segment.sector_size()))
        });
        let (kind, key_size, tag_size, sector_size) = match found {
            Ok(f) => f,
            Err(_e) => return -libc::ENOTSUP,
        };
        let mut new: CryptParamsIntegrity = unsafe { std::mem::zeroed() };
        new.integrity_key_size = key_size.unwrap_or_else(|| sd_crypt::integrity::key_size(&kind, None).unwrap_or(0));
        new.integrity = cd.keep("crypt_get_integrity_info", Some(kind).filter(|k| !k.is_empty()));
        (new.tag_size, new.sector_size) = (tag_size, sector_size);
        unsafe { info.write(new) };
        0
    }

    fn crypt_get_verity_info(_cd, _info: *mut CryptParamsVerity) -> c_int {
        missing("crypt_get_verity_info")
    }

    fn crypt_dump(cd) -> c_int {
        if cd.cd.header_type() != Some(CRYPT_LUKS2) {
            return missing("crypt_dump() of this type");
        }
        done(cd.luks2(|l| {
            log(Some(cd), 0, &dump::header(l));
            Ok(())
        }))
    }

    fn crypt_dump_json(cd, json: *mut *const c_char, flags: u32) -> c_int {
        if flags != 0 {
            return -libc::EINVAL;
        }
        done(cd.luks2(|l| {
            let pretty = serde_json::to_string_pretty(l.metadata().root()).map_err(|_e| Errno::EINVAL)?;
            if json.is_null() {
                log(Some(cd), 0, &pretty);
            } else {
                unsafe { json.write(cd.keep("crypt_dump_json", Some(pretty))) };
            }
            Ok(())
        }))
    }

    // How slots are made

    fn crypt_set_pbkdf_type(cd, pbkdf: *const CryptPbkdfType) -> c_int {
        let default = luks2_pbkdf();
        let p = unsafe { pbkdf.as_ref() }.map_or(default, CryptPbkdfType::get);
        done(cd.cd.set_pbkdf_type(&p))
    }

    fn crypt_get_pbkdf_type(cd) -> *const CryptPbkdfType {
        let Some(p) = cd.cd.pbkdf_type() else { return null() };
        let c = Box::new(CryptPbkdfType::of(&p));
        let at = &raw const *c;
        cd.pbkdf.replace(Some((p, c)));
        at
    }

    fn crypt_set_iteration_time(cd, ms: u64) -> () {
        let mut p = cd.cd.pbkdf_type().unwrap_or_else(luks2_pbkdf);
        p.time_ms = ms as u32;
        p.flags = 0;
        let _ = cd.cd.set_pbkdf_type(&p);
    }

    fn crypt_set_rng_type(_cd, _kind: c_int) -> () {}

    fn crypt_get_rng_type(cd) -> c_int {
        cd.rng
    }

    fn crypt_set_compatibility(cd, flags: u32) -> () {
        if flags != compatibility(cd) {
            missing("crypt_set_compatibility()");
        }
    }

    fn crypt_get_compatibility(cd) -> u32 {
        compatibility(cd)
    }

    fn crypt_convert(_cd, _kind: *const c_char, _params: *mut c_void) -> c_int {
        missing("crypt_convert")
    }

    fn crypt_format_inline(
        _cd, _kind: *const c_char, _cipher: *const c_char, _mode: *const c_char, _uuid: *const c_char, _key: *const c_char,
        _key_size: usize, _params: *mut c_void,
    ) -> c_int {
        missing("crypt_format_inline")
    }

    fn crypt_format_luks2_opal(
        _cd, _cipher: *const c_char, _mode: *const c_char, _uuid: *const c_char, _keys: *const c_char, _size: usize,
        _params: *mut c_void, _opal: *mut c_void,
    ) -> c_int {
        missing("crypt_format_luks2_opal")
    }

    fn crypt_wipe_hw_opal(_cd, _segment: c_int, _password: *const c_char, _size: usize, _flags: u32) -> c_int {
        missing("crypt_wipe_hw_opal")
    }

    // Reencryption

    fn crypt_reencrypt_init_by_passphrase(
        cd, name: *const c_char, passphrase: *const c_char, passphrase_size: usize, _old: c_int, _new: c_int,
        _cipher: *const c_char, _mode: *const c_char, params: *const CryptParamsReencrypt,
    ) -> c_int {
        encrypt(cd, name, bytes(passphrase, passphrase_size), unsafe { params.as_ref() }.unwrap())
    }

    fn crypt_reencrypt_init_by_keyring(
        _cd, _name: *const c_char, _description: *const c_char, _old: c_int, _new: c_int, _cipher: *const c_char,
        _mode: *const c_char, _params: *const CryptParamsReencrypt,
    ) -> c_int {
        missing("crypt_reencrypt_init_by_keyring")
    }

    fn crypt_reencrypt_init_by_keyslot_context(
        cd, name: *const c_char, _old_kc: *mut c_void, new_kc: *mut slots::KeyslotContext, _old: c_int, _new: c_int, _cipher: *const c_char,
        _mode: *const c_char, params: *const CryptParamsReencrypt,
    ) -> c_int {
        let passphrase = unsafe { new_kc.as_ref() }.map(|kc| kc.passphrase(cd));
        let (Some(Ok(passphrase)), Some(p)) = (passphrase, unsafe { params.as_ref() }) else {
            return missing("crypt_reencrypt_init_by_keyslot_context() without a passphrase");
        };
        encrypt(cd, name, &passphrase, p)
    }

    fn crypt_reencrypt_run(cd, _progress: Option<ProgressCallback>, _usrptr: *mut c_void) -> c_int {
        done(cd.cd.reencrypt_run())
    }

    fn crypt_reencrypt(cd, _progress: Option<ProgressCallback>) -> c_int {
        done(cd.cd.reencrypt_run())
    }

    fn crypt_reencrypt_status(cd, params: *mut CryptParamsReencrypt) -> c_int {
        if let Some(p) = unsafe { params.as_mut() } {
            *p = unsafe { std::mem::zeroed() };
        }
        const INVALID: c_int = 3;
        if cd.cd.header_type() == Some(CRYPT_LUKS1) {
            return 0;
        }
        let status = cd.luks2(|l| {
            use luks2::metadata::Requirements;
            use luks2::reencrypt::Status;
            let m = l.metadata();
            if !m.requirements().without(Requirements::ONLINE_REENCRYPT).is_empty() {
                return Ok(INVALID);
            }
            Ok(match m.reencryption() {
                Status::None => 0,
                Status::Clean => 1,
                Status::Crash => 2,
            })
        });
        status.unwrap_or(INVALID)
    }
}

/// integritysetup asks before it has a context.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_get_device_name(cd: *mut Context) -> *const c_char {
    unsafe { cd.as_ref() }.map_or(null(), |cd| {
        cd.keep("crypt_get_device_name", cd.cd.device_name())
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_volume_key_keyring(_cd: *mut Context, enable: c_int) -> c_int {
    // It is for all contexts, but only a context can be asked.
    let null = CryptDevice::init("/dev/null").or_else(|_e| CryptDevice::init("/proc/self/exe"));
    done(null.and_then(|cd| cd.volume_key_keyring(enable != 0)))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_metadata_locking(_cd: *mut Context, enable: c_int) -> c_int {
    let null = CryptDevice::init("/proc/self/exe");
    done(null.and_then(|cd| cd.metadata_locking(enable != 0)))
}

fn luks2_pbkdf() -> PbkdfType {
    pbkdf::Pbkdf::defaults(pbkdf::PbkdfKind::Argon2id)
}

/// Those of the library stay where they are.
fn pbkdf_defaults(kind: pbkdf::PbkdfKind) -> *const CryptPbkdfType {
    let p = Box::leak(Box::new(pbkdf::Pbkdf::defaults(kind)));
    Box::leak(Box::new(CryptPbkdfType::of(p)))
}

#[unsafe(no_mangle)]
pub extern "C" fn crypt_get_pbkdf_type_params(kind: *const c_char) -> *const CryptPbkdfType {
    let kind = string(kind).and_then(pbkdf::PbkdfKind::from_name);
    kind.map_or(null(), pbkdf_defaults)
}

#[unsafe(no_mangle)]
pub extern "C" fn crypt_get_pbkdf_default(kind: *const c_char) -> *const CryptPbkdfType {
    match text(kind) {
        Some(k) if k == CRYPT_LUKS2 => pbkdf_defaults(pbkdf::PbkdfKind::Argon2id),
        Some(k) if k == CRYPT_LUKS1 => pbkdf_defaults(pbkdf::PbkdfKind::Pbkdf2),
        _ => null(),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn crypt_benchmark(
    _cd: *mut Context,
    _cipher: *const c_char,
    _mode: *const c_char,
    _key_size: usize,
    _iv_size: usize,
    _buffer_size: usize,
    _encryption: *mut f64,
    _decryption: *mut f64,
) -> c_int {
    missing("crypt_benchmark")
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_benchmark_pbkdf(
    _cd: *mut Context,
    p: *mut CryptPbkdfType,
    _password: *const c_char,
    _password_size: usize,
    _salt: *const c_char,
    _salt_size: usize,
    key_size: usize,
    _progress: *mut c_void,
    _usrptr: *mut c_void,
) -> c_int {
    let p = unsafe { &mut *p };
    let r = pbkdf::Pbkdf::new(&p.get(), false).and_then(|mut k| k.costs(key_size));
    done(r.map(|c| {
        p.iterations = c.iterations;
        p.max_memory_kb = c.memory_kb;
    }))
}

/// Of an active volume, for which there may be the path of its device
pub fn name_of(name: *const c_char) -> String {
    sd_crypt::crypt::name_of(string(name).unwrap_or_default())
}

pub fn device(path: &str) -> Result<Rc<Device>> {
    Device::new(path)
}
