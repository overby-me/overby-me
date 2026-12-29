//! `src/shared/libfido2-util.c`: FIDO2 security tokens. libfido2 is loaded at run time.

use std::ffi::{CStr, CString, c_char, c_int, c_uchar};
use std::ptr::{NonNull, null};
use std::sync::Once;

use sd_basic::ask_password_api::{
    AskPasswordFlags, AskPasswordRequest, Passwords, ask_password_auto,
};
use sd_basic::glyph_util::{Glyph, emoji_enabled, glyph};
use sd_basic::locale_util::gettext;
use sd_basic::log::{LOG_DEBUG, LOG_ERR};
use sd_basic::memory_util::Erased;
use sd_basic::plymouth_util::plymouth_send_msg;
use sd_basic::time::USEC_INFINITY;
use sd_basic::{
    Errno, Result, dlsym_table, log_debug, log_error_errno, log_info, log_notice, log_warning,
};
use sd_shared::ansi_color::{ansi_grey, ansi_normal};
use sd_shared::format_table::{Cell, CellData, Table};
use sd_shared::{log_error_synthetic, log_full_synthetic};

use crate::log_debug_synthetic;

pub const FIDO2_SALT_SIZE: usize = 32;

bitflags::bitflags! {
    /// What the user has to do when the token is used
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct Fido2EnrollFlags: u32 {
        const PIN = 1 << 0;
        /// User presence, that is touching the token
        const UP = 1 << 1;
        /// User verification, such as a fingerprint
        const UV = 1 << 2;
        /// If it does not work without a PIN ask for one, as in systemd 248.
        const PIN_IF_NEEDED = 1 << 3;
        /// If it does not work without a touch ask for that, as in systemd 248.
        const UP_IF_NEEDED = 1 << 4;
        /// Do not say anything about "uv", as in systemd 248.
        const UV_OMIT = 1 << 5;
    }
}

const FIDO_OK: c_int = 0;
const FIDO_ERR_UNSUPPORTED_ALGORITHM: c_int = 0x26;
const FIDO_ERR_UNSUPPORTED_OPTION: c_int = 0x2b;
const FIDO_ERR_NO_CREDENTIALS: c_int = 0x2e;
const FIDO_ERR_PIN_INVALID: c_int = 0x31;
const FIDO_ERR_PIN_AUTH_BLOCKED: c_int = 0x34;
const FIDO_ERR_PIN_REQUIRED: c_int = 0x36;
const FIDO_ERR_ACTION_TIMEOUT: c_int = 0x3a;
const FIDO_ERR_UP_REQUIRED: c_int = 0x3b;
const FIDO_ERR_UV_BLOCKED: c_int = 0x3c;
/// This is what a list without any device is.
const FIDO_ERR_INTERNAL: c_int = -9;

const FIDO_DEBUG: c_int = 1;
const FIDO_EXT_HMAC_SECRET: c_int = 0x01;
const FIDO_EXT_CRED_PROTECT: c_int = 0x02;
const FIDO_CRED_PROT_UV_REQUIRED: c_int = 0x03;

pub const COSE_ES256: c_int = -7;
pub const COSE_EDDSA: c_int = -8;
pub const COSE_RS256: c_int = -257;

/// `fido_opt_t`: what to say about an option
type Opt = c_int;
const FIDO_OPT_OMIT: Opt = 0;
const FIDO_OPT_FALSE: Opt = 1;
const FIDO_OPT_TRUE: Opt = 2;

fn opt(b: bool) -> Opt {
    if b { FIDO_OPT_TRUE } else { FIDO_OPT_FALSE }
}

enum FidoAssert {}
enum FidoCborInfo {}
enum FidoCred {}
enum FidoDev {}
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
        fido_assert_set_up: fn(*mut FidoAssert, Opt) -> c_int,
        fido_assert_set_uv: fn(*mut FidoAssert, Opt) -> c_int,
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
        fido_cred_set_rk: fn(*mut FidoCred, Opt) -> c_int,
        fido_cred_set_rp: fn(*mut FidoCred, Str, Str) -> c_int,
        fido_cred_set_type: fn(*mut FidoCred, c_int) -> c_int,
        fido_cred_set_user: fn(*mut FidoCred, Bytes, usize, Str, Str, Str) -> c_int,
        fido_cred_set_uv: fn(*mut FidoCred, Opt) -> c_int,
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
        fido_strerr: fn(c_int) -> Str,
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

fn libfido2(log_level: i32) -> Result<&'static LibFido2> {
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

