//! `src/cryptsetup/cryptsetup-tokens/cryptsetup-token-systemd-tpm2.c` and `cryptsetup-token-util.c`: the plugin with
//! which libcryptsetup, and with it cryptsetup(8), unlocks volumes with the tokens of systemd-cryptenroll.

#![no_main]

sd_basic::dlopen_notes! {
    required: cryptsetup_of_plugin;
}

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::null;
use std::sync::OnceLock;

use sd_basic::hexdecoct::{base64mem, unbase64mem, unhexmem};
use sd_basic::log::LOG_DEBUG;
use sd_basic::string_util::{MakeCStringMode, make_cstring};
use sd_basic::{Errno, Result};
use sd_shared::cryptsetup_util::library::{
    CRYPT_LOG_DEBUG, CRYPT_LOG_NORMAL, LibCryptsetup, crypt_device, dlopen_cryptsetup,
};
use sd_tpm2::cryptsetup_tpm2::acquire_luks2_key;
use sd_tpm2::tpm2_util::*;
use sd_varlink::json::{self, ParseFlags, Value};

/// `systemd_tpm2_plugin_params`: what programs of systemd pass to `crypt_activate_by_token_pin()`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PluginParams {
    /// `u32::MAX` for any.
    pub search_pcr_mask: u32,
    pub device: *const c_char,
    pub signature_path: *const c_char,
    pub pcrlock_path: *const c_char,
}

/// Logs with the function of libcryptsetup, so that this appears wherever its own messages do.
#[derive(Clone, Copy)]
struct Log {
    lib: &'static LibCryptsetup,
    cd: *mut crypt_device,
}

impl Log {
    fn new(cd: *mut crypt_device) -> Result<Self> {
        Ok(Self {
            lib: dlopen_cryptsetup(LOG_DEBUG)?,
            cd,
        })
    }

    fn log(self, level: c_int, message: &str) {
        let Ok(message) = CString::new(message) else {
            return;
        };
        // SAFETY: the context is what the library passed to us, and the format takes one string.
        unsafe { (self.lib.crypt_logf)(self.cd, level, c"%s".as_ptr(), message.as_ptr()) }
    }

    fn debug(self, message: &str) {
        self.log(CRYPT_LOG_DEBUG, message);
    }

    fn debug_errno(self, e: Errno, message: &str) -> Errno {
        self.debug(&format!("{message}: {}", e.desc()));
        e
    }
}

/// Neither a panic nor an error leaves the library any other way than as a negative errno.
fn guard(f: impl FnOnce() -> Result<c_int>) -> c_int {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => -(e as c_int),
        Err(_) => -libc::ENOTRECOVERABLE,
    }
}

/// # Safety
/// A string, or null.
unsafe fn optional<'a>(s: *const c_char) -> Result<Option<&'a str>> {
    if s.is_null() {
        return Ok(None);
    }
    // SAFETY: promised by the caller.
    unsafe { CStr::from_ptr(s) }
        .to_str()
        .map(Some)
        .map_err(|_e| Errno::EINVAL)
}

/// For debugging. The version of the plugin, and of systemd.
#[unsafe(no_mangle)]
pub extern "C" fn cryptsetup_token_version() -> *const c_char {
    static VERSION: OnceLock<CString> = OnceLock::new();
    let version = VERSION.get_or_init(|| {
        let v = sd_shared::build::PROJECT_VERSION_FULL;
        CString::new(format!("1.0 systemd-v{v} ({v})")).unwrap_or_default()
    });
    version.as_ptr()
}

/// `EPERM` lets libcryptsetup go on with the next token, for what other tokens may still do better.
fn open_error(log: Log, token: c_int, e: Errno) -> Errno {
    match e {
        Errno::EAGAIN => {
            log.debug("TPM2 device not found.");
            e
        }
        Errno::ENOSTR => {
            log.debug(&format!(
                "Token {token}: no matching TPM2 token data found."
            ));
            Errno::EPERM
        }
        Errno::EREMCHG | Errno::EREMOTE | Errno::EADDRNOTAVAIL => {
            log.debug(&format!(
                "Token {token}: TPM policy does not match current system state, skipping."
            ));
            Errno::EPERM
        }
        e => log.debug_errno(e, &format!("Token {token}: open failed")),
    }
}

