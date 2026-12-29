//! With libfido2, loaded at run time. It also finds tokens at the NFC devices of the kernel and, by means of pcscd, at smart card readers.

use std::ffi::{CStr, CString, c_char, c_int, c_uchar};
use std::ptr::{NonNull, null};
use std::sync::Once;

use sd_basic::memory_util::Erased;
use sd_basic::{dlsym_table, log_debug, log_warning};

use crate::{Assertion, Credential, DeviceInfo, Error, Info, Result};

const FIDO_DEBUG: c_int = 1;
const FIDO_EXT_HMAC_SECRET: c_int = 0x01;
const FIDO_EXT_CRED_PROTECT: c_int = 0x02;

enum FidoAssert {}
enum FidoCborInfo {}
enum FidoCred {}
pub(crate) enum FidoDev {}
enum FidoDevInfo {}

type Str = *const c_char;
type Bytes = *const c_uchar;
type LogHandler = unsafe extern "C" fn(Str);

dlsym_table! {
    struct LibFido2("libfido2.so.1") {
        fido_assert_allow_cred: fn(*mut FidoAssert, Bytes, usize) -> c_int,
        fido_assert_free: fn(*mut *mut FidoAssert),
        fido_assert_hmac_secret_len: fn(*const FidoAssert, usize) -> usize,
        fido_assert_hmac_secret_ptr: fn(*const FidoAssert, usize) -> Bytes,
        fido_assert_new: fn() -> *mut FidoAssert,
        fido_assert_set_clientdata_hash: fn(*mut FidoAssert, Bytes, usize) -> c_int,
        fido_assert_set_extensions: fn(*mut FidoAssert, c_int) -> c_int,
        fido_assert_set_hmac_salt: fn(*mut FidoAssert, Bytes, usize) -> c_int,
        fido_assert_set_rp: fn(*mut FidoAssert, Str) -> c_int,
        fido_assert_set_up: fn(*mut FidoAssert, c_int) -> c_int,
        fido_assert_set_uv: fn(*mut FidoAssert, c_int) -> c_int,
        fido_cbor_info_extensions_len: fn(*const FidoCborInfo) -> usize,
        fido_cbor_info_extensions_ptr: fn(*const FidoCborInfo) -> *mut *mut c_char,
        fido_cbor_info_free: fn(*mut *mut FidoCborInfo),
        fido_cbor_info_new: fn() -> *mut FidoCborInfo,
        fido_cbor_info_options_len: fn(*const FidoCborInfo) -> usize,
        fido_cbor_info_options_name_ptr: fn(*const FidoCborInfo) -> *mut *mut c_char,
        fido_cbor_info_options_value_ptr: fn(*const FidoCborInfo) -> *const bool,
        fido_cred_free: fn(*mut *mut FidoCred),
        fido_cred_id_len: fn(*const FidoCred) -> usize,
        fido_cred_id_ptr: fn(*const FidoCred) -> Bytes,
        fido_cred_new: fn() -> *mut FidoCred,
        fido_cred_set_clientdata_hash: fn(*mut FidoCred, Bytes, usize) -> c_int,
        fido_cred_set_extensions: fn(*mut FidoCred, c_int) -> c_int,
        fido_cred_set_prot: fn(*mut FidoCred, c_int) -> c_int,
        fido_cred_set_rk: fn(*mut FidoCred, c_int) -> c_int,
        fido_cred_set_rp: fn(*mut FidoCred, Str, Str) -> c_int,
        fido_cred_set_type: fn(*mut FidoCred, c_int) -> c_int,
        fido_cred_set_user: fn(*mut FidoCred, Bytes, usize, Str, Str, Str) -> c_int,
        fido_cred_set_uv: fn(*mut FidoCred, c_int) -> c_int,
        fido_dev_close: fn(*mut FidoDev) -> c_int,
        fido_dev_free: fn(*mut *mut FidoDev),
        fido_dev_get_assert: fn(*mut FidoDev, *mut FidoAssert, Str) -> c_int,
        fido_dev_get_cbor_info: fn(*mut FidoDev, *mut FidoCborInfo) -> c_int,
        fido_dev_get_retry_count: fn(*mut FidoDev, *mut c_int) -> c_int,
        fido_dev_info_free: fn(*mut *mut FidoDevInfo, usize),
        fido_dev_info_manifest: fn(*mut FidoDevInfo, usize, *mut usize) -> c_int,
        fido_dev_info_manufacturer_string: fn(*const FidoDevInfo) -> Str,
        fido_dev_info_new: fn(usize) -> *mut FidoDevInfo,
        fido_dev_info_path: fn(*const FidoDevInfo) -> Str,
        fido_dev_info_product_string: fn(*const FidoDevInfo) -> Str,
        fido_dev_info_ptr: fn(*const FidoDevInfo, usize) -> *const FidoDevInfo,
        fido_dev_is_fido2: fn(*const FidoDev) -> bool,
        fido_dev_make_cred: fn(*mut FidoDev, *mut FidoCred, Str) -> c_int,
        fido_dev_new: fn() -> *mut FidoDev,
        fido_dev_open: fn(*mut FidoDev, Str) -> c_int,
        fido_init: fn(c_int),
        fido_set_log_handler: fn(Option<LogHandler>),
    }
}