/// `EOPNOTSUPP` if there is no libfido2. All functions here do this themselves.
pub fn dlopen_libfido2(log_level: i32) -> Result {
    libfido2(log_level).map(drop)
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

impl LibFido2 {
    fn strerr(&self, r: c_int) -> String {
        // SAFETY: any number is allowed.
        let s = unsafe { (self.fido_strerr)(r) };
        // SAFETY: the result is a constant string.
        unsafe { text(s) }.unwrap_or_default()
    }

    /// `EIO` and a message for everything but success.
    fn check(&self, r: c_int, what: impl std::fmt::Display) -> Result {
        if r == FIDO_OK {
            return Ok(());
        }
        Err(log_error_synthetic!(
            Errno::EIO,
            "Failed to {what}: {}",
            self.strerr(r)
        ))
    }
}

fn oom() -> Errno {
    log_error_synthetic!(Errno::ENOMEM, "Out of memory.")
}

fn cstring(s: &str) -> Result<CString> {
    CString::new(s).map_err(|_has_nul| Errno::EINVAL)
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
                let p = NonNull::new(unsafe { (lib.$new)() }).ok_or_else(oom)?;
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

owned!(Info(FidoCborInfo), fido_cbor_info_new, |lib, p| (lib
    .fido_cbor_info_free)(
    &raw mut p
));
owned!(Assert(FidoAssert), fido_assert_new, |lib, p| (lib
    .fido_assert_free)(
    &raw mut p
));
owned!(
    Cred(FidoCred),
    fido_cred_new,
    |lib, p| (lib.fido_cred_free)(&raw mut p)
);
owned!(Dev(FidoDev), fido_dev_new, |lib, p| {
    (lib.fido_dev_close)(p);
    (lib.fido_dev_free)(&raw mut p);
});

impl Dev {
    fn open(lib: &'static LibFido2, path: &str) -> Result<Self> {
        let d = Self::new(lib)?;
        let s = cstring(path)?;
        // SAFETY: the device and the string are valid.
        let r = unsafe { (lib.fido_dev_open)(d.p.as_ptr(), s.as_ptr()) };
        lib.check(r, format_args!("open FIDO2 device {path}"))?;
        Ok(d)
    }

    fn get_assert(&self, a: &Assert, pin: Option<&CStr>) -> c_int {
        // SAFETY: both objects are valid, and the PIN is a string or NULL.
        unsafe {
            (self.lib.fido_dev_get_assert)(
                self.p.as_ptr(),
                a.p.as_ptr(),
                pin.map_or(null(), CStr::as_ptr),
            )
        }
    }

    fn make_cred(&self, c: &Cred, pin: Option<&CStr>) -> c_int {
        // SAFETY: as above.
        unsafe {
            (self.lib.fido_dev_make_cred)(
                self.p.as_ptr(),
                c.p.as_ptr(),
                pin.map_or(null(), CStr::as_ptr),
            )
        }
    }
}

/// What a device says about itself. The defaults are those of the specification, 5.4.
#[derive(Clone, Copy, Debug)]
struct Features {
    has_rk: bool,
    has_client_pin: bool,
    has_up: bool,
    has_uv: bool,
    has_always_uv: bool,
}

fn yes_no(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

/// `ENODEV`, logged at the given level, if it is no FIDO2 device or cannot do HMAC-SECRET.
fn verify_features(d: &Dev, path: &str, log_level: i32) -> Result<Features> {
    let lib = d.lib;
    // SAFETY: the device is valid.
    if !unsafe { (lib.fido_dev_is_fido2)(d.p.as_ptr()) } {
        return Err(log_full_synthetic!(
            log_level,
            Errno::ENODEV,
            "Specified device {path} is not a FIDO2 device."
        ));
    }
    let di = Info::new(lib)?;
    // SAFETY: both objects are valid.
    let r = unsafe { (lib.fido_dev_get_cbor_info)(d.p.as_ptr(), di.p.as_ptr()) };
    lib.check(r, format_args!("get CBOR device info for {path}"))?;

    let mut f = Features {
        has_rk: false,
        has_client_pin: false,
        has_up: true,
        has_uv: false,
        has_always_uv: false,
    };
    let mut found_extension = false;
    let info = di.p.as_ptr();
    // SAFETY: the object is valid.
    let e = unsafe { (lib.fido_cbor_info_extensions_ptr)(info) };
    // SAFETY: as above.
    let n = unsafe { (lib.fido_cbor_info_extensions_len)(info) };
    // SAFETY: the array belongs to the object and has this size.
    for name in unsafe { array(e, n) } {
        // SAFETY: its elements are strings.
        let name = unsafe { text(*name) }.unwrap_or_default();
        log_debug!("FIDO2 device implements extension: {name}");
        found_extension |= name == "hmac-secret";
    }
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
    for (name, value) in names.iter().zip(values) {
        // SAFETY: the elements are strings.
        let (name, value) = (unsafe { text(*name) }.unwrap_or_default(), *value);
        log_debug!("FIDO2 device implements option {name}: {}", yes_no(value));
        match name.as_str() {
            "rk" => f.has_rk = value,
            "clientPin" => f.has_client_pin = value,
            "up" => f.has_up = value,
            "uv" => f.has_uv = value,
            "alwaysUv" => f.has_always_uv = value,
            _ => {}
        }
    }
    if !found_extension {
        return Err(log_full_synthetic!(
            log_level,
            Errno::ENODEV,
            "Specified device {path} is a FIDO2 device, but does not support the required HMAC-SECRET extension."
        ));
    }
    log_debug!(
        "Has rk ('Resident Key') support: {}\n\
         Has clientPin support: {}\n\
         Has up ('User Presence') support: {}\n\
         Has uv ('User Verification') support: {}\n\
         Has alwaysUv ('User Verification' required): {}\n",
        yes_no(f.has_rk),
        yes_no(f.has_client_pin),
        yes_no(f.has_up),
        yes_no(f.has_uv),
        yes_no(f.has_always_uv)
    );
    Ok(f)
}

impl Assert {
    #[expect(
        clippy::panic_in_result_fn,
        reason = "an assertion that upstream has too"
    )]
    fn set_basic_properties(&self, rp_id: &str, cid: &[u8]) -> Result {
        assert!(!cid.is_empty(), "a credential has an ID");
        let (lib, a) = (self.lib, self.p.as_ptr());
        let rp_id = cstring(rp_id)?;
        // SAFETY: the object is valid, and the library copies the string.
        let r = unsafe { (lib.fido_assert_set_rp)(a, rp_id.as_ptr()) };
        lib.check(r, "set FIDO2 assertion ID")?;
        let hash = [0; 32];
        // SAFETY: the library copies the hash, which has this size.
        let r = unsafe { (lib.fido_assert_set_clientdata_hash)(a, hash.as_ptr(), hash.len()) };
        lib.check(r, "set FIDO2 assertion client data hash")?;
        // SAFETY: the library copies the ID, which has this size.
        let r = unsafe { (lib.fido_assert_allow_cred)(a, cid.as_ptr(), cid.len()) };
        lib.check(r, "add FIDO2 assertion credential ID")
    }

    /// Asks for the HMAC of the salt.
    fn set_hmac_salt(&self, salt: &[u8]) -> Result {
        let (lib, a) = (self.lib, self.p.as_ptr());
        // SAFETY: the object is valid.
        let r = unsafe { (lib.fido_assert_set_extensions)(a, FIDO_EXT_HMAC_SECRET) };
        lib.check(r, "enable HMAC-SECRET extension on FIDO2 assertion")?;
        // SAFETY: the library copies the salt, which has this size.
        let r = unsafe { (lib.fido_assert_set_hmac_salt)(a, salt.as_ptr(), salt.len()) };
        lib.check(r, "set salt on FIDO2 assertion")
    }

    fn set_up(&self, value: Opt) -> c_int {
        // SAFETY: the object is valid.
        unsafe { (self.lib.fido_assert_set_up)(self.p.as_ptr(), value) }
    }

    fn set_uv(&self, value: Opt) -> c_int {
        // SAFETY: the object is valid.
        unsafe { (self.lib.fido_assert_set_uv)(self.p.as_ptr(), value) }
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "an assertion that upstream has too"
    )]
    fn hmac_secret(&self) -> Result<Erased> {
        let (lib, a) = (self.lib, self.p.as_ptr());
        // SAFETY: the object is valid.
        let p = unsafe { (lib.fido_assert_hmac_secret_ptr)(a, 0) };
        if p.is_null() {
            return Err(log_error_synthetic!(
                Errno::EIO,
                "Failed to retrieve HMAC secret."
            ));
        }
        // SAFETY: as above.
        let size = unsafe { (lib.fido_assert_hmac_secret_len)(a, 0) };
        assert!(size > 0, "a secret that is there is not empty");
        // SAFETY: the secret belongs to the object, has this size, and is copied right away.
        Ok(Erased::from(unsafe { array(p, size) }.to_vec()))
    }
}

