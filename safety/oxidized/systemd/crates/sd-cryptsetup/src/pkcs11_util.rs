//! `src/shared/pkcs11-util.c`: PKCS#11 tokens. p11-kit says which there are, and is loaded at run time.
//!
//! [`pkcs11_find_token()`] calls a function with a [`Token`] for every one that a URI matches. That stands for the module,
//! session, slot and URI that upstream passes separately.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::mem::MaybeUninit;
use std::ptr::{NonNull, null, null_mut};

use sd_basic::ask_password_api::{
    AskPasswordFlags, AskPasswordRequest, Passwords, ask_password_auto,
};
use sd_basic::env_util::getenv_steal_erase;
use sd_basic::escape::cescape;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, log_get_max_level};
use sd_basic::memory_util::Erased;
use sd_basic::random_util::{random_pool_size, random_write_entropy};
use sd_basic::string_util::{in_charset, strstrip};
use sd_basic::time::{USEC_INFINITY, Usec};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno,
    log_error_errno_field, log_info, log_info_errno_field, log_warning,
};
use sd_shared::crypto_util::{
    EVP_PKEY_RSA, Pkey, X509, dlopen_libcrypto, ecc_pkey_from_params_point, ecc_point_compress,
    openssl_pubkey_from_der, rsa_pkey_from_n_e, x509_from_der, x509_get_pubkey,
    x509_get_subject_oneline,
};
use sd_shared::format_table::{Cell, Table};
use sd_shared::{log_error_synthetic, log_full_synthetic};

use crate::log_debug_synthetic;
use crate::pkcs11::*;

/// A very superficial checker for the syntax of RFC 7512
pub fn pkcs11_uri_valid(uri: &str) -> bool {
    const ALLOWED: &str =
        "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ.~/-_?;&%=";
    uri.strip_prefix("pkcs11:")
        .is_some_and(|p| !p.is_empty() && in_charset(p, ALLOWED))
}

sd_basic::string_table! {
    /// How the key was encrypted that an RSA key on the token decrypts. SHA-256 is preferred, but not all tokens have it.
    pub enum Pkcs11RsaPadding {
        Pkcs1V15 = "pkcs1",
        OaepSha1 = "oaep-sha1",
        OaepSha256 = "oaep-sha256",
    }
}

/// `None` is PKCS#1 v1.5.
pub fn pkcs11_rsa_padding_to_oaep_hash(p: Option<Pkcs11RsaPadding>) -> Option<&'static str> {
    match p {
        Some(Pkcs11RsaPadding::OaepSha1) => Some("SHA-1"),
        Some(Pkcs11RsaPadding::OaepSha256) => Some("SHA-256"),
        _ => None,
    }
}

pub fn dlopen_p11kit(log_level: i32) -> Result<&'static P11Kit> {
    P11Kit::get(log_level)
}

/// # Safety
/// `s` is NULL or a string.
unsafe fn text(s: *const c_char) -> String {
    if s.is_null() {
        return "(null)".to_owned();
    }
    // SAFETY: as the caller says.
    unsafe { CStr::from_ptr(s).to_string_lossy().into_owned() }
}

/// # Safety
/// `s` is NULL or a string from malloc(), which is freed.
unsafe fn take_text(s: *mut c_char) -> Option<String> {
    // SAFETY: the caller says that it is a string if it is not NULL.
    let t = (!s.is_null()).then(|| unsafe { text(s) });
    // SAFETY: the caller says that it is from malloc(). It was copied, so nobody uses it any more.
    unsafe { libc::free(s.cast()) };
    t
}

fn strerror(lib: &P11Kit, rv: CK_RV) -> String {
    // SAFETY: any number is allowed.
    let s = unsafe { (lib.p11_kit_strerror)(rv) };
    // SAFETY: the result is a constant string.
    unsafe { text(s) }
}

/// A `P11KitUri`
pub struct Uri {
    lib: &'static P11Kit,
    uri: NonNull<P11KitUri>,
}

impl Drop for Uri {
    fn drop(&mut self) {
        // SAFETY: the URI is ours.
        unsafe { (self.lib.p11_kit_uri_free)(self.uri.as_ptr()) }
    }
}

impl Uri {
    fn new(lib: &'static P11Kit) -> Result<Self> {
        // SAFETY: the function takes no arguments.
        let uri = NonNull::new(unsafe { (lib.p11_kit_uri_new)() }).ok_or(Errno::ENOMEM)?;
        Ok(Self { lib, uri })
    }

    /// `uri_from_string()`
    pub fn from_string(s: &str) -> Result<Self> {
        let uri = Self::new(dlopen_p11kit(LOG_DEBUG)?)?;
        let s = CString::new(s).map_err(|_has_nul| Errno::EINVAL)?;
        // SAFETY: the string and the URI are valid.
        let r = unsafe {
            (uri.lib.p11_kit_uri_parse)(s.as_ptr(), P11_KIT_URI_FOR_ANY, uri.uri.as_ptr())
        };
        if r != P11_KIT_URI_OK {
            return Err(Errno::EINVAL);
        }
        Ok(uri)
    }

    fn from_module_info(lib: &'static P11Kit, info: &CK_INFO) -> Result<Self> {
        let uri = Self::new(lib)?;
        // SAFETY: the URI is valid.
        let part = unsafe { (lib.p11_kit_uri_get_module_info)(uri.uri.as_ptr()) };
        // SAFETY: the structure is part of the URI, which nobody else has yet.
        unsafe { part.write(*info) };
        Ok(uri)
    }

    fn from_slot_info(lib: &'static P11Kit, info: &CK_SLOT_INFO) -> Result<Self> {
        let uri = Self::new(lib)?;
        // SAFETY: the URI is valid.
        let part = unsafe { (lib.p11_kit_uri_get_slot_info)(uri.uri.as_ptr()) };
        // SAFETY: the structure is part of the URI, which nobody else has yet.
        unsafe { part.write(*info) };
        Ok(uri)
    }

    fn from_token_info(lib: &'static P11Kit, info: &CK_TOKEN_INFO) -> Result<Self> {
        let uri = Self::new(lib)?;
        // SAFETY: the URI is valid.
        let part = unsafe { (lib.p11_kit_uri_get_token_info)(uri.uri.as_ptr()) };
        // SAFETY: the structure is part of the URI, which nobody else has yet.
        unsafe { part.write(*info) };
        Ok(uri)
    }

    /// The text, or what is wrong.
    pub fn format(&self) -> std::result::Result<String, String> {
        let mut s = null_mut();
        let uri = self.uri.as_ptr();
        // SAFETY: the URI is valid, and there is room for the result.
        let r = unsafe { (self.lib.p11_kit_uri_format)(uri, P11_KIT_URI_FOR_ANY, &raw mut s) };
        // SAFETY: the string is still NULL, or ours to free.
        match unsafe { take_text(s) } {
            Some(s) if r == P11_KIT_URI_OK => Ok(s),
            _ => {
                // SAFETY: any number is allowed.
                let message = unsafe { (self.lib.p11_kit_uri_message)(r) };
                // SAFETY: the result is a constant string.
                Err(unsafe { text(message) })
            }
        }
    }

    fn matches_token(&self, info: &CK_TOKEN_INFO) -> bool {
        // SAFETY: both are valid.
        unsafe { (self.lib.p11_kit_uri_match_token_info)(self.uri.as_ptr(), info) != 0 }
    }

    /// The attributes of the object that it names. They point into the URI.
    fn attributes(&self) -> &[CK_ATTRIBUTE] {
        let mut n = 0;
        // SAFETY: the URI is valid, and there is room for the result.
        let p = unsafe { (self.lib.p11_kit_uri_get_attributes)(self.uri.as_ptr(), &raw mut n) };
        if p.is_null() || n == 0 {
            return &[];
        }
        // SAFETY: the array has this size and is part of the URI, which does not change as long as it is borrowed.
        unsafe { std::slice::from_raw_parts(p, n as usize) }
    }