/// # Safety
/// `s` is NULL or a string.
unsafe fn text(s: Str) -> Option<String> {
    // SAFETY: as the caller says.
    (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned())
}

unsafe extern "C" fn fido_log_propagate_handler(s: Str) {
    // SAFETY: the library passes a string.
    log_debug!("libfido2: {}", unsafe { text(s) }.unwrap_or_default());
}

fn libfido2(log_level: i32) -> sd_basic::Result<&'static LibFido2> {
    static ONCE: Once = Once::new();
    let lib = LibFido2::get(log_level)?;
    ONCE.call_once(|| {
        // SAFETY: this comes before any other call.
        unsafe { (lib.fido_init)(FIDO_DEBUG) };
        // SAFETY: the library is never unloaded, and neither is the handler.
        unsafe { (lib.fido_set_log_handler)(Some(fido_log_propagate_handler)) };
    });
    Ok(lib)
}

/// `EOPNOTSUPP` if there is no libfido2. Everything else here is `INTERNAL` then, so call this first.
pub fn dlopen_libfido2(log_level: i32) -> sd_basic::Result {
    libfido2(log_level).map(drop)
}

fn library() -> Result<&'static LibFido2> {
    libfido2(sd_basic::log::LOG_DEBUG).map_err(|_e| Error::INTERNAL)
}

fn check(r: c_int) -> Result {
    if r == 0 {
        Ok(())
    } else {
        Err(Error::from_code(r))
    }
}

/// `fido_opt_t`
fn opt(b: Option<bool>) -> c_int {
    match b {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    }
}

/// A string of ours for the library, erased when dropped
struct Text(CString);

impl Text {
    fn new(s: &str) -> Result<Self> {
        CString::new(s)
            .map(Self)
            .map_err(|_has_nul| Error::INVALID_ARGUMENT)
    }

    fn or_null(s: Option<&Self>) -> Str {
        s.map_or(null(), |s| s.0.as_ptr())
    }
}

impl Drop for Text {
    fn drop(&mut self) {
        drop(Erased::from(
            std::mem::take(&mut self.0).into_bytes_with_nul(),
        ));
    }
}

/// # Safety
/// If there are elements, `p` points to `n` of them that are there and do not change as long as the result is used.
unsafe fn array<'a, T>(p: *const T, n: usize) -> &'a [T] {
    if p.is_null() || n == 0 {
        return &[];
    }
    // SAFETY: as the caller says.
    unsafe { std::slice::from_raw_parts(p, n) }
}