fn fido2_common_assert_error_handle(lib: &LibFido2, r: c_int) -> Result {
    let (errno, message) = match r {
        FIDO_OK => return Ok(()),
        FIDO_ERR_NO_CREDENTIALS => (
            Errno::EBADSLT,
            "Wrong security token; needed credentials not present on token.",
        ),
        FIDO_ERR_PIN_REQUIRED => (Errno::ENOANO, "Security token requires PIN."),
        FIDO_ERR_PIN_AUTH_BLOCKED => (
            Errno::EOWNERDEAD,
            "PIN of security token is blocked, please remove/reinsert token.",
        ),
        FIDO_ERR_UV_BLOCKED => (
            Errno::EOWNERDEAD,
            "Verification of security token is blocked, please remove/reinsert token.",
        ),
        FIDO_ERR_PIN_INVALID => (Errno::ENOLCK, "PIN of security token incorrect."),
        FIDO_ERR_UP_REQUIRED => (Errno::EMEDIUMTYPE, "User presence required."),
        FIDO_ERR_ACTION_TIMEOUT => (
            Errno::ENOSTR,
            "Token action timeout. (User didn't interact with token quickly enough.)",
        ),
        _ => {
            return Err(log_error_synthetic!(
                Errno::EIO,
                "Failed to ask token for assertion: {}",
                lib.strerr(r)
            ));
        }
    };
    Err(log_error_synthetic!(errno, "{message}"))
}

/// Asks the token without the user having to do anything.
fn fido2_is_cred_in_specific_token(
    lib: &'static LibFido2,
    path: &str,
    rp_id: &str,
    cid: &[u8],
    flags: Fido2EnrollFlags,
) -> Result<bool> {
    let d = Dev::open(lib, path)?;
    let f = match verify_features(&d, path, LOG_ERR) {
        Err(e @ Errno::ENODEV) => {
            log_debug_synthetic!(
                e,
                "{path} is not a FIDO2 device, or it lacks the hmac-secret extension"
            );
            return Ok(false);
        }
        f => f?,
    };
    let a = Assert::new(lib)?;
    a.set_basic_properties(rp_id, cid)?;

    // With user verification there is no way to ask without the user (CTAP 2.1, 7.4), so say yes and have it tried.
    if f.has_uv && flags.contains(Fido2EnrollFlags::UV) {
        log_debug!("Pre-flight requests with UV are unsupported, device: {path}");
        return Ok(true);
    }
    // A device that does not know "up" may refuse any value of it.
    let up = if f.has_up {
        FIDO_OPT_FALSE
    } else {
        FIDO_OPT_OMIT
    };
    lib.check(a.set_up(up), "set assertion user presence")?;

    match d.get_assert(&a, None) {
        FIDO_OK => Ok(true),
        FIDO_ERR_NO_CREDENTIALS => Ok(false),
        r => fido2_common_assert_error_handle(lib, r).map(|()| true),
    }
}

/// Shows a message on the boot screen, and takes it away when dropped.
#[derive(Default)]
struct PlymouthInteraction {
    displayed: bool,
}

impl PlymouthInteraction {
    fn start(&mut self, text: &CStr) {
        self.displayed |= plymouth_send_msg(&gettext(text), true).is_ok();
    }
}

impl Drop for PlymouthInteraction {
    fn drop(&mut self) {
        if self.displayed {
            // There is a message to hide others in Plymouth's protocol, but it does not work. An empty one does.
            let _ = plymouth_send_msg("", false);
        }
    }
}

fn touch() -> String {
    if emoji_enabled() {
        format!("{} ", glyph(Glyph::Touch))
    } else {
        String::new()
    }
}

fn enable_disable(b: bool) -> &'static str {
    if b { "enable" } else { "disable" }
}

/// PINs that the library can take. One with a NUL inside cannot be right.
fn pins_to_cstrings(pins: &[String]) -> Vec<Pin> {
    pins.iter()
        .filter_map(|p| CString::new(p.as_str()).ok())
        .map(Pin)
        .collect()
}