    pub fn has_class(&self) -> bool {
        // SAFETY: the URI is valid.
        !unsafe { (self.lib.p11_kit_uri_get_attribute)(self.uri.as_ptr(), CKA_CLASS) }.is_null()
    }

    /// Names an object of this class from now on.
    pub fn set_class(&mut self, mut class: CK_OBJECT_CLASS) -> Result {
        let mut attribute = CK_ATTRIBUTE {
            kind: CKA_CLASS,
            pValue: (&raw mut class).cast(),
            ulValueLen: size_of_val(&class) as CK_ULONG,
        };
        // SAFETY: the library copies the attribute.
        let r =
            unsafe { (self.lib.p11_kit_uri_set_attribute)(self.uri.as_ptr(), &raw mut attribute) };
        if r == P11_KIT_URI_OK {
            Ok(())
        } else {
            Err(Errno::EIO)
        }
    }
}

/// The value of an attribute with a fixed size, `None` if it has another one.
fn attribute_ulong(a: &CK_ATTRIBUTE) -> Option<CK_ULONG> {
    if a.pValue.is_null() || a.ulValueLen as usize != size_of::<CK_ULONG>() {
        return None;
    }
    // SAFETY: the value has this size.
    Some(unsafe { a.pValue.cast::<CK_ULONG>().read_unaligned() })
}

/// Such texts are padded with blanks, and have no NUL at the end. Like upstream this leaves blanks in front, and a text that has
/// nothing else, as they are.
fn padded(s: &[u8]) -> String {
    let s = &s[..s.iter().position(|b| *b == 0).unwrap_or(s.len())];
    let s = String::from_utf8_lossy(s);
    match strstrip(&s) {
        "" => s.into_owned(),
        _ => s.trim_end_matches([' ', '\t', '\n', '\r']).to_owned(),
    }
}

pub fn pkcs11_token_label(token_info: &CK_TOKEN_INFO) -> String {
    padded(&token_info.label)
}

pub fn pkcs11_token_manufacturer_id(token_info: &CK_TOKEN_INFO) -> String {
    padded(&token_info.manufacturerID)
}

pub fn pkcs11_token_model(token_info: &CK_TOKEN_INFO) -> String {
    padded(&token_info.model)
}

#[derive(Clone, Copy)]
struct Module<'a> {
    lib: &'static P11Kit,
    m: &'a CK_FUNCTION_LIST,
}

impl Module<'_> {
    fn strerror(&self, rv: CK_RV) -> String {
        strerror(self.lib, rv)
    }

    /// Has a function of the module fill in a structure.
    fn get<T>(
        &self,
        f: impl FnOnce(&CK_FUNCTION_LIST, *mut T) -> CK_RV,
    ) -> std::result::Result<T, CK_RV> {
        let mut t = MaybeUninit::zeroed();
        match f(self.m, t.as_mut_ptr()) {
            // SAFETY: the structures of PKCS#11 are plain data, which zeroes are valid for.
            CKR_OK => Ok(unsafe { t.assume_init() }),
            rv => Err(rv),
        }
    }

    fn token_info(&self, slot: CK_SLOT_ID) -> std::result::Result<CK_TOKEN_INFO, CK_RV> {
        // SAFETY: the function fills in this structure.
        self.get(|m, info| unsafe { (m.C_GetTokenInfo)(slot, info) })
    }

    /// `pkcs11_get_slot_list_malloc()`
    fn slot_list(&self) -> std::result::Result<Vec<CK_SLOT_ID>, CK_RV> {
        for _ in 0..16 {
            // SAFETY: without an array the function returns the number.
            let mut n = self.get(|m, n| unsafe { (m.C_GetSlotList)(0, null_mut(), n) })?;
            if n == 0 {
                return Ok(Vec::new());
            }
            let mut slots = vec![0; n as usize];
            // SAFETY: the array has this many elements.
            match unsafe { (self.m.C_GetSlotList)(0, slots.as_mut_ptr(), &raw mut n) } {
                CKR_OK => {
                    slots.truncate(n as usize);
                    return Ok(slots);
                }
                // Somebody plugged something in in between.
                CKR_BUFFER_TOO_SMALL => {}
                rv => return Err(rv),
            }
        }
        Err(CKR_BUFFER_TOO_SMALL)
    }
}

/// A token with a session.
pub struct Token<'a> {
    module: Module<'a>,
    session: CK_SESSION_HANDLE,
    pub slot_id: CK_SLOT_ID,
    pub slot_info: CK_SLOT_INFO,
    pub token_info: CK_TOKEN_INFO,
    uri: Option<&'a Uri>,
}

/// What to do with an attribute that is asked for: only its size is wanted, or its value too.
type Buffer<'b> = Option<&'b mut [u8]>;