/// An object of the library that is ours.
macro_rules! owned {
    ($name:ident($type:ident), $new:ident, |$lib:ident, $p:ident| $free:expr) => {
        struct $name {
            lib: &'static LibFido2,
            p: NonNull<$type>,
        }

        impl $name {
            fn new(lib: &'static LibFido2) -> Result<Self> {
                // SAFETY: the function takes no arguments.
                let p = NonNull::new(unsafe { (lib.$new)() }).ok_or(Error::INTERNAL)?;
                Ok(Self { lib, p })
            }
        }

        impl Drop for $name {
            fn drop(&mut self) {
                let ($lib, mut $p) = (self.lib, self.p.as_ptr());
                // SAFETY: the object is ours, and not used again.
                unsafe { $free };
            }
        }
    };
}

owned!(CborInfo(FidoCborInfo), fido_cbor_info_new, |lib, p| {
    (lib.fido_cbor_info_free)(&raw mut p)
});
owned!(Assert(FidoAssert), fido_assert_new, |lib, p| {
    (lib.fido_assert_free)(&raw mut p)
});
owned!(Cred(FidoCred), fido_cred_new, |lib, p| {
    (lib.fido_cred_free)(&raw mut p)
});
owned!(Dev(FidoDev), fido_dev_new, |lib, p| {
    (lib.fido_dev_close)(p);
    (lib.fido_dev_free)(&raw mut p);
});

/// A token that is open
pub struct Device(Dev);

impl Device {
    /// The path is one of those that [`devices`] returns, or a file in `/dev`.
    pub fn open(path: &str) -> Result<Self> {
        Self::open_after(path, |_| Ok(()))
    }

    /// After something was done with the device that is not open yet
    pub(crate) fn open_after(
        path: &str,
        prepare: impl FnOnce(*mut FidoDev) -> Result,
    ) -> Result<Self> {
        let d = Dev::new(library()?)?;
        prepare(d.p.as_ptr())?;
        let path = Text::new(path)?;
        // SAFETY: the device and the string are valid.
        check(unsafe { (d.lib.fido_dev_open)(d.p.as_ptr(), path.0.as_ptr()) })?;
        Ok(Self(d))
    }

    /// `None` if it is no FIDO2 token.
    pub fn info(&mut self) -> Result<Option<Info>> {
        let (lib, d) = (self.0.lib, self.0.p.as_ptr());
        // SAFETY: the device is valid.
        if !unsafe { (lib.fido_dev_is_fido2)(d) } {
            return Ok(None);
        }
        let i = CborInfo::new(lib)?;
        let info = i.p.as_ptr();
        // SAFETY: both objects are valid.
        check(unsafe { (lib.fido_dev_get_cbor_info)(d, info) })?;

        // SAFETY: the object is valid.
        let e = unsafe { (lib.fido_cbor_info_extensions_ptr)(info) };
        // SAFETY: as above.
        let n = unsafe { (lib.fido_cbor_info_extensions_len)(info) };
        // SAFETY: the array belongs to the object and has this size.
        let extensions = unsafe { array(e, n) };
        // SAFETY: the object is valid.
        let o = unsafe { (lib.fido_cbor_info_options_name_ptr)(info) };
        // SAFETY: as above.
        let b = unsafe { (lib.fido_cbor_info_options_value_ptr)(info) };
        // SAFETY: as above.
        let n = unsafe { (lib.fido_cbor_info_options_len)(info) };
        // SAFETY: both arrays belong to the object and have this size.
        let names = unsafe { array(o, n) };
        // SAFETY: as above.
        let values = unsafe { array(b, n) };
        // SAFETY: all elements are strings, and are copied.
        let copy = |s: &*mut c_char| unsafe { text(*s) }.unwrap_or_default();
        Ok(Some(Info {
            extensions: extensions.iter().map(copy).collect(),
            options: names
                .iter()
                .zip(values)
                .map(|(name, value)| (copy(name), *value))
                .collect(),
        }))
    }

    /// How often one can still enter the PIN before the token refuses it for good
    pub fn pin_retries(&mut self) -> Result<i32> {
        let mut retries = -1;
        // SAFETY: the number is written.
        check(unsafe {
            (self.0.lib.fido_dev_get_retry_count)(self.0.p.as_ptr(), &raw mut retries)
        })?;
        Ok(retries)
    }