/// A PIN, erased when dropped.
#[derive(Clone)]
struct Pin(CString);

impl Drop for Pin {
    fn drop(&mut self) {
        drop(Erased::from(
            std::mem::take(&mut self.0).into_bytes_with_nul(),
        ));
    }
}

fn fido2_use_hmac_hash_specific_token(
    lib: &'static LibFido2,
    path: &str,
    rp_id: &str,
    salt: &[u8],
    cid: &[u8],
    pins: &[String],
    mut required: Fido2EnrollFlags,
) -> Result<Erased> {
    type F = Fido2EnrollFlags;
    const CONFIRM: &CStr = c"Please confirm presence on security token to unlock.";

    let mut plymouth = PlymouthInteraction::default();
    let d = Dev::open(lib, path)?;
    let f = verify_features(&d, path, LOG_ERR)?;
    for (has, flag, what) in [
        (f.has_client_pin, F::PIN, "PIN"),
        (f.has_up, F::UP, "User presence test"),
        (f.has_uv, F::UV, "User verification"),
    ] {
        if !has && required.contains(flag) {
            return Err(log_error_synthetic!(
                Errno::EHWPOISON,
                "{what} required to unlock, but FIDO2 device {path} does not support it."
            ));
        }
    }

    let a = Assert::new(lib)?;
    a.set_hmac_salt(salt)?;
    a.set_basic_properties(rp_id, cid)?;

    log_info!("Asking FIDO2 token for authentication.");

    if f.has_up {
        let up = required.contains(F::UP);
        lib.check(
            a.set_up(opt(up)),
            format_args!("{} FIDO2 user presence test", enable_disable(up)),
        )?;
        if up {
            log_notice!("{}{}", touch(), CONFIRM.to_string_lossy());
            plymouth.start(CONFIRM);
        }
    }
    if f.has_uv && !required.contains(F::UV_OMIT) {
        let uv = required.contains(F::UV);
        lib.check(
            a.set_uv(opt(uv)),
            format_args!("{} FIDO2 user verification", enable_disable(uv)),
        )?;
        if uv {
            const VERIFY: &CStr = c"Please verify user on security token to unlock.";
            log_notice!("{}{}", touch(), VERIFY.to_string_lossy());
            plymouth.start(VERIFY);
        }
    }

    let c_pins = pins_to_cstrings(pins);
    let r = loop {
        let (mut retry_with_up, mut retry_with_pin) = (false, false);

        let mut r = FIDO_ERR_PIN_REQUIRED;
        if !required.contains(F::PIN) {
            r = d.get_assert(&a, None);
        } else if !pins.is_empty() {
            r = FIDO_ERR_PIN_INVALID;
            for pin in &c_pins {
                r = d.get_assert(&a, Some(&pin.0));
                if r != FIDO_ERR_PIN_INVALID {
                    break;
                }
            }
        }

        match r {
            FIDO_ERR_UP_REQUIRED => {
                if !f.has_up {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Token asks for user presence test but doesn't advertise 'up' feature."
                    ));
                }
                if required.contains(F::UP) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Token asks for user presence test but was already enabled."
                    ));
                }
                if required.contains(F::UP_IF_NEEDED) {
                    log_notice!("{}Please confirm presence on security to unlock.", touch());
                    plymouth.start(CONFIRM);
                    retry_with_up = true;
                }
            }
            // This is how the AuthenTrend ATKey.Pro says that it wants to be touched.
            FIDO_ERR_UNSUPPORTED_OPTION
                if f.has_up && required & (F::UP | F::UP_IF_NEEDED) == F::UP_IF_NEEDED =>
            {
                log_notice!(
                    "{}Got unsupported option error when user presence test is turned off. Trying with user presence test turned on.",
                    touch()
                );
                retry_with_up = true;
            }
            FIDO_ERR_PIN_REQUIRED => {
                if !f.has_client_pin {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Token asks for PIN but doesn't advertise 'clientPin' feature."
                    ));
                }
                if required.contains(F::PIN) && !pins.is_empty() {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Token asks for PIN but one was already supplied."
                    ));
                }
                if required & (F::PIN | F::PIN_IF_NEEDED) == F::PIN_IF_NEEDED {
                    log_debug!("Retrying to create credential with PIN.");
                    retry_with_pin = true;
                }
            }
            _ => {}
        }
        if !retry_with_up && !retry_with_pin {
            break r;
        }
        if retry_with_up {
            lib.check(a.set_up(FIDO_OPT_TRUE), "enable FIDO2 user presence test")?;
            required |= F::UP;
        }
        if retry_with_pin {
            required |= F::PIN;
        }
    };
    fido2_common_assert_error_handle(lib, r)?;
    a.hmac_secret()
}

/// The devices there are. The array belongs to this.
struct DevInfoList {
    lib: &'static LibFido2,
    di: *mut FidoDevInfo,
    found: usize,
}

impl Drop for DevInfoList {
    fn drop(&mut self) {
        // SAFETY: the array is ours, and has this size.
        unsafe { (self.lib.fido_dev_info_free)(&raw mut self.di, DevInfoList::ALLOCATED) }
    }
}

struct DevInfo {
    path: Option<String>,
    manufacturer: Option<String>,
    product: Option<String>,
}

impl DevInfoList {
    const ALLOCATED: usize = 64;

    /// `None` is what the library says if there is no device, which it takes for an error.
    fn manifest(lib: &'static LibFido2, what: &str) -> Result<Option<Self>> {
        // SAFETY: the array is freed when dropped.
        let di = unsafe { (lib.fido_dev_info_new)(Self::ALLOCATED) };
        if di.is_null() {
            return Err(oom());
        }
        let mut list = Self { lib, di, found: 0 };
        // SAFETY: the array has this size.
        let r = unsafe { (lib.fido_dev_info_manifest)(di, Self::ALLOCATED, &raw mut list.found) };
        if r == FIDO_ERR_INTERNAL {
            return Ok(None);
        }
        lib.check(r, format_args!("enumerate {what} devices"))?;
        Ok(Some(list))
    }