impl Token<'_> {
    pub fn strerror(&self, rv: CK_RV) -> String {
        self.module.strerror(rv)
    }

    /// `C_Login()` of the user, without a PIN through the protected authentication path.
    pub fn login(&self, pin: Option<&[u8]>) -> CK_RV {
        let (p, size) = pin.map_or((null(), 0), |pin| (pin.as_ptr(), pin.len()));
        // SAFETY: the PIN has this size, and is only read.
        unsafe { (self.module.m.C_Login)(self.session, CKU_USER, p.cast_mut(), size as CK_ULONG) }
    }

    /// `token_info` as it is now, which matters after an attempt to log in.
    pub fn updated_token_info(&self) -> std::result::Result<CK_TOKEN_INFO, CK_RV> {
        self.module.token_info(self.slot_id)
    }

    /// `C_GetAttributeValue()`. Returns the sizes as well, [`CK_UNAVAILABLE_INFORMATION`] for an attribute that the object
    /// does not have, in which case the result is `CKR_ATTRIBUTE_TYPE_INVALID`.
    fn get_attribute_value<const N: usize>(
        &self,
        object: CK_OBJECT_HANDLE,
        wanted: [(CK_ULONG, Buffer<'_>); N],
    ) -> (CK_RV, [CK_ULONG; N]) {
        let mut attributes = wanted.map(|(kind, buffer)| match buffer {
            Some(b) => CK_ATTRIBUTE {
                kind,
                pValue: b.as_mut_ptr().cast(),
                ulValueLen: b.len() as CK_ULONG,
            },
            None => CK_ATTRIBUTE {
                kind,
                pValue: null_mut(),
                ulValueLen: 0,
            },
        });
        // SAFETY: every attribute has a buffer of the size that it says.
        let rv = unsafe {
            (self.module.m.C_GetAttributeValue)(
                self.session,
                object,
                attributes.as_mut_ptr(),
                N as CK_ULONG,
            )
        };
        (rv, attributes.map(|a| a.ulValueLen))
    }

    /// One attribute, whose size is not known. The error comes with whether it was the size that could not be read.
    fn read_attribute(
        &self,
        object: CK_OBJECT_HANDLE,
        kind: CK_ULONG,
    ) -> std::result::Result<Vec<u8>, (bool, CK_RV)> {
        let (rv, [size]) = self.get_attribute_value(object, [(kind, None)]);
        if rv != CKR_OK {
            return Err((true, rv));
        }
        self.read_attribute_of_size(object, kind, size)
            .map_err(|rv| (false, rv))
    }

    fn read_attribute_of_size(
        &self,
        object: CK_OBJECT_HANDLE,
        kind: CK_ULONG,
        size: CK_ULONG,
    ) -> std::result::Result<Vec<u8>, CK_RV> {
        let mut buffer = Vec::new();
        buffer
            .try_reserve_exact(size as usize)
            .map_err(|_no_memory| CKR_HOST_MEMORY)?;
        buffer.resize(size as usize, 0);
        let (rv, [size]) = self.get_attribute_value(object, [(kind, Some(&mut buffer))]);
        if rv != CKR_OK {
            return Err(rv);
        }
        buffer.truncate(size as usize);
        Ok(buffer)
    }

    fn key_type(&self, object: CK_OBJECT_HANDLE) -> std::result::Result<CK_ULONG, CK_RV> {
        let mut value = CK_ULONG::default().to_ne_bytes();
        match self.get_attribute_value(object, [(CKA_KEY_TYPE, Some(&mut value))]) {
            (CKR_OK, _) => Ok(CK_ULONG::from_ne_bytes(value)),
            (rv, _) => Err(rv),
        }
    }

    /// Calls the function for each object with these attributes until it returns false, and ends the search unless it
    /// fails.
    fn find_objects(
        &self,
        log_level: i32,
        attributes: &[CK_ATTRIBUTE],
        mut f: impl FnMut(CK_OBJECT_HANDLE) -> Result<bool>,
    ) -> Result {
        let m = self.module.m;
        // SAFETY: the function only reads the attributes, and what they point to is there as long as they are.
        let rv = unsafe {
            (m.C_FindObjectsInit)(
                self.session,
                attributes.as_ptr().cast_mut(),
                attributes.len() as CK_ULONG,
            )
        };
        if rv != CKR_OK {
            return Err(log_full_synthetic!(
                log_level,
                Errno::EIO,
                "Failed to initialize object find call: {}",
                self.strerror(rv)
            ));
        }
        loop {
            let (mut object, mut n) = (0, 0);
            // SAFETY: there is room for one object.
            let rv = unsafe { (m.C_FindObjects)(self.session, &raw mut object, 1, &raw mut n) };
            if rv != CKR_OK {
                return Err(log_full_synthetic!(
                    log_level,
                    Errno::EIO,
                    "Failed to find objects: {}",
                    self.strerror(rv)
                ));
            }
            if n == 0 || !f(object)? {
                break;
            }
        }
        // SAFETY: the session is valid.
        let rv = unsafe { (m.C_FindObjectsFinal)(self.session) };
        if rv != CKR_OK {
            return Err(log_full_synthetic!(
                log_level,
                Errno::EIO,
                "Failed to finalize object find call: {}",
                self.strerror(rv)
            ));
        }
        Ok(())
    }
}

/// Without a PIN, or with that. `ENOANO`: one is needed. `ENOLCK`: it is the wrong one. `EPERM`: it is locked.
pub fn pkcs11_token_login_by_pin(
    t: &Token<'_>,
    token_info: &CK_TOKEN_INFO,
    token_label: &str,
    pin: Option<&[u8]>,
) -> Result {
    let failed = |rv| {
        log_error_synthetic!(
            Errno::EIO,
            "Failed to log into security token '{token_label}': {}",
            t.strerror(rv)
        )
    };

    if token_info.flags & CKF_PROTECTED_AUTHENTICATION_PATH != 0 {
        return match t.login(None) {
            CKR_OK => {
                log_info!(
                    "Successfully logged into security token '{token_label}' via protected authentication path."
                );
                Ok(())
            }
            rv => Err(failed(rv)),
        };
    }
    if token_info.flags & CKF_LOGIN_REQUIRED == 0 {
        log_info!("No login into security token '{token_label}' required.");
        return Ok(());
    }
    let pin = pin.ok_or(Errno::ENOANO)?;
    match t.login(Some(pin)) {
        CKR_OK => {
            log_info!("Successfully logged into security token '{token_label}'.");
            Ok(())
        }
        CKR_PIN_LOCKED => Err(log_error_synthetic!(
            Errno::EPERM,
            "PIN has been locked, please reset PIN of security token '{token_label}'."
        )),
        CKR_PIN_INCORRECT | CKR_PIN_LEN_RANGE => {
            sd_basic::log_notice!("PIN for token '{token_label}' is incorrect, please try again.");
            Err(Errno::ENOLCK)
        }
        rv => Err(failed(rv)),
    }
}

/// Who is asked for the PIN, and how.
#[derive(Clone, Copy, Debug)]
pub struct AskPin<'a> {
    /// What is to be unlocked, for the question.
    pub friendly_name: &'a str,
    pub icon: Option<&'a str>,
    pub keyring: Option<&'a str>,
    pub credential: Option<&'a str>,
    /// In `CLOCK_MONOTONIC`, 0 or `USEC_INFINITY` for no limit.
    pub until: Usec,
    pub flags: AskPasswordFlags,
}

/// Asks for the PIN if one is needed, three times at most. Returns the one that was used.
pub fn pkcs11_token_login(t: &Token<'_>, ask: &AskPin<'_>) -> Result<Option<Erased>> {
    let mut token_info = t.token_info;
    let token_label = pkcs11_token_label(&token_info);
    let token_uri_string = Uri::from_token_info(t.module.lib, &token_info)?
        .format()
        .map_err(|e| {
            log_warning!("Failed to format slot URI: {e}");
            Errno::EAGAIN
        })?;

    match pkcs11_token_login_by_pin(t, &token_info, &token_label, None) {
        Err(Errno::ENOANO) => {}
        r => return r.map(|()| None),
    }

    let id = format!("pkcs11:{}", cescape(&token_uri_string));
    let friendly_name = ask.friendly_name;
    for tries in 0..3 {
        let envpin = getenv_steal_erase("PIN")
            .map_err(|e| log_error_errno!(e, "Failed to acquire PIN from environment"))?;
        let passwords = if let Some(envpin) = envpin {
            Passwords::from(vec![envpin])
        } else if ask.flags.contains(AskPasswordFlags::HEADLESS) {
            return Err(log_error_synthetic!(
                Errno::ENOPKG,
                "PIN querying disabled via 'headless' option. Use the 'PIN' environment variable."
            ));
        } else {
            let text = if token_info.flags & CKF_USER_PIN_FINAL_TRY != 0 {
                format!(
                    "Please enter correct PIN for security token '{token_label}' in order to unlock {friendly_name} (final try):"
                )
            } else if token_info.flags & CKF_USER_PIN_COUNT_LOW != 0 {
                format!(
                    "PIN has been entered incorrectly previously, please enter correct PIN for security token '{token_label}' in order to unlock {friendly_name}:"
                )
            } else if tries == 0 {
                format!(
                    "Please enter PIN for security token '{token_label}' in order to unlock {friendly_name}:"
                )
            } else {
                format!(
                    "Please enter PIN for security token '{token_label}' in order to unlock {friendly_name} (try #{}):",
                    tries + 1
                )
            };
            let request = AskPasswordRequest {
                message: Some(&text),
                icon: ask.icon,
                id: Some(&id),
                keyring: ask.keyring,
                credential: ask.credential,
                until: ask.until,
                ..Default::default()
            };
            ask_password_auto(&request, ask.flags).map_err(|e| {
                log_error_errno!(e, "Failed to query PIN for security token '{token_label}'")
            })?
        };

        for i in passwords.iter() {
            match pkcs11_token_login_by_pin(t, &token_info, &token_label, Some(i.as_bytes())) {
                Err(Errno::ENOLCK) => {}
                r => return r.map(|()| Some(Erased::from(i.as_bytes().to_vec()))),
            }
            // The next question depends on what has become of the flags.
            token_info = pkcs11_token_updated_info(t)
                .map_err(|(e, message)| log_error_synthetic!(e, "{message}"))?;
        }
    }
    Err(log_error_synthetic!(
        Errno::EPERM,
        "Too many attempts to log into token '{token_label}'."
    ))
}

/// After an attempt to log in the flags may be others. The error comes with a message, which the caller logs.
pub fn pkcs11_token_updated_info(
    t: &Token<'_>,
) -> std::result::Result<CK_TOKEN_INFO, (Errno, String)> {
    t.module.token_info(t.slot_id).map_err(|rv| {
        let message = format!(
            "Failed to acquire updated security token information for slot {}: {}",
            t.slot_id,
            t.strerror(rv)
        );
        (Errno::EIO, message)
    })
}