    /// Makes a key pair on the token, and returns its ID. The user has to touch the token.
    pub fn make_credential(&mut self, c: &Credential<'_>, pin: Option<&str>) -> Result<Vec<u8>> {
        let lib = self.0.lib;
        let cred = Cred::new(lib)?;
        let p = cred.p.as_ptr();
        let mut extensions = 0;
        if c.hmac_secret {
            extensions |= FIDO_EXT_HMAC_SECRET;
        }
        if let Some(n) = c.protection {
            extensions |= FIDO_EXT_CRED_PROTECT;
            // SAFETY: the object is valid.
            let r = check(unsafe { (lib.fido_cred_set_prot)(p, n.into()) });
            if let Err(e) = r {
                log_warning!("Failed to set protection level on FIDO2 credential, ignoring: {e}");
            }
        }
        let (rp_id, rp_name) = (Text::new(c.rp_id)?, Text::new(c.rp_name)?);
        let user_name = Text::new(c.user_name)?;
        let user_display_name = c.user_display_name.map(Text::new).transpose()?;
        let user_icon = c.user_icon.map(Text::new).transpose()?;
        let pin = pin.map(Text::new).transpose()?;
        // SAFETY: the object is valid.
        check(unsafe { (lib.fido_cred_set_extensions)(p, extensions) })?;
        // SAFETY: the library copies the strings.
        check(unsafe { (lib.fido_cred_set_rp)(p, rp_id.0.as_ptr(), rp_name.0.as_ptr()) })?;
        // SAFETY: the object is valid.
        check(unsafe { (lib.fido_cred_set_type)(p, c.algorithm as c_int) })?;
        // SAFETY: the library copies the ID, which has this size, and the strings, of which the last two may be NULL.
        check(unsafe {
            (lib.fido_cred_set_user)(
                p,
                c.user_id.as_ptr(),
                c.user_id.len(),
                user_name.0.as_ptr(),
                Text::or_null(user_display_name.as_ref()),
                Text::or_null(user_icon.as_ref()),
            )
        })?;
        let hash = c.client_data_hash;
        // SAFETY: the library copies the hash, which has this size.
        check(unsafe { (lib.fido_cred_set_clientdata_hash)(p, hash.as_ptr(), hash.len()) })?;
        // SAFETY: the object is valid.
        check(unsafe { (lib.fido_cred_set_rk)(p, opt(c.rk)) })?;
        // SAFETY: as above.
        check(unsafe { (lib.fido_cred_set_uv)(p, opt(c.uv)) })?;
        // SAFETY: both objects are valid, and the PIN is a string or NULL.
        check(unsafe {
            (lib.fido_dev_make_cred)(self.0.p.as_ptr(), p, Text::or_null(pin.as_ref()))
        })?;
        // SAFETY: the object is valid.
        let id = unsafe { (lib.fido_cred_id_ptr)(p) };
        // SAFETY: as above.
        let size = unsafe { (lib.fido_cred_id_len)(p) };
        if id.is_null() {
            log_debug!("Failed to get FIDO2 credential ID.");
            return Err(Error::INTERNAL);
        }
        // SAFETY: the ID belongs to the credential, has this size, and is copied right away.
        Ok(unsafe { array(id, size) }.to_vec())
    }