    fn get(&self, i: usize) -> Result<DevInfo> {
        let lib = self.lib;
        // SAFETY: the list is valid, and the library checks the index.
        let entry = unsafe { (lib.fido_dev_info_ptr)(self.di, i) };
        if entry.is_null() {
            return Err(log_error_synthetic!(
                Errno::EIO,
                "Failed to get device information for FIDO device {i}."
            ));
        }
        let field = |get: unsafe extern "C" fn(*const FidoDevInfo) -> Str| {
            // SAFETY: the entry belongs to the list.
            let s = unsafe { get(entry) };
            // SAFETY: it is NULL or a string of the entry, and is copied.
            unsafe { text(s) }
        };
        Ok(DevInfo {
            path: field(lib.fido_dev_info_path),
            manufacturer: field(lib.fido_dev_info_manufacturer_string),
            product: field(lib.fido_dev_info_product_string),
        })
    }
}

fn no_path() -> Errno {
    log_error_synthetic!(Errno::EIO, "Failed to query FIDO device path.")
}

/// Asks this device, or the first one that has the credential, for the HMAC of the salt.
///
/// - `EAGAIN`: there is none
/// - `EBADSLT`: this one does not have it
/// - `ENOANO`: it wants a PIN, `ENOLCK`: none of these is right
/// - `EOWNERDEAD`: it is blocked
pub fn fido2_use_hmac_hash(
    device: Option<&str>,
    rp_id: &str,
    salt: &[u8],
    cid: &[u8],
    pins: &[String],
    required: Fido2EnrollFlags,
) -> Result<Erased> {
    let lib = libfido2(LOG_ERR)?;
    if let Some(device) = device {
        let there = fido2_is_cred_in_specific_token(lib, device, rp_id, cid, required)
            .map_err(|e| log_error_errno!(e, "Token returned error during pre-flight"))?;
        if !there {
            // The caller tries the other slots in this case, so this is no error yet.
            return Err(log_debug_synthetic!(
                Errno::EBADSLT,
                "The credential is not in the token {device}."
            ));
        }
        return fido2_use_hmac_hash_specific_token(lib, device, rp_id, salt, cid, pins, required);
    }

    let Some(list) = DevInfoList::manifest(lib, "FIDO2")? else {
        log_debug!("Got FIDO_ERR_INTERNAL, assuming no devices.");
        return Err(Errno::EAGAIN);
    };
    for i in 0..list.found {
        let path = list.get(i)?.path.ok_or_else(no_path)?;
        let there = fido2_is_cred_in_specific_token(lib, &path, rp_id, cid, required)
            .map_err(|e| log_error_errno!(e, "Token returned error during pre-flight"))?;
        if !there {
            log_debug!("The credential is not in the token {path}, skipping.");
            continue;
        }
        match fido2_use_hmac_hash_specific_token(lib, &path, rp_id, salt, cid, pins, required) {
            // Not our credential after all, or no device with HMAC-SECRET
            Err(Errno::EBADSLT | Errno::ENODEV) => {}
            r => return r,
        }
    }
    Err(Errno::EAGAIN)
}

fn fido2_algorithm_to_string(alg: c_int) -> &'static str {
    match alg {
        COSE_ES256 => "es256",
        COSE_RS256 => "rs256",
        COSE_EDDSA => "eddsa",
        _ => "(null)",
    }
}

pub fn parse_fido2_algorithm(s: &str) -> Result<c_int> {
    match s {
        "es256" => Ok(COSE_ES256),
        "rs256" => Ok(COSE_RS256),
        "eddsa" => Ok(COSE_EDDSA),
        _ => Err(Errno::EINVAL),
    }
}

/// What a token is enrolled for.
#[derive(Clone, Copy, Debug)]
pub struct Fido2Enroll<'a> {
    pub device: &'a str,
    pub rp_id: &'a str,
    pub rp_name: &'a str,
    pub user_id: &'a [u8],
    pub user_name: &'a str,
    pub user_display_name: Option<&'a str>,
    pub user_icon: Option<&'a str>,
    pub askpw_icon: Option<&'a str>,
    pub askpw_credential: Option<&'a str>,
    pub askpw_flags: AskPasswordFlags,
    /// Nobody is asked if there is one.
    pub pin: Option<&'a str>,
    /// `PIN`, `UP` and `UV`
    pub lock_with: Fido2EnrollFlags,
    /// One of the `COSE_*`
    pub cred_alg: c_int,
    pub salt: &'a [u8],
}

pub struct Fido2Enrolled {
    pub cid: Vec<u8>,
    /// What `fido2_use_hmac_hash()` returns from now on
    pub secret: Erased,
    pub used_pin: Option<Erased>,
    pub locked_with: Fido2EnrollFlags,
}

/// Which PINs to try next: the one that the caller has, or those that the user enters.
fn enroll_pins(d: &Dev, e: &Fido2Enroll<'_>, flags: AskPasswordFlags) -> Result<Passwords> {
    if let Some(pin) = e.pin {
        return Ok(Passwords::from(vec![pin.to_owned()]));
    }
    if e.askpw_flags.contains(AskPasswordFlags::HEADLESS) {
        return Err(log_error_synthetic!(
            Errno::ENOPKG,
            "PIN querying disabled via 'headless' option."
        ));
    }
    let mut retries = -1;
    // SAFETY: the number is written.
    let r = unsafe { (d.lib.fido_dev_get_retry_count)(d.p.as_ptr(), &raw mut retries) };
    if r != FIDO_OK {
        log_warning!(
            "Failed to obtain number of retries before lock-out for PIN authentication, ignoring: {}",
            d.lib.strerr(r)
        );
        retries = -1;
    }
    let message = if retries >= 0 {
        format!("Please enter security token PIN (remaining attempts before lock-out: {retries}):")
    } else {
        "Please enter security token PIN:".to_owned()
    };
    let request = AskPasswordRequest {
        message: Some(&message),
        icon: e.askpw_icon,
        keyring: Some("fido2-pin"),
        credential: e.askpw_credential,
        until: USEC_INFINITY,
        ..Default::default()
    };
    ask_password_auto(&request, flags)
        .map_err(|e| log_error_errno!(e, "Failed to acquire user PIN"))
}