/// # Safety
/// As `cryptsetup_token_open_pin()`.
unsafe fn open_pin(
    cd: *mut crypt_device,
    token: c_int,
    pin: &[u8],
    usrptr: *const c_void,
) -> Result<String> {
    let log = Log::new(cd)?;
    let mut text = null();
    // SAFETY: the caller promises a valid context, and `text` is only written to.
    let r = unsafe { (log.lib.crypt_token_json_get)(cd, token, &raw mut text) };
    if r < 0 || text.is_null() {
        return Err(log.debug_errno(Errno::from_raw(-r), "Cannot read token"));
    }
    // SAFETY: the string belongs to the context, and nothing here changes a token.
    let text = unsafe { CStr::from_ptr(text) }.to_bytes();

    let pin = Some(pin)
        .filter(|p| !p.is_empty())
        .map(|p| {
            let p = make_cstring(p, MakeCStringMode::AllowTrailingNul)?;
            std::str::from_utf8(p).map_err(|_e| Errno::EINVAL)
        })
        .transpose()
        .map_err(|e| log.debug_errno(e, "Cannot normalize PIN"))?;

    // SAFETY: only programs that know what this is pass it.
    let params = unsafe { usrptr.cast::<PluginParams>().as_ref() };
    let v = json::parse(text, ParseFlags::MUST_BE_OBJECT).map_err(|e| {
        log.debug_errno(
            e.errno,
            &format!("Token {token}: failed to parse JSON data"),
        );
        Errno::EPERM
    })?;
    let data = tpm2_parse_luks2_json_no_keyslot(&v).map_err(|e| open_error(log, token, e))?;

    let (mut device, mut signature_path, mut pcrlock_path) = (None, None, None);
    if let Some(p) = params {
        if p.search_pcr_mask != u32::MAX && p.search_pcr_mask != data.hash_pcr_mask {
            log.debug(&format!(
                "Token {token}: PCR mask doesn't match expectation ({} vs. {})",
                data.hash_pcr_mask, p.search_pcr_mask
            ));
            return Err(Errno::EPERM);
        }
        // SAFETY: a PluginParams has strings or null in all three.
        device = unsafe { optional(p.device) }?;
        // SAFETY: as above.
        signature_path = unsafe { optional(p.signature_path) }?;
        // SAFETY: as above.
        pcrlock_path = unsafe { optional(p.pcrlock_path) }?;
    }
    let key = acquire_luks2_key(device, &data, signature_path, pcrlock_path, pin)
        .map_err(|e| open_error(log, token, e))?;
    // In Base64, for compatibility with systemd-homed.
    Ok(base64mem(&*key))
}

/// Gets the passphrase that a token is for.
///
/// # Safety
/// The context is a valid one for LUKS2, `pin` has `pin_size` bytes or is null, there is room for the results, and
/// `usrptr` is null or a [`PluginParams`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cryptsetup_token_open_pin(
    cd: *mut crypt_device,
    token: c_int,
    pin: *const c_char,
    pin_size: usize,
    ret_password: *mut *mut c_char,
    ret_password_len: *mut usize,
    usrptr: *mut c_void,
) -> c_int {
    guard(|| {
        // SAFETY: promised by the caller.
        let pin = unsafe {
            if pin.is_null() {
                &[]
            } else {
                std::slice::from_raw_parts(pin.cast::<u8>(), pin_size)
            }
        };
        // SAFETY: promised by the caller.
        let mut password = unsafe { open_pin(cd, token, pin, usrptr) }?.into_bytes();
        // SAFETY: any size will do, and the result is checked. `cryptsetup_token_buffer_free()` frees it.
        let buffer = unsafe { libc::calloc(password.len() + 1, 1) }.cast::<u8>();
        if buffer.is_null() {
            return Err(Errno::ENOMEM);
        }
        // SAFETY: the buffer is new, and larger than the password.
        unsafe { buffer.copy_from_nonoverlapping(password.as_ptr(), password.len()) };
        // SAFETY: the caller promises room for both results.
        unsafe { ret_password.write(buffer.cast()) };
        // SAFETY: as above.
        unsafe { ret_password_len.write(password.len()) };
        sd_basic::memory_util::explicit_bzero_safe(&mut password);
        Ok(0)
    })
}