fn read_public_key_info(t: &Token<'_>, object: CK_OBJECT_HANDLE) -> Result<Pkey> {
    let der = t
        .read_attribute(object, CKA_PUBLIC_KEY_INFO)
        .map_err(|(size, rv)| {
            let e = t.strerror(rv);
            if size {
                log_debug_synthetic!(
                    Errno::EINVAL,
                    "Failed to get size of CKA_PUBLIC_KEY_INFO: {e}"
                )
            } else {
                log_debug_synthetic!(Errno::EIO, "Failed to read CKA_PUBLIC_KEY_INFO: {e}")
            }
        })?;
    if der.is_empty() {
        return Err(log_debug_synthetic!(
            Errno::ENOENT,
            "CKA_PUBLIC_KEY_INFO is empty"
        ));
    }
    openssl_pubkey_from_der(&der).map_err(|_logged| {
        log_debug_synthetic!(Errno::EBADMSG, "Failed to parse CKA_PUBLIC_KEY_INFO")
    })
}

/// Two attributes that both have to be there. `kind` is what the messages say the key is.
fn read_key_parts(
    t: &Token<'_>,
    object: CK_OBJECT_HANDLE,
    kind: &str,
    parts: [(CK_ULONG, &str); 2],
) -> Result<[Vec<u8>; 2]> {
    let (rv, sizes) = t.get_attribute_value(object, parts.map(|(p, _)| (p, None)));
    if rv != CKR_OK {
        return Err(log_debug_synthetic!(
            Errno::EIO,
            "Failed to get size of attributes of {kind} public key: {}",
            t.strerror(rv)
        ));
    }
    for ((_, name), size) in parts.iter().zip(sizes) {
        if size == 0 {
            return Err(log_debug_synthetic!(
                Errno::EINVAL,
                "{}{} public key has empty {name}.",
                kind[..1].to_uppercase(),
                &kind[1..]
            ));
        }
    }
    let read = |i: usize| {
        t.read_attribute_of_size(object, parts[i].0, sizes[i])
            .map_err(|rv| {
                log_debug_synthetic!(
                    Errno::EIO,
                    "Failed to get attributes of {kind} public key: {}",
                    t.strerror(rv)
                )
            })
    };
    Ok([read(0)?, read(1)?])
}

pub fn pkcs11_token_read_public_key(t: &Token<'_>, object: CK_OBJECT_HANDLE) -> Result<Pkey> {
    dlopen_libcrypto(LOG_DEBUG)?;
    if let Ok(pkey) = read_public_key_info(t, object) {
        return Ok(pkey);
    }
    let key_type = t.key_type(object).map_err(|rv| {
        log_debug_synthetic!(
            Errno::EIO,
            "Failed to get CKA_KEY_TYPE of a public key: {}",
            t.strerror(rv)
        )
    })?;
    match key_type {
        CKK_RSA => {
            let parts = [
                (CKA_MODULUS, "CKA_MODULUS"),
                (CKA_PUBLIC_EXPONENT, "CKA_PUBLIC_EXPONENT"),
            ];
            let [n, e] = read_key_parts(t, object, "an RSA", parts)?;
            rsa_pkey_from_n_e(&n, &e).map_err(|e| {
                log_debug_errno_field!(e, "Failed to create an EVP_PKEY from RSA parameters.")
            })
        }
        CKK_EC => {
            let parts = [
                (CKA_EC_PARAMS, "CKA_EC_PARAMS"),
                (CKA_EC_POINT, "CKA_EC_POINT"),
            ];
            let [params, point] = read_key_parts(t, object, "an EC", parts)?;
            ecc_pkey_from_params_point(&params, &point)
        }
        _ => Err(log_debug_synthetic!(
            Errno::EOPNOTSUPP,
            "Unsupported type of public key: {key_type}"
        )),
    }
}

pub fn pkcs11_token_read_x509_certificate(t: &Token<'_>, object: CK_OBJECT_HANDLE) -> Result<X509> {
    let der = t.read_attribute(object, CKA_VALUE).map_err(|(size, rv)| {
        log_debug_synthetic!(
            Errno::EIO,
            "Failed to read X.509 certificate {} off token: {}",
            if size { "size" } else { "data" },
            t.strerror(rv)
        )
    })?;
    dlopen_libcrypto(LOG_DEBUG)?;
    let certificate = x509_from_der(&der).map_err(|_logged| {
        log_debug_synthetic!(Errno::EBADMSG, "Failed to parse X.509 certificate.")
    })?;
    log_debug!(
        "Using X.509 certificate issued for '{}'.",
        x509_get_subject_oneline(&certificate)?
    );
    Ok(certificate)
}

/// The private key that the URI names. It may name the token only, if there is one suitable key on that.
pub fn pkcs11_token_find_private_key(t: &Token<'_>) -> Result<CK_OBJECT_HANDLE> {
    static REQUIRED_CLASS: CK_OBJECT_CLASS = CKO_PRIVATE_KEY;

    let mut attributes = t.uri.map(Uri::attributes).unwrap_or_default().to_vec();
    let mut found_class = false;
    for a in attributes.iter().filter(|a| a.kind == CKA_CLASS) {
        match attribute_ulong(a) {
            None => {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Invalid PKCS#11 CKA_CLASS attribute size."
                ));
            }
            Some(CKO_PRIVATE_KEY) => found_class = true,
            Some(_) => {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Selected PKCS#11 object is not a private key, refusing."
                ));
            }
        }
    }
    if !found_class {
        attributes.push(CK_ATTRIBUTE {
            kind: CKA_CLASS,
            pValue: (&raw const REQUIRED_CLASS).cast_mut().cast(),
            ulValueLen: size_of_val(&REQUIRED_CLASS) as CK_ULONG,
        });
    }

    let mut private_keys = Vec::new();
    t.find_objects(LOG_ERR, &attributes, |candidate| {
        let mut key_type = CK_ULONG::default().to_ne_bytes();
        let (mut decrypt, mut derive) = ([0], [0]);
        let (rv, sizes) = t.get_attribute_value(
            candidate,
            [
                (CKA_KEY_TYPE, Some(&mut key_type)),
                (CKA_DECRYPT, Some(&mut decrypt)),
                (CKA_DERIVE, Some(&mut derive)),
            ],
        );
        if !matches!(rv, CKR_OK | CKR_ATTRIBUTE_TYPE_INVALID) {
            return Err(log_error_synthetic!(
                Errno::EIO,
                "Failed to get attributes of a found private key: {}",
                t.strerror(rv)
            ));
        }
        if sizes[0] == CK_UNAVAILABLE_INFORMATION {
            log_debug!("A found private key does not have CKA_KEY_TYPE, rejecting the key.");
            return Ok(true);
        }
        let can =
            |i: usize, value: [u8; 1]| sizes[i] != CK_UNAVAILABLE_INFORMATION && value[0] != 0;
        match CK_ULONG::from_ne_bytes(key_type) {
            CKK_RSA if !can(1, decrypt) => {
                log_debug!("A found private RSA key can't decrypt, rejecting the key.");
                return Ok(true);
            }
            CKK_EC if !can(2, derive) => {
                log_debug!("A found private EC key can't derive, rejecting the key.");
                return Ok(true);
            }
            _ => {}
        }
        private_keys.push(candidate);
        Ok(private_keys.len() <= 1)
    })?;
    match private_keys[..] {
        [] => Err(log_error_synthetic!(
            Errno::ENOENT,
            "Failed to find selected private key suitable for decryption or derivation on token."
        )),
        [key] => Ok(key),
        _ => Err(log_error_synthetic!(
            Errno::ENOTUNIQ,
            "Configured private key URI matches multiple keys, refusing."
        )),
    }
}

fn object_class_to_string(class: CK_OBJECT_CLASS) -> &'static str {
    match class {
        CKO_CERTIFICATE => "CKO_CERTIFICATE",
        CKO_PUBLIC_KEY => "CKO_PUBLIC_KEY",
        CKO_PRIVATE_KEY => "CKO_PRIVATE_KEY",
        CKO_SECRET_KEY => "CKO_SECRET_KEY",
        _ => "(null)",
    }
}