fn enroll_cred(
    lib: &'static LibFido2,
    e: &Fido2Enroll<'_>,
    lock_with: Fido2EnrollFlags,
) -> Result<Cred> {
    let c = Cred::new(lib)?;
    let p = c.p.as_ptr();
    let mut extensions = FIDO_EXT_HMAC_SECRET;
    if lock_with.contains(Fido2EnrollFlags::UV) {
        // Tokens that do not know this extension ignore it.
        extensions |= FIDO_EXT_CRED_PROTECT;
        // SAFETY: the object is valid.
        let r = unsafe { (lib.fido_cred_set_prot)(p, FIDO_CRED_PROT_UV_REQUIRED) };
        if r != FIDO_OK {
            log_warning!(
                "Failed to set protection level on FIDO2 credential, ignoring: {}",
                lib.strerr(r)
            );
        }
    }
    let (rp_id, rp_name) = (cstring(e.rp_id)?, cstring(e.rp_name)?);
    let user_name = cstring(e.user_name)?;
    let user_display_name = e.user_display_name.map(cstring).transpose()?;
    let user_icon = e.user_icon.map(cstring).transpose()?;
    let or_null = |s: &Option<CString>| s.as_ref().map_or(null(), |s| s.as_ptr());
    // SAFETY: the object is valid.
    let r = unsafe { (lib.fido_cred_set_extensions)(p, extensions) };
    lib.check(r, "enable extensions on FIDO2 credential")?;
    // SAFETY: the library copies the strings.
    let r = unsafe { (lib.fido_cred_set_rp)(p, rp_id.as_ptr(), rp_name.as_ptr()) };
    lib.check(r, "set FIDO2 credential relying party ID/name")?;
    // SAFETY: the object is valid.
    let r = unsafe { (lib.fido_cred_set_type)(p, e.cred_alg) };
    let algorithm = fido2_algorithm_to_string(e.cred_alg);
    lib.check(r, format_args!("set FIDO2 credential type to {algorithm}"))?;
    // SAFETY: the library copies the ID, which has this size, and the strings, of which the last two may be NULL.
    let r = unsafe {
        (lib.fido_cred_set_user)(
            p,
            e.user_id.as_ptr(),
            e.user_id.len(),
            user_name.as_ptr(),
            or_null(&user_display_name),
            or_null(&user_icon),
        )
    };
    lib.check(r, "set FIDO2 credential user data")?;
    let hash = [0; 32];
    // SAFETY: the library copies the hash, which has this size.
    let r = unsafe { (lib.fido_cred_set_clientdata_hash)(p, hash.as_ptr(), hash.len()) };
    lib.check(r, "set FIDO2 client data hash")?;
    Ok(c)
}