    /// Asks for a proof that the token has the credential, which nobody here looks at, and returns the HMAC of the salt if there is
    /// one. Whoever only wants to know if the credential is there says no to `up`: then the user need not do anything.
    pub fn get_assertion(
        &mut self,
        a: &Assertion<'_>,
        pin: Option<&str>,
    ) -> Result<Option<Erased>> {
        let lib = self.0.lib;
        let assert = Assert::new(lib)?;
        let p = assert.p.as_ptr();
        let (rp_id, pin) = (Text::new(a.rp_id)?, pin.map(Text::new).transpose()?);
        if let Some(salt) = a.salt {
            // SAFETY: the object is valid.
            check(unsafe { (lib.fido_assert_set_extensions)(p, FIDO_EXT_HMAC_SECRET) })?;
            // SAFETY: the library copies the salt, which has this size.
            check(unsafe { (lib.fido_assert_set_hmac_salt)(p, salt.as_ptr(), salt.len()) })?;
        }
        // SAFETY: the library copies the string.
        check(unsafe { (lib.fido_assert_set_rp)(p, rp_id.0.as_ptr()) })?;
        let hash = a.client_data_hash;
        // SAFETY: the library copies the hash, which has this size.
        check(unsafe { (lib.fido_assert_set_clientdata_hash)(p, hash.as_ptr(), hash.len()) })?;
        let id = a.credential_id;
        // SAFETY: the library copies the ID, which has this size.
        check(unsafe { (lib.fido_assert_allow_cred)(p, id.as_ptr(), id.len()) })?;
        // SAFETY: the object is valid.
        check(unsafe { (lib.fido_assert_set_up)(p, opt(a.up)) })?;
        // SAFETY: as above.
        check(unsafe { (lib.fido_assert_set_uv)(p, opt(a.uv)) })?;
        // SAFETY: both objects are valid, and the PIN is a string or NULL.
        check(unsafe {
            (lib.fido_dev_get_assert)(self.0.p.as_ptr(), p, Text::or_null(pin.as_ref()))
        })?;
        // SAFETY: the object is valid.
        let secret = unsafe { (lib.fido_assert_hmac_secret_ptr)(p, 0) };
        if secret.is_null() {
            return Ok(None);
        }
        // SAFETY: as above.
        let size = unsafe { (lib.fido_assert_hmac_secret_len)(p, 0) };
        // SAFETY: the secret belongs to the object, has this size, and is copied right away.
        Ok(Some(Erased::from(unsafe { array(secret, size) }.to_vec())))
    }
}

/// The devices there are. The array belongs to this.
struct DevInfoList {
    lib: &'static LibFido2,
    di: *mut FidoDevInfo,
}

impl Drop for DevInfoList {
    fn drop(&mut self) {
        // SAFETY: the array is ours, and has this size.
        unsafe { (self.lib.fido_dev_info_free)(&raw mut self.di, Self::ALLOCATED) }
    }
}

impl DevInfoList {
    const ALLOCATED: usize = 64;
}

/// The tokens that are there. That includes those with the predecessor of FIDO2 only.
pub fn devices() -> Result<Vec<DeviceInfo>> {
    let lib = library()?;
    // SAFETY: the array is freed when dropped.
    let di = unsafe { (lib.fido_dev_info_new)(DevInfoList::ALLOCATED) };
    if di.is_null() {
        return Err(Error::INTERNAL);
    }
    let list = DevInfoList { lib, di };
    let mut found = 0;
    // SAFETY: the array has this size.
    let r = unsafe { (lib.fido_dev_info_manifest)(di, DevInfoList::ALLOCATED, &raw mut found) };
    if r == Error::INTERNAL.code() {
        // An old version says that if there is none.
        log_debug!("Got FIDO_ERR_INTERNAL, assuming no devices.");
        return Ok(Vec::new());
    }
    check(r)?;
    let mut devices = Vec::new();
    for i in 0..found {
        // SAFETY: the list is valid, and has that many entries.
        let entry = unsafe { (lib.fido_dev_info_ptr)(list.di, i) };
        if entry.is_null() {
            log_debug!("Failed to get device information for FIDO device {i}.");
            return Err(Error::INTERNAL);
        }
        let field = |get: unsafe extern "C" fn(*const FidoDevInfo) -> Str| {
            // SAFETY: the entry belongs to the list.
            let s = unsafe { get(entry) };
            // SAFETY: it is NULL or a string of the entry, and is copied.
            unsafe { text(s) }
        };
        devices.push(DeviceInfo {
            path: field(lib.fido_dev_info_path).ok_or(Error::INTERNAL)?,
            manufacturer: field(lib.fido_dev_info_manufacturer_string).unwrap_or_default(),
            product: field(lib.fido_dev_info_product_string).unwrap_or_default(),
        });
    }
    Ok(devices)
}