/// An object of this class with the same `CKA_ID` as the prototype, or the same `CKA_LABEL` if that has no ID.
pub fn pkcs11_token_find_related_object(
    t: &Token<'_>,
    prototype: CK_OBJECT_HANDLE,
    class: CK_OBJECT_CLASS,
) -> Result<CK_OBJECT_HANDLE> {
    let (rv, sizes) = t.get_attribute_value(prototype, [(CKA_ID, None), (CKA_LABEL, None)]);
    if !matches!(rv, CKR_OK | CKR_ATTRIBUTE_TYPE_INVALID) {
        return Err(log_debug_synthetic!(
            Errno::EIO,
            "Failed to retrieve length of attributes: {}",
            t.strerror(rv)
        ));
    }
    let common = [(CKA_ID, "CKA_ID"), (CKA_LABEL, "CKA_LABEL")]
        .into_iter()
        .zip(sizes)
        .find(|(_, size)| *size != CK_UNAVAILABLE_INFORMATION);
    let Some(((kind, name), size)) = common else {
        return Err(log_debug_synthetic!(
            Errno::EINVAL,
            "The prototype does not have CKA_ID or CKA_LABEL"
        ));
    };
    let mut value = t
        .read_attribute_of_size(prototype, kind, size)
        .map_err(|rv| {
            log_debug_synthetic!(Errno::EIO, "Failed to retrieve {name}: {}", t.strerror(rv))
        })?;
    let mut search_class = class;
    let attributes = [
        CK_ATTRIBUTE {
            kind: CKA_CLASS,
            pValue: (&raw mut search_class).cast(),
            ulValueLen: size_of_val(&search_class) as CK_ULONG,
        },
        CK_ATTRIBUTE {
            kind,
            pValue: value.as_mut_ptr().cast(),
            ulValueLen: value.len() as CK_ULONG,
        },
    ];
    let mut objects = Vec::new();
    t.find_objects(LOG_DEBUG, &attributes, |o| {
        objects.push(o);
        Ok(objects.len() <= 1)
    })?;
    let class = object_class_to_string(class);
    match objects[..] {
        [] => Err(log_debug_synthetic!(
            Errno::ENOENT,
            "Failed to find a related object with class {class}"
        )),
        [object] => Ok(object),
        [object, ..] => {
            log_warning!(
                "Found multiple related objects with class {class}, using the first object."
            );
            Ok(object)
        }
    }
}

fn ecc_convert_to_compressed(
    t: &Token<'_>,
    object: CK_OBJECT_HANDLE,
    uncompressed_point: &[u8],
) -> Result<Vec<u8>> {
    let size_of_params = |object| {
        let (rv, [size]) = t.get_attribute_value(object, [(CKA_EC_PARAMS, None)]);
        if !matches!(rv, CKR_OK | CKR_ATTRIBUTE_TYPE_INVALID) {
            return Err(log_error_synthetic!(
                Errno::EIO,
                "Failed to retrieve length of CKA_EC_PARAMS: {}",
                t.strerror(rv)
            ));
        }
        Ok(size)
    };
    let read_params = |object, size, kind: &str| {
        t.read_attribute_of_size(object, CKA_EC_PARAMS, size)
            .map_err(|rv| {
                log_error_synthetic!(
                    Errno::EIO,
                    "Failed to retrieve CKA_EC_PARAMS from a {kind} key: {}",
                    t.strerror(rv)
                )
            })
    };

    let size = size_of_params(object)?;
    let params = if size != CK_UNAVAILABLE_INFORMATION {
        read_params(object, size, "private")?
    } else {
        let public_key =
            pkcs11_token_find_related_object(t, object, CKO_PUBLIC_KEY).map_err(|e| {
                log_error_errno_field!(e, "Failed to find a public key for compressing a EC point")
            })?;
        let size = size_of_params(public_key)?;
        if size == CK_UNAVAILABLE_INFORMATION {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "The public key does not have CKA_EC_PARAMS"
            ));
        }
        read_params(public_key, size, "public")?
    };
    ecc_point_compress(&params, uncompressed_point)
}

/// EC keys cannot encrypt. What was saved is a public key made for this purpose, and the shared secret of the two (ECDH)
/// is what is wanted.
fn pkcs11_token_decrypt_data_ecc(
    t: &Token<'_>,
    object: CK_OBJECT_HANDLE,
    encrypted_data: &[u8],
) -> Result<Erased> {
    let m = t.module.m;
    let session_info = t
        .module
        // SAFETY: the function fills in this structure.
        .get(|m, info| unsafe { (m.C_GetSessionInfo)(t.session, info) })
        .map_err(|rv| {
            log_error_synthetic!(
                Errno::EIO,
                "Failed to get information about the PKCS#11 session: {}",
                t.strerror(rv)
            )
        })?;
    let mechanism_info: CK_MECHANISM_INFO = t
        .module
        // SAFETY: as above.
        .get(|m, info| unsafe {
            (m.C_GetMechanismInfo)(session_info.slotID, CKM_ECDH1_DERIVE, info)
        })
        .map_err(|rv| {
            log_error_synthetic!(
                Errno::EIO,
                "Failed to get information about CKM_ECDH1_DERIVE: {}",
                t.strerror(rv)
            )
        })?;

    let mut public_data = encrypted_data.to_vec();
    if mechanism_info.flags & CKF_EC_UNCOMPRESS == 0 {
        if mechanism_info.flags & CKF_EC_COMPRESS != 0 {
            log_debug!("CKM_ECDH1_DERIVE accepts compressed EC points only, trying to convert.");
            public_data = ecc_convert_to_compressed(t, object, encrypted_data)?;
        } else {
            log_debug!(
                "Both CKF_EC_UNCOMPRESS and CKF_EC_COMPRESS are false for CKM_ECDH1_DERIVE, ignoring."
            );
        }
    }

    let (mut yes, mut no) = (1u8, 0u8);
    let (mut class, mut key_type) = (CKO_SECRET_KEY, CKK_GENERIC_SECRET);
    let attribute = |kind, value: *mut c_void, size: usize| CK_ATTRIBUTE {
        kind,
        pValue: value,
        ulValueLen: size as CK_ULONG,
    };
    let mut template = [
        attribute(CKA_TOKEN, (&raw mut no).cast(), 1),
        attribute(CKA_CLASS, (&raw mut class).cast(), size_of_val(&class)),
        attribute(
            CKA_KEY_TYPE,
            (&raw mut key_type).cast(),
            size_of_val(&key_type),
        ),
        attribute(CKA_SENSITIVE, (&raw mut no).cast(), 1),
        attribute(CKA_EXTRACTABLE, (&raw mut yes).cast(), 1),
    ];
    let mut params = CK_ECDH1_DERIVE_PARAMS {
        kdf: CKD_NULL,
        ulSharedDataLen: 0,
        pSharedData: null_mut(),
        ulPublicDataLen: public_data.len() as CK_ULONG,
        pPublicData: public_data.as_mut_ptr(),
    };
    let mut mechanism = CK_MECHANISM {
        mechanism: CKM_ECDH1_DERIVE,
        pParameter: (&raw mut params).cast(),
        ulParameterLen: size_of_val(&params) as CK_ULONG,
    };
    let mut shared_secret = 0;
    // SAFETY: the mechanism, the template and what they point to are valid during the call.
    let rv = unsafe {
        (m.C_DeriveKey)(
            t.session,
            &raw mut mechanism,
            object,
            template.as_mut_ptr(),
            template.len() as CK_ULONG,
            &raw mut shared_secret,
        )
    };
    if rv != CKR_OK {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Failed to derive a shared secret: {}",
            t.strerror(rv)
        ));
    }

    let secret = t.read_attribute(shared_secret, CKA_VALUE).map(Erased::from);
    // SAFETY: the object is ours.
    let rv = unsafe { (m.C_DestroyObject)(t.session, shared_secret) };
    if rv != CKR_OK {
        log_warning!(
            "Failed to destroy a shared secret, ignoring: {}",
            t.strerror(rv)
        );
    }
    let secret = secret.map_err(|(size, rv)| {
        log_error_synthetic!(
            Errno::EIO,
            "Failed to retrieve {}: {}",
            if size {
                "shared secret length"
            } else {
                "a shared secret"
            },
            t.strerror(rv)
        )
    })?;
    log_info!("Successfully derived key with security token.");
    Ok(secret)
}