/// Makes a credential on a token, and a secret with it: S = HMAC-SHA256(I, D), where I never leaves the token, D is the salt
/// that is stored next to what gets locked, and S is the key, which is stored nowhere. It does not have to be hashed with a
/// salt again to be a password, but LUKS and UNIX passwords do that anyway, and so the token never sees the volume key.
///
/// # Panics
/// If the salt is empty, or `lock_with` has other flags than PIN, UP and UV.
#[expect(
    clippy::panic_in_result_fn,
    reason = "assertions that upstream has too"
)]
#[expect(
    clippy::too_many_lines,
    reason = "one function in upstream's libfido2-util.c, a sequence of steps with one token"
)]
pub fn fido2_generate_hmac_hash(e: &Fido2Enroll<'_>) -> Result<Fido2Enrolled> {
    type F = Fido2EnrollFlags;
    let device = e.device;
    let mut lock_with = e.lock_with;
    assert!(
        (lock_with - (F::PIN | F::UP | F::UV)).is_empty(),
        "a token can be locked with a PIN, UP and UV"
    );
    assert!(!e.salt.is_empty(), "a secret needs a salt");

    let lib = libfido2(LOG_ERR)?;
    let d = Dev::open(lib, device)?;
    let f = verify_features(&d, device, LOG_ERR)?;

    // Without some of the features it is not refused, but the user has to know.
    for (has, flag, what) in [
        (f.has_client_pin, F::PIN, "Requested to lock with PIN"),
        (f.has_up, F::UP, "Locking with user presence test requested"),
        (
            f.has_uv,
            F::UV,
            "Locking with user verification test requested",
        ),
    ] {
        if !has && lock_with.contains(flag) {
            log_notice!("{what}, but FIDO2 device {device} does not support it, disabling.");
            lock_with -= flag;
        }
    }
    if f.has_always_uv && !lock_with.intersects(F::PIN | F::UV) {
        if f.has_uv {
            log_notice!(
                "FIDO2 device {device} enforces 'always user verification', forcing user verification."
            );
            lock_with |= F::UV;
        } else if f.has_client_pin {
            log_notice!(
                "FIDO2 device {device} enforces 'always user verification', but doesn't support user verification, forcing PIN."
            );
            lock_with |= F::PIN;
        } else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "FIDO2 device {device} enforces 'always user verification', but doesn't support user verification or PIN, cannot proceed."
            ));
        }
    }

    let c = enroll_cred(lib, e, lock_with)?;
    if f.has_rk {
        // SAFETY: the object is valid.
        let r = unsafe { (lib.fido_cred_set_rk)(c.p.as_ptr(), FIDO_OPT_FALSE) };
        lib.check(r, "turn off FIDO2 resident key option of credential")?;
    }
    if f.has_uv {
        // SAFETY: as above.
        let r = unsafe { (lib.fido_cred_set_uv)(c.p.as_ptr(), FIDO_OPT_FALSE) };
        lib.check(r, "turn off FIDO2 user verification option of credential")?;
    }
    // "up" is implied when a credential is made, so nothing is said about it.

    log_info!("Initializing FIDO2 credential on security token.");
    if f.has_uv || f.has_up {
        log_notice!(
            "{}(Hint: This might require confirmation of user presence on security token.)",
            touch()
        );
    }

    // The secret with a PIN is another one than without. So if the PIN is to be used, it is needed for both the credential
    // and the assertion, and is asked for right away instead of trying without first.
    let mut used_pin: Option<Pin> = None;
    let mut r = if lock_with.contains(F::PIN) {
        FIDO_ERR_PIN_REQUIRED
    } else {
        d.make_cred(&c, None)
    };
    if r == FIDO_ERR_PIN_REQUIRED {
        if !f.has_client_pin {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Token asks for PIN but doesn't advertise 'clientPin' feature."
            ));
        }
        let mut flags = e.askpw_flags | AskPasswordFlags::ACCEPT_CACHED;
        loop {
            let pins = enroll_pins(&d, e, flags)?;
            flags -= AskPasswordFlags::ACCEPT_CACHED;
            r = FIDO_ERR_PIN_INVALID;
            for pin in pins_to_cstrings(&pins) {
                if pin.0.is_empty() {
                    log_notice!("PIN may not be empty.");
                    continue;
                }
                r = d.make_cred(&c, Some(&pin.0));
                if r == FIDO_OK {
                    used_pin = Some(pin);
                    break;
                }
                if r != FIDO_ERR_PIN_INVALID {
                    break;
                }
            }
            // The caller's PIN does not get better by trying it again.
            if r != FIDO_ERR_PIN_INVALID || e.pin.is_some() {
                break;
            }
            log_notice!("PIN incorrect, please try again.");
        }
    }
    match r {
        FIDO_OK => {}
        FIDO_ERR_PIN_AUTH_BLOCKED => {
            log_notice!("Token PIN is currently blocked, please remove and reinsert token.");
            return Err(Errno::EPERM);
        }
        FIDO_ERR_UV_BLOCKED => {
            log_notice!(
                "Token verification is currently blocked, please remove and reinsert token."
            );
            return Err(Errno::EPERM);
        }
        FIDO_ERR_ACTION_TIMEOUT => {
            return Err(log_error_synthetic!(
                Errno::ENOSTR,
                "Token action timeout. (User didn't interact with token quickly enough.)"
            ));
        }
        FIDO_ERR_UNSUPPORTED_ALGORITHM => {
            return Err(log_error_synthetic!(
                Errno::EOPNOTSUPP,
                "Token doesn't support credential algorithm {}.",
                fido2_algorithm_to_string(e.cred_alg)
            ));
        }
        FIDO_ERR_PIN_INVALID => {
            return Err(log_error_synthetic!(Errno::EOPNOTSUPP, "PIN incorrect."));
        }
        r => lib.check(r, "generate FIDO2 credential")?,
    }

    // SAFETY: the object is valid.
    let p = unsafe { (lib.fido_cred_id_ptr)(c.p.as_ptr()) };
    if p.is_null() {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Failed to get FIDO2 credential ID."
        ));
    }
    // SAFETY: as above.
    let size = unsafe { (lib.fido_cred_id_len)(c.p.as_ptr()) };
    // SAFETY: the ID belongs to the credential, has this size, and is copied right away.
    let cid = unsafe { array(p, size) }.to_vec();

    let a = Assert::new(lib)?;
    a.set_hmac_salt(e.salt)?;
    a.set_basic_properties(e.rp_id, &cid)?;

    log_info!("Generating secret key on FIDO2 security token.");
    if f.has_up {
        let up = lock_with.contains(F::UP);
        lib.check(
            a.set_up(opt(up)),
            format_args!("{} FIDO2 user presence test", enable_disable(up)),
        )?;
        if up {
            log_notice!(
                "{}In order to allow secret key generation, please confirm presence on security token.",
                touch()
            );
        }
    }
    if f.has_uv {
        let uv = lock_with.contains(F::UV);
        lib.check(
            a.set_uv(opt(uv)),
            format_args!("{} FIDO user verification", enable_disable(uv)),
        )?;
        if uv {
            log_notice!(
                "{}In order to allow secret key generation, please verify user on security token.",
                touch()
            );
        }
    }

    let r = loop {
        let pin = used_pin.as_ref().filter(|_| lock_with.contains(F::PIN));
        let r = d.get_assert(&a, pin.map(|p| p.0.as_c_str()));
        match r {
            FIDO_ERR_UP_REQUIRED => {
                if !f.has_up {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Token asks for user presence test but doesn't advertise 'up' feature."
                    ));
                }
                if lock_with.contains(F::UP) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Token asks for user presence test but was already enabled."
                    ));
                }
                log_notice!(
                    "{}Locking without user presence test requested, but FIDO2 device {device} requires it, enabling.",
                    touch()
                );
            }
            // See fido2_use_hmac_hash_specific_token(). The error says little, so be careful.
            FIDO_ERR_UNSUPPORTED_OPTION if f.has_up && !lock_with.contains(F::UP) => {
                log_notice!(
                    "{}Got unsupported option error when user presence test is turned off. Trying with user presence test turned on.",
                    touch()
                );
            }
            FIDO_ERR_PIN_REQUIRED => {
                if !f.has_client_pin {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Token asks for client PIN check but doesn't advertise 'clientPin' feature."
                    ));
                }
                if lock_with.contains(F::PIN) {
                    return Err(log_error_synthetic!(
                        Errno::EINVAL,
                        "Token asks for user client PIN check but was already enabled."
                    ));
                }
                log_debug!("Token requires PIN for assertion, enabling.");
                lock_with |= F::PIN;
                continue;
            }
            r => break r,
        }
        lib.check(a.set_up(FIDO_OPT_TRUE), "enable FIDO2 user presence test")?;
        lock_with |= F::UP;
    };
    if r == FIDO_ERR_ACTION_TIMEOUT {
        return Err(log_error_synthetic!(
            Errno::ENOSTR,
            "Token action timeout. (User didn't interact with token quickly enough.)"
        ));
    }
    lib.check(r, "ask token for assertion")?;

    Ok(Fido2Enrolled {
        cid,
        secret: a.hmac_secret()?,
        used_pin: used_pin.map(|p| Erased::from(p.0.as_bytes().to_vec())),
        locked_with: lock_with,
    })
}