/// `cryptsetup_token_open_pin()` without a PIN.
///
/// # Safety
/// The same.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cryptsetup_token_open(
    cd: *mut crypt_device,
    token: c_int,
    ret_password: *mut *mut c_char,
    ret_password_len: *mut usize,
    usrptr: *mut c_void,
) -> c_int {
    // SAFETY: promised by the caller.
    unsafe {
        cryptsetup_token_open_pin(cd, token, null(), 0, ret_password, ret_password_len, usrptr)
    }
}

/// Erases and frees a password.
///
/// # Safety
/// It is one that this library returned, or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cryptsetup_token_buffer_free(buffer: *mut c_void, _buffer_len: usize) {
    if buffer.is_null() {
        return;
    }
    // SAFETY: the caller promises that it is a buffer of `cryptsetup_token_open_pin()`, which comes from calloc().
    let size = unsafe { libc::malloc_usable_size(buffer) };
    // SAFETY: the allocation is that large.
    unsafe { libc::explicit_bzero(buffer, size) };
    // SAFETY: as for the size, and the caller gives it up.
    unsafe { libc::free(buffer) };
}

/// How `crypt_dump()` indents.
const CRYPT_DUMP_LINE_SEP: &str = "\n\t            ";

/// `crypt_dump_buffer_to_hex_string()`: 16 bytes in a line.
fn dump_hex(data: &[u8]) -> String {
    let line = |l: &[u8]| {
        l.iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    data.chunks(16)
        .map(line)
        .collect::<Vec<_>>()
        .join(CRYPT_DUMP_LINE_SEP)
}

fn dump(log: Log, text: &CStr) -> Result {
    let v = json::parse(text.to_bytes(), ParseFlags::MUST_BE_OBJECT)
        .map_err(|e| log.debug_errno(e.errno, "Failed to parse systemd-tpm2 JSON object"))?;
    let t = tpm2_parse_luks2_json_no_keyslot(&v)
        .map_err(|e| log.debug_errno(e, "Failed to parse systemd-tpm2 JSON fields"))?;

    let line =
        |name: &str, value: &str| log.log(CRYPT_LOG_NORMAL, &format!("\t{name:<18}{value}\n"));
    let flag = |f| if t.flags.contains(f) { "true" } else { "false" };
    let is_set = |v: &[u8]| if v.is_empty() { "false" } else { "true" };
    line("tpm2-hash-pcrs:", &tpm2_pcr_mask_to_string(t.hash_pcr_mask));
    line(
        "tpm2-pcr-bank:",
        tpm2_hash_alg_to_string(t.pcr_bank).unwrap_or("n/a"),
    );
    log.log(
        CRYPT_LOG_NORMAL,
        &format!(
            "\ttpm2-pubkey:{CRYPT_DUMP_LINE_SEP}{}\n",
            if t.pubkey.is_empty() {
                "(null)".to_owned()
            } else {
                dump_hex(&t.pubkey)
            }
        ),
    );
    line(
        "tpm2-pubkey-ref:",
        t.pubkey_policy_ref.as_deref().unwrap_or("(null)"),
    );
    line(
        "tpm2-pubkey-pcrs:",
        &tpm2_pcr_mask_to_string(t.pubkey_pcr_mask),
    );
    if t.primary_alg != 0 {
        line(
            "tpm2-primary-alg:",
            tpm2_asym_alg_to_string(t.primary_alg).unwrap_or("n/a"),
        );
    }
    line("tpm2-pin:", flag(TPM2Flags::USE_PIN));
    line("tpm2-pcrlock:", flag(TPM2Flags::USE_PCRLOCK));
    line("tpm2-argon2id:", flag(TPM2Flags::USE_ARGON2ID));
    line("tpm2-salt:", is_set(&t.salt));
    line("tpm2-srk:", is_set(&t.srk));
    line("tpm2-pcrlock-nv:", is_set(&t.pcrlock_nv));
    for p in &t.policy_hash {
        log.log(
            CRYPT_LOG_NORMAL,
            &format!("\ttpm2-policy-hash:{CRYPT_DUMP_LINE_SEP}{}\n", dump_hex(p)),
        );
    }
    for b in &t.blobs {
        log.log(
            CRYPT_LOG_NORMAL,
            &format!("\ttpm2-blob:  {}\n", dump_hex(b)),
        );
    }
    Ok(())
}

/// Prints what is in a token, for `crypt_dump()`.
///
/// # Safety
/// The context is valid, and `json` a string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cryptsetup_token_dump(cd: *mut crypt_device, json: *const c_char) {
    guard(|| {
        // SAFETY: promised by the caller.
        dump(Log::new(cd)?, unsafe { CStr::from_ptr(json) }).map(|()| 0)
    });
}