/// Calls the function with the mechanism for this padding. The label of OAEP is empty.
fn with_rsa_mechanism<T>(padding: Pkcs11RsaPadding, f: impl FnOnce(*mut CK_MECHANISM) -> T) -> T {
    let (hash_alg, mgf) = match padding {
        Pkcs11RsaPadding::OaepSha256 => (CKM_SHA256, CKG_MGF1_SHA256),
        _ => (CKM_SHA_1, CKG_MGF1_SHA1),
    };
    let mut params = CK_RSA_PKCS_OAEP_PARAMS {
        hashAlg: hash_alg,
        mgf,
        source: CKZ_DATA_SPECIFIED,
        pSourceData: null_mut(),
        ulSourceDataLen: 0,
    };
    let mut mechanism = if padding == Pkcs11RsaPadding::Pkcs1V15 {
        CK_MECHANISM {
            mechanism: CKM_RSA_PKCS,
            pParameter: null_mut(),
            ulParameterLen: 0,
        }
    } else {
        CK_MECHANISM {
            mechanism: CKM_RSA_PKCS_OAEP,
            pParameter: (&raw mut params).cast(),
            ulParameterLen: size_of_val(&params) as CK_ULONG,
        }
    };
    f(&raw mut mechanism)
}

fn pkcs11_token_decrypt_data_rsa(
    t: &Token<'_>,
    object: CK_OBJECT_HANDLE,
    encrypted_data: &[u8],
    rsa_padding: Pkcs11RsaPadding,
) -> Result<Erased> {
    let m = t.module.m;
    // SAFETY: the mechanism is valid during the call.
    let rv = with_rsa_mechanism(rsa_padding, |mechanism| unsafe {
        (m.C_DecryptInit)(t.session, mechanism, object)
    });
    if rv != CKR_OK {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Failed to initialize decryption on security token: {}",
            t.strerror(rv)
        ));
    }

    let mut size = encrypted_data.len() as CK_ULONG;
    let mut decrypt = || {
        let mut buffer = Erased::from(vec![0; size as usize]);
        // SAFETY: both sizes are those of the buffers, and the data is only read.
        let rv = unsafe {
            (m.C_Decrypt)(
                t.session,
                encrypted_data.as_ptr().cast_mut(),
                encrypted_data.len() as CK_ULONG,
                buffer.as_mut_ptr(),
                &raw mut size,
            )
        };
        (rv, buffer, size as usize)
    };
    let mut r = decrypt();
    if r.0 == CKR_BUFFER_TOO_SMALL {
        r = decrypt();
    }
    let (rv, buffer, size) = r;
    if rv != CKR_OK {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Failed to decrypt key on security token: {}",
            t.strerror(rv)
        ));
    }
    log_info!("Successfully decrypted key with security token ({rsa_padding} padding).");
    Ok(Erased::from(buffer[..size].to_vec()))
}

/// The padding is only of interest for RSA keys.
///
/// # Panics
/// If there is no data.
#[expect(
    clippy::panic_in_result_fn,
    reason = "an assertion that upstream has too"
)]
pub fn pkcs11_token_decrypt_data(
    t: &Token<'_>,
    object: CK_OBJECT_HANDLE,
    encrypted_data: &[u8],
    rsa_padding: Pkcs11RsaPadding,
) -> Result<Erased> {
    assert!(!encrypted_data.is_empty(), "there is something to decrypt");
    let key_type = t
        .key_type(object)
        .map_err(|_code| log_error_synthetic!(Errno::EIO, "Failed to retrieve private key type"))?;
    match key_type {
        CKK_RSA => pkcs11_token_decrypt_data_rsa(t, object, encrypted_data, rsa_padding),
        CKK_EC => pkcs11_token_decrypt_data_ecc(t, object, encrypted_data),
        _ => Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Unsupported private key type: {key_type}"
        )),
    }
}

/// Mixes some random data of the token into the kernel's pool, so that keys generated now are at least as good as those of
/// either. No entropy is credited, since nobody knows how good the token's data is.
pub fn pkcs11_token_acquire_rng(t: &Token<'_>) -> Result {
    let mut buffer = vec![0; random_pool_size()];
    // SAFETY: the size is that of the buffer.
    let rv = unsafe {
        (t.module.m.C_GenerateRandom)(t.session, buffer.as_mut_ptr(), buffer.len() as CK_ULONG)
    };
    if rv != CKR_OK {
        return Err(log_debug_synthetic!(
            Errno::EOPNOTSUPP,
            "Failed to generate RNG data on security token: {}",
            t.strerror(rv)
        ));
    }
    random_write_entropy(None, &buffer, false).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to write PKCS#11 acquired random data to /dev/urandom"
        )
    })?;
    log_debug!(
        "Successfully written {} bytes random data acquired via PKCS#11 to kernel random pool.",
        buffer.len()
    );
    Ok(())
}

type Callback<'c, T> = dyn FnMut(&Token<'_>) -> Result<T> + 'c;

fn token_process<T>(
    module: Module<'_>,
    slot_id: CK_SLOT_ID,
    slot_info: CK_SLOT_INFO,
    token_info: CK_TOKEN_INFO,
    search_uri: Option<&Uri>,
    callback: &mut Callback<'_, T>,
) -> Result<T> {
    let session = module
        // SAFETY: nobody wants to be notified, so there is no function and no argument for it.
        .get(|m, session| unsafe {
            (m.C_OpenSession)(slot_id, CKF_SERIAL_SESSION, null_mut(), null(), session)
        })
        .map_err(|rv| {
            log_error_synthetic!(
                Errno::EIO,
                "Failed to create session for security token '{}': {}",
                pkcs11_token_label(&token_info),
                module.strerror(rv)
            )
        })?;
    let r = callback(&Token {
        module,
        session,
        slot_id,
        slot_info,
        token_info,
        uri: search_uri,
    });
    // SAFETY: the session is ours.
    let rv = unsafe { (module.m.C_CloseSession)(session) };
    if rv != CKR_OK {
        log_warning!(
            "Failed to close session on PKCS#11 token, ignoring: {}",
            module.strerror(rv)
        );
    }
    r
}

/// `EAGAIN` for everything that is about this slot only, so that others are tried.
fn slot_process<T>(
    module: Module<'_>,
    slot_id: CK_SLOT_ID,
    search_uri: Option<&Uri>,
    callback: &mut Callback<'_, T>,
) -> Result<T> {
    let slot_info: CK_SLOT_INFO = module
        // SAFETY: the function fills in this structure.
        .get(|m, info| unsafe { (m.C_GetSlotInfo)(slot_id, info) })
        .map_err(|rv| {
            log_warning!(
                "Failed to acquire slot info for slot {slot_id}, ignoring slot: {}",
                module.strerror(rv)
            );
            Errno::EAGAIN
        })?;
    if log_get_max_level() >= LOG_DEBUG {
        let slot_uri = Uri::from_slot_info(module.lib, &slot_info)?
            .format()
            .map_err(|e| {
                log_warning!("Failed to format slot URI, ignoring slot: {e}");
                Errno::EAGAIN
            })?;
        log_debug!("Found slot with URI {slot_uri}");
    }
    let token_info = match module.token_info(slot_id) {
        Ok(info) => info,
        Err(CKR_TOKEN_NOT_PRESENT) => {
            log_debug!("Token not present in slot, ignoring.");
            return Err(Errno::EAGAIN);
        }
        Err(rv) => {
            log_warning!(
                "Failed to acquire token info for slot {slot_id}, ignoring slot: {}",
                module.strerror(rv)
            );
            return Err(Errno::EAGAIN);
        }
    };
    let token_uri = Uri::from_token_info(module.lib, &token_info)?
        .format()
        .map_err(|e| {
            log_warning!("Failed to format slot URI: {e}");
            Errno::EAGAIN
        })?;
    if search_uri.is_some_and(|u| !u.matches_token(&token_info)) {
        log_debug!("Found non-matching token with URI {token_uri}.");
        return Err(Errno::EAGAIN);
    }
    log_debug!("Found matching token with URI {token_uri}.");
    token_process(module, slot_id, slot_info, token_info, search_uri, callback)
}