/// `None` if it is no FIDO2 device or cannot do HMAC-SECRET.
fn check_device_is_fido2_with_hmac_secret(
    lib: &'static LibFido2,
    path: Option<&str>,
) -> Result<Option<Features>> {
    let path = path.unwrap_or_default();
    match verify_features(&Dev::open(lib, path)?, path, LOG_DEBUG) {
        Err(Errno::ENODEV) => Ok(None),
        f => f.map(Some),
    }
}

pub fn fido2_list_devices() -> Result {
    let lib = libfido2(LOG_ERR)?;
    let list = match DevInfoList::manifest(lib, "FIDO2")? {
        Some(list) if list.found > 0 => list,
        _ => {
            log_info!("No FIDO2 devices found.");
            return Ok(());
        }
    };
    let mut t = Table::new(&[
        "path",
        "manufacturer",
        "product",
        "compatible",
        "rk",
        "clientpin",
        "up",
        "uv",
        "alwaysuv",
    ]);
    for i in 0..list.found {
        let entry = list.get(i)?;
        let f = check_device_is_fido2_with_hmac_secret(lib, entry.path.as_deref())?;
        let mut cells = vec![
            Cell::path(entry.path.unwrap_or_default()),
            Cell::opt_string(entry.manufacturer),
            Cell::opt_string(entry.product),
            Cell::new(CellData::BooleanCheckmark(f.is_some())),
        ];
        let has = |g: fn(&Features) -> bool| {
            Cell::new(CellData::BooleanCheckmark(f.as_ref().is_some_and(g)))
        };
        cells.extend([
            has(|f| f.has_rk),
            has(|f| f.has_client_pin),
            has(|f| f.has_up),
            has(|f| f.has_uv),
            has(|f| f.has_always_uv),
        ]);
        t.add_many(cells);
    }
    t.print_or_warn()?;
    if !t.is_empty() {
        let (grey, arrow, normal) = (ansi_grey(), glyph(Glyph::ArrowRight), ansi_normal());
        println!(
            "\n\
             {grey}Legend: RK        {arrow} Resident key{normal}\n\
             {grey}        CLIENTPIN {arrow} PIN request{normal}\n\
             {grey}        UP        {arrow} User presence{normal}\n\
             {grey}        UV        {arrow} User verification{normal}\n\
             {grey}        AlwaysUV  {arrow} User verification Required{normal}"
        );
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fido2DeviceInfo {
    pub path: String,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
}

/// The tokens that can be enrolled.
pub fn fido2_enumerate_devices() -> Result<Vec<Fido2DeviceInfo>> {
    let lib = libfido2(LOG_ERR)?;
    let Some(list) = DevInfoList::manifest(lib, "FIDO2")? else {
        return Ok(Vec::new());
    };
    let mut devices = Vec::new();
    for i in 0..list.found {
        let entry = list.get(i)?;
        if check_device_is_fido2_with_hmac_secret(lib, entry.path.as_deref())?.is_some() {
            devices.push(Fido2DeviceInfo {
                path: entry.path.unwrap_or_default(),
                manufacturer: entry.manufacturer.filter(|s| !s.is_empty()),
                product: entry.product.filter(|s| !s.is_empty()),
            });
        }
    }
    Ok(devices)
}

/// The path of the only token there is.
pub fn fido2_find_device_auto() -> Result<String> {
    let lib = libfido2(LOG_ERR)?;
    let list = match DevInfoList::manifest(lib, "FIDO")? {
        Some(list) if list.found > 0 => list,
        _ => {
            return Err(log_error_synthetic!(
                Errno::ENODEV,
                "No FIDO devices found."
            ));
        }
    };
    if list.found > 1 {
        return Err(log_error_synthetic!(
            Errno::ENOTUNIQ,
            "More than one FIDO device found."
        ));
    }
    let entry = list.get(0)?;
    if check_device_is_fido2_with_hmac_secret(lib, entry.path.as_deref())?.is_none() {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "FIDO device discovered does not implement FIDO2 with 'hmac-secret' extension."
        ));
    }
    entry.path.ok_or_else(no_path)
}

/// Whether this device is there, or any at all.
pub fn fido2_have_device(device: Option<&str>) -> Result<bool> {
    let lib = libfido2(LOG_ERR)?;
    if let Some(device) = device {
        return match nix::unistd::access(device, nix::unistd::AccessFlags::F_OK) {
            Ok(()) => Ok(true),
            Err(Errno::ENOENT) => Ok(false),
            Err(e) => Err(log_error_errno!(
                e,
                "Failed to determine whether device '{device}' exists"
            )),
        };
    }
    Ok(DevInfoList::manifest(lib, "FIDO2")?.is_some_and(|l| l.found > 0))
}

#[cfg(test)]
#[path = "tests/libfido2_util.rs"]
mod tests;