/// Whether a field of one item or an array of them can be decoded.
fn validate_items(
    log: Log,
    v: &Value,
    name: &str,
    encoding: &str,
    decode: fn(&str) -> Result<Vec<u8>>,
) -> Result<bool> {
    let items = match v.get(name) {
        None => {
            log.debug(&format!("TPM2 token data lacks '{name}' field."));
            return Ok(false);
        }
        Some(v) => v
            .as_array()
            .map_or(std::slice::from_ref(v), |a| a.as_slice()),
    };
    for i in items {
        i.as_str()
            .ok_or(Errno::EINVAL)
            .and_then(decode)
            .map_err(|e| {
                log.debug_errno(e, &format!("Invalid {encoding} data in '{name}' field"))
            })?;
    }
    Ok(true)
}

fn validate(log: Log, text: &CStr) -> Result<bool> {
    let refuse = |why: &str| {
        log.debug(why);
        Ok(false)
    };
    let v = json::parse(text.to_bytes(), ParseFlags::MUST_BE_OBJECT)
        .map_err(|e| log.debug_errno(e.errno, "Could not parse systemd-tpm2 json object"))?;

    let Some(pcrs) = v.get("tpm2-pcrs").and_then(Value::as_array) else {
        return refuse("TPM2 token data lacks 'tpm2-pcrs' field.");
    };
    for e in pcrs {
        if !e.is_number() {
            return refuse("TPM2 PCR is not a number.");
        }
        // Upstream takes a number that is not an unsigned integer for 0.
        if json::unsigned(e).unwrap_or(0) >= u64::from(TPM2_PCRS_MAX) {
            return refuse("TPM2 PCR number out of range.");
        }
    }

    // Older versions did not write these two.
    if let Some(w) = v.get("tpm2-pcr-bank") {
        let Some(s) = w.as_str() else {
            return refuse("TPM2 PCR bank is not a string.");
        };
        if tpm2_hash_alg_from_string(s).is_err() {
            return refuse(&format!("TPM2 PCR bank invalid or not supported: {s}."));
        }
    }
    if let Some(w) = v.get("tpm2-primary-alg") {
        let Some(s) = w.as_str() else {
            return refuse("TPM2 primary key algorithm is not a string.");
        };
        if tpm2_asym_alg_from_string(s).is_err() {
            return refuse(&format!(
                "TPM2 primary key algorithm invalid or not supported: {s}"
            ));
        }
    }

    if !validate_items(log, &v, "tpm2-blob", "base64", |s| unbase64mem(s))?
        || !validate_items(log, &v, "tpm2-policy-hash", "hex", |s| unhexmem(s))?
    {
        return Ok(false);
    }
    if v.get("tpm2-pin").is_some_and(|w| !w.is_boolean()) {
        return refuse("TPM2 PIN policy is not a boolean.");
    }
    Ok(true)
}

/// Whether this is one of our tokens: 0 if so, 1 or an error if not.
///
/// # Safety
/// The context is valid, and `json` a string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cryptsetup_token_validate(
    cd: *mut crypt_device,
    json: *const c_char,
) -> c_int {
    guard(|| {
        // SAFETY: promised by the caller.
        validate(Log::new(cd)?, unsafe { CStr::from_ptr(json) }).map(|valid| c_int::from(!valid))
    })
}