/// `EAGAIN` for most errors, since one faulty module is no reason not to try the others.
fn module_process<T>(
    module: Module<'_>,
    name: &str,
    search_uri: Option<&Uri>,
    callback: &mut Callback<'_, T>,
) -> Result<T> {
    log_debug!("Trying PKCS#11 module {name}.");
    let info: CK_INFO = module
        // SAFETY: the function fills in this structure.
        .get(|m, info| unsafe { (m.C_GetInfo)(info) })
        .map_err(|rv| {
            log_warning!(
                "Failed to get info on PKCS#11 module, ignoring module: {}",
                module.strerror(rv)
            );
            Errno::EAGAIN
        })?;
    let module_uri = Uri::from_module_info(module.lib, &info)?
        .format()
        .map_err(|e| {
            log_warning!("Failed to format module URI, ignoring module: {e}");
            Errno::EAGAIN
        })?;
    log_debug!("Found module with URI {module_uri}");

    let slots = module.slot_list().map_err(|rv| {
        log_warning!(
            "Failed to get slot list, ignoring module: {}",
            module.strerror(rv)
        );
        Errno::EAGAIN
    })?;
    if slots.is_empty() {
        log_debug!("This module has no slots? Ignoring module.");
        return Err(Errno::EAGAIN);
    }
    for slot in slots {
        match slot_process(module, slot, search_uri, callback) {
            Err(Errno::EAGAIN) => {}
            r => return r,
        }
    }
    Err(Errno::EAGAIN)
}

struct Modules {
    lib: &'static P11Kit,
    modules: *mut *mut CK_FUNCTION_LIST,
}

impl Drop for Modules {
    fn drop(&mut self) {
        // SAFETY: the modules are ours, and nobody uses them anymore.
        unsafe { (self.lib.p11_kit_modules_finalize_and_release)(self.modules) }
    }
}

/// Calls the function for each token that matches the URI, or for all of them, until it returns something other than
/// `EAGAIN`. That is also what is returned if there is no such token, and the only error that is not logged.
pub fn pkcs11_find_token<T>(
    pkcs11_uri: Option<&str>,
    mut callback: impl FnMut(&Token<'_>) -> Result<T>,
) -> Result<T> {
    let lib = dlopen_p11kit(LOG_DEBUG)?;
    let search_uri = pkcs11_uri
        .map(|uri| {
            Uri::from_string(uri)
                .map_err(|e| log_error_errno!(e, "Failed to parse PKCS#11 URI '{uri}'"))
        })
        .transpose()?;
    // SAFETY: the function takes no pointers.
    let modules = unsafe { (lib.p11_kit_modules_load_and_initialize)(0) };
    if modules.is_null() {
        return Err(log_error_synthetic!(
            Errno::EIO,
            "Failed to initialize pkcs11 modules"
        ));
    }
    let modules = Modules { lib, modules };
    for i in 0.. {
        // SAFETY: the array ends with NULL, which is where the loop ends.
        let p = unsafe { modules.modules.add(i) };
        // SAFETY: as above.
        let p = unsafe { p.read() };
        // SAFETY: the modules are valid until the array is released.
        let Some(m) = (unsafe { p.as_ref() }) else {
            break;
        };
        // SAFETY: as above.
        let name = unsafe { (lib.p11_kit_module_get_name)(p) };
        // SAFETY: the name is NULL or ours to free.
        let name = unsafe { take_text(name) };
        let name = name.ok_or(Errno::ENOMEM)?;
        match module_process(Module { lib, m }, &name, search_uri.as_ref(), &mut callback) {
            Err(Errno::EAGAIN) => {}
            r => return r,
        }
    }
    Err(Errno::EAGAIN)
}

/// Whether the token agrees to decrypt with this kind of OAEP.
fn pkcs11_token_try_oaep_mechanism(
    t: &Token<'_>,
    private_key: CK_OBJECT_HANDLE,
    padding: Pkcs11RsaPadding,
) -> bool {
    let m = t.module.m;
    // SAFETY: the mechanism is valid during the call.
    let rv = with_rsa_mechanism(padding, |mechanism| unsafe {
        (m.C_DecryptInit)(t.session, mechanism, private_key)
    });
    if rv != CKR_OK {
        return false;
    }
    // The operation has to end again. Every error but "buffer too small" does that, so this data is too short on purpose.
    let (mut input, mut output, mut size) = ([0u8; 1], [0u8; 1], 1);
    // SAFETY: the sizes are those of the buffers.
    unsafe {
        (m.C_Decrypt)(
            t.session,
            input.as_mut_ptr(),
            1,
            output.as_mut_ptr(),
            &raw mut size,
        )
    };
    true
}

fn pkcs11_token_probe_rsa_oaep_padding(
    t: &Token<'_>,
    private_key: CK_OBJECT_HANDLE,
) -> Result<Pkcs11RsaPadding> {
    let key_type = t.key_type(private_key).map_err(|rv| {
        log_debug_synthetic!(
            Errno::EIO,
            "Failed to retrieve private key type: {}",
            t.strerror(rv)
        )
    })?;
    if key_type != CKK_RSA {
        return Err(log_debug_synthetic!(
            Errno::EOPNOTSUPP,
            "Located private key is not RSA, skipping OAEP padding probe."
        ));
    }
    for (padding, name) in [
        (Pkcs11RsaPadding::OaepSha256, "OAEP-SHA256"),
        (Pkcs11RsaPadding::OaepSha1, "OAEP-SHA1"),
    ] {
        if pkcs11_token_try_oaep_mechanism(t, private_key, padding) {
            log_debug!("Token accepts {name} for decryption.");
            return Ok(padding);
        }
    }
    Err(log_debug_synthetic!(
        Errno::EOPNOTSUPP,
        "Token rejected both OAEP-SHA256 and OAEP-SHA1."
    ))
}

/// What a key is enrolled with.
#[derive(Debug)]
pub struct AcquiredPublicKey {
    pub pkey: Pkey,
    /// `None` for keys other than RSA
    pub rsa_padding: Option<Pkcs11RsaPadding>,
    pub pin_used: Option<Erased>,
}

fn pkcs11_acquire_public_key_callback(
    t: &Token<'_>,
    ask: &AskPin<'_>,
) -> Result<AcquiredPublicKey> {
    let pin_used = pkcs11_token_login(t, ask)?;

    let attributes = t.uri.map(Uri::attributes).unwrap_or_default();
    for a in attributes {
        match a.kind {
            CKA_CLASS if !matches!(attribute_ulong(a), Some(CKO_PUBLIC_KEY | CKO_CERTIFICATE)) => {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Selected PKCS#11 object is not a public key or certificate, refusing."
                ));
            }
            CKA_CERTIFICATE_TYPE if attribute_ulong(a) != Some(CKC_X_509) => {
                return Err(log_error_synthetic!(
                    Errno::EOPNOTSUPP,
                    "Selected PKCS#11 object is not an X.509 certificate, refusing."
                ));
            }
            _ => {}
        }
    }

    let (mut public_keys, mut certificates) = (Vec::new(), Vec::new());
    t.find_objects(LOG_ERR, attributes, |candidate| {
        let mut class = CK_ULONG::default().to_ne_bytes();
        let mut kind = CK_ULONG::default().to_ne_bytes();
        let (rv, sizes) = t.get_attribute_value(
            candidate,
            [
                (CKA_CLASS, Some(&mut class)),
                (CKA_CERTIFICATE_TYPE, Some(&mut kind)),
            ],
        );
        if !matches!(rv, CKR_OK | CKR_ATTRIBUTE_TYPE_INVALID) {
            return Err(log_error_synthetic!(
                Errno::EIO,
                "Failed to get attributes of a selected candidate: {}",
                t.strerror(rv)
            ));
        }
        if sizes[0] == CK_UNAVAILABLE_INFORMATION {
            log_debug!("Failed to get CKA_CLASS of a selected candidate");
            return Ok(true);
        }
        match CK_ULONG::from_ne_bytes(class) {
            CKO_PUBLIC_KEY => public_keys.push(candidate),
            CKO_CERTIFICATE if sizes[1] == CK_UNAVAILABLE_INFORMATION => {
                log_debug!("Failed to get CKA_CERTIFICATE_TYPE of a selected candidate");
            }
            CKO_CERTIFICATE if CK_ULONG::from_ne_bytes(kind) == CKC_X_509 => {
                certificates.push(candidate);
            }
            _ => {}
        }
        Ok(public_keys.len() <= 1 && certificates.len() <= 1)
    })?;
    if public_keys.is_empty() && certificates.is_empty() {
        return Err(log_error_synthetic!(
            Errno::ENOENT,
            "Failed to find selected public key or X.509 certificate."
        ));
    }
    for (objects, what) in [
        (&public_keys, "public keys"),
        (&certificates, "certificates"),
    ] {
        if objects.len() > 1 {
            return Err(log_error_synthetic!(
                Errno::ENOTUNIQ,
                "Provided URI matches multiple {what}, refusing."
            ));
        }
    }

    let from_key = public_keys
        .first()
        .map(|k| pkcs11_token_read_public_key(t, *k));
    let pkey = match (from_key, certificates.first()) {
        (Some(Ok(pkey)), _) => pkey,
        (_, Some(certificate)) => {
            let certificate = pkcs11_token_read_x509_certificate(t, *certificate).map_err(|e| {
                log_error_errno_field!(e, "Failed to read a found X.509 certificate.")
            })?;
            x509_get_pubkey(&certificate).map_err(|e| {
                log_error_synthetic!(e, "Failed to extract public key from X.509 certificate.")
            })?
        }
        (e, None) => {
            let e = e.and_then(Result::err).unwrap_or(Errno::ENOENT);
            return Err(log_error_errno_field!(
                e,
                "Failed to read a found public key."
            ));
        }
    };

    // A random key is about to be generated for this one.
    let _ = pkcs11_token_acquire_rng(t);

    let mut rsa_padding = None;
    if pkey.base_id() == EVP_PKEY_RSA {
        // All known tokens have OAEP with SHA-1. For SHA-256 the private key has to be asked, which may not be found.
        let mut padding = Pkcs11RsaPadding::OaepSha1;
        let prototype = public_keys.first().or(certificates.first());
        match prototype
            .ok_or(Errno::ENOENT)
            .and_then(|p| pkcs11_token_find_related_object(t, *p, CKO_PRIVATE_KEY))
        {
            Ok(private_key) => match pkcs11_token_probe_rsa_oaep_padding(t, private_key) {
                Ok(p) => padding = p,
                Err(e) => {
                    log_info_errno_field!(
                        e,
                        "Token rejected both OAEP-SHA256 and OAEP-SHA1, defaulting RSA enrollment to OAEP-SHA1."
                    );
                }
            },
            Err(_) => log_info!(
                "No matching PKCS#11 private key found, OAEP padding probe skipped, defaulting RSA enrollment to OAEP-SHA1."
            ),
        }
        rsa_padding = Some(padding);
    }
    Ok(AcquiredPublicKey {
        pkey,
        rsa_padding,
        pin_used,
    })
}

/// The public key of a token, or of a certificate on it, to encrypt a key with.
pub fn pkcs11_acquire_public_key(
    uri: &str,
    askpw_friendly_name: &str,
    askpw_icon: &str,
    askpw_credential: &str,
    askpw_flags: AskPasswordFlags,
) -> Result<AcquiredPublicKey> {
    let ask = AskPin {
        friendly_name: askpw_friendly_name,
        icon: Some(askpw_icon),
        keyring: Some("pkcs11-pin"),
        credential: Some(askpw_credential),
        until: USEC_INFINITY,
        flags: askpw_flags,
    };
    pkcs11_find_token(Some(uri), |t| pkcs11_acquire_public_key_callback(t, &ask)).map_err(|e| {
        match e {
            Errno::EAGAIN => log_error_synthetic!(
                Errno::ENXIO,
                "Specified PKCS#11 token with URI '{uri}' not found."
            ),
            e => e,
        }
    })
}

pub fn pkcs11_list_tokens() -> Result {
    let mut table = Table::new(&["uri", "label", "manufacturer", "model"]);
    let r: Result = pkcs11_find_token(None, |t| {
        // Software tokens are left out: that is typically the store of the system's certificates. Whoever wants one can name
        // it.
        let wanted = CKF_HW_SLOT | CKF_TOKEN_PRESENT;
        if t.slot_info.flags & wanted != wanted {
            return Err(Errno::EAGAIN);
        }
        let uri = Uri::from_token_info(t.module.lib, &t.token_info)?
            .format()
            .map_err(|e| {
                log_warning!("Failed to format slot URI: {e}");
                Errno::EAGAIN
            })?;
        table.add_many([
            Cell::string(uri),
            Cell::string(pkcs11_token_label(&t.token_info)),
            Cell::string(pkcs11_token_manufacturer_id(&t.token_info)),
            Cell::string(pkcs11_token_model(&t.token_info)),
        ]);
        Err(Errno::EAGAIN)
    });
    match r {
        Err(Errno::EAGAIN) => {}
        r => return r,
    }
    if table.is_empty() {
        log_info!("No suitable PKCS#11 tokens found.");
        return Ok(());
    }
    table.print_or_warn()
}

/// The URI of the only hardware token there is.
pub fn pkcs11_find_token_auto() -> Result<String> {
    pkcs11_find_token(None, |t| {
        // Upstream compares flags of the slot with those of the token as well, and takes the first one that passes.
        let wanted = CKF_HW_SLOT | CKF_TOKEN_PRESENT;
        if t.token_info.flags & wanted != wanted {
            return Err(Errno::EAGAIN);
        }
        Uri::from_token_info(t.module.lib, &t.token_info)?
            .format()
            .map_err(|e| {
                log_warning!("Failed to format slot URI: {e}");
                Errno::EAGAIN
            })
    })
    .map_err(|e| match e {
        Errno::EAGAIN => {
            log_error_synthetic!(Errno::ENODEV, "No suitable PKCS#11 tokens found.")
        }
        e => e,
    })
}

/// What decrypts the key of a volume.
#[derive(Clone, Copy, Debug)]
pub struct Pkcs11CryptDevice<'a> {
    pub friendly_name: &'a str,
    pub until: Usec,
    pub encrypted_key: &'a [u8],
    pub askpw_credential: Option<&'a str>,
    pub askpw_flags: AskPasswordFlags,
    pub rsa_padding: Pkcs11RsaPadding,
}

/// For `pkcs11_find_token()`.
pub fn pkcs11_crypt_device_callback(t: &Token<'_>, data: &Pkcs11CryptDevice<'_>) -> Result<Erased> {
    pkcs11_token_login(
        t,
        &AskPin {
            friendly_name: data.friendly_name,
            icon: Some("drive-harddisk"),
            keyring: Some("pkcs11-pin"),
            credential: data.askpw_credential,
            until: data.until,
            flags: data.askpw_flags,
        },
    )?;
    // This is early boot most of the time, where entropy is scarce.
    let _ = pkcs11_token_acquire_rng(t);
    let object = pkcs11_token_find_private_key(t)?;
    pkcs11_token_decrypt_data(t, object, data.encrypted_key, data.rsa_padding)
}

/// What systemd-cryptsetup passes to the token plugin through libcryptsetup, so its layout is that of upstream's.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
#[allow(non_camel_case_types)]
pub struct systemd_pkcs11_plugin_params {
    pub friendly_name: *const c_char,
    pub until: Usec,
    pub askpw_credential: *const c_char,
    pub askpw_flags: c_int,
}

#[cfg(test)]
#[path = "tests/pkcs11_util.rs"]
mod tests;
