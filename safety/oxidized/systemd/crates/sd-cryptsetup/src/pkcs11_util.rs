//! `src/shared/pkcs11-util.c`: PKCS#11 tokens. The modules that know them are found and called by `sd-pkcs11`.
//!
//! [`pkcs11_find_token()`] calls a function with a [`Token`] for every one that a URI matches. That stands for the module,
//! session, slot and URI that upstream passes separately.

use std::ffi::{c_char, c_int};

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
use sd_pkcs11::{
    Attribute, Directories, FindError, For, Mechanism, Module, Modules, Session, Uri, Wanted,
    capi::*,
};
use sd_shared::crypto_util::{
    EVP_PKEY_RSA, Pkey, X509, dlopen_libcrypto, ecc_pkey_from_params_point, ecc_point_compress,
    openssl_pubkey_from_der, rsa_pkey_from_n_e, x509_from_der, x509_get_pubkey,
    x509_get_subject_oneline,
};
use sd_shared::format_table::{Cell, Table};
use sd_shared::{log_error_synthetic, log_full_synthetic};

use crate::log_debug_synthetic;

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

/// `uri_from_string()`
pub fn uri_from_string(s: &str) -> Result<Uri> {
    Uri::parse(s, For::ANY).map_err(|e| {
        log_debug!("Failed to parse PKCS#11 URI '{s}': {e}");
        Errno::EINVAL
    })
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

/// A token with a session.
pub struct Token<'a> {
    session: Session<'a>,
    pub slot_id: CK_SLOT_ID,
    pub slot_info: CK_SLOT_INFO,
    pub token_info: CK_TOKEN_INFO,
    uri: Option<&'a Uri>,
}

/// What a module returned
type Answer<T = ()> = sd_pkcs11::Result<T>;

impl Token<'_> {
    /// `C_Login()` of the user, without a PIN through the protected authentication path.
    pub fn login(&self, pin: Option<&[u8]>) -> Answer {
        self.session.login(pin)
    }

    /// `token_info` as it is now, which matters after an attempt to log in.
    pub fn updated_token_info(&self) -> Answer<CK_TOKEN_INFO> {
        self.session.module().token_info(self.slot_id)
    }

    fn get_attribute_value<const N: usize>(
        &self,
        object: CK_OBJECT_HANDLE,
        wanted: [Wanted<'_>; N],
    ) -> (Answer, [CK_ULONG; N]) {
        self.session.attribute_values(object, wanted)
    }

    /// One attribute, whose size is not known. The error comes with whether it was the size that could not be read.
    fn read_attribute(
        &self,
        object: CK_OBJECT_HANDLE,
        kind: CK_ULONG,
    ) -> std::result::Result<Erased, (bool, sd_pkcs11::Error)> {
        let (r, [size]) = self.get_attribute_value(object, [(kind, None)]);
        r.map_err(|e| (true, e))?;
        self.session
            .attribute(object, kind, size)
            .map_err(|e| (false, e))
    }

    fn key_type(&self, object: CK_OBJECT_HANDLE) -> Answer<CK_ULONG> {
        let mut value = CK_ULONG::default().to_ne_bytes();
        let (r, [size]) = self.get_attribute_value(object, [(CKA_KEY_TYPE, Some(&mut value))]);
        r?;
        if size != size_of::<CK_ULONG>() as CK_ULONG {
            return Err(sd_pkcs11::Error(CKR_GENERAL_ERROR));
        }
        Ok(CK_ULONG::from_ne_bytes(value))
    }

    /// Ends when the function returns false.
    fn find_objects(
        &self,
        log_level: i32,
        attributes: &[Attribute],
        f: impl FnMut(CK_OBJECT_HANDLE) -> Result<bool>,
    ) -> Result {
        self.session.find(attributes, f).map_err(|e| {
            let (what, e) = match e {
                FindError::Init(e) => ("Failed to initialize object find call", e),
                FindError::Next(e) => ("Failed to find objects", e),
                FindError::Final(e) => ("Failed to finalize object find call", e),
                FindError::Other(logged) => return logged,
            };
            log_full_synthetic!(log_level, Errno::EIO, "{what}: {e}")
        })
    }
}

/// Without a PIN, or with that. `ENOANO`: one is needed. `ENOLCK`: it is the wrong one. `EPERM`: it is locked.
pub fn pkcs11_token_login_by_pin(
    t: &Token<'_>,
    token_info: &CK_TOKEN_INFO,
    token_label: &str,
    pin: Option<&[u8]>,
) -> Result {
    let failed = |e| {
        log_error_synthetic!(
            Errno::EIO,
            "Failed to log into security token '{token_label}': {e}"
        )
    };

    if token_info.flags & CKF_PROTECTED_AUTHENTICATION_PATH != 0 {
        t.login(None).map_err(failed)?;
        log_info!(
            "Successfully logged into security token '{token_label}' via protected authentication path."
        );
        return Ok(());
    }
    if token_info.flags & CKF_LOGIN_REQUIRED == 0 {
        log_info!("No login into security token '{token_label}' required.");
        return Ok(());
    }
    let pin = pin.ok_or(Errno::ENOANO)?;
    match t.login(Some(pin)) {
        Ok(()) => {
            log_info!("Successfully logged into security token '{token_label}'.");
            Ok(())
        }
        Err(sd_pkcs11::Error(CKR_PIN_LOCKED)) => Err(log_error_synthetic!(
            Errno::EPERM,
            "PIN has been locked, please reset PIN of security token '{token_label}'."
        )),
        Err(sd_pkcs11::Error(CKR_PIN_INCORRECT | CKR_PIN_LEN_RANGE)) => {
            sd_basic::log_notice!("PIN for token '{token_label}' is incorrect, please try again.");
            Err(Errno::ENOLCK)
        }
        Err(e) => Err(failed(e)),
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
    let token_uri_string = Uri::from(&token_info).to_string();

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
    t.updated_token_info().map_err(|e| {
        let message = format!(
            "Failed to acquire updated security token information for slot {}: {e}",
            t.slot_id
        );
        (Errno::EIO, message)
    })
}

fn read_public_key_info(t: &Token<'_>, object: CK_OBJECT_HANDLE) -> Result<Pkey> {
    let der = t
        .read_attribute(object, CKA_PUBLIC_KEY_INFO)
        .map_err(|(size, e)| {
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
) -> Result<[Erased; 2]> {
    let (r, sizes) = t.get_attribute_value(object, parts.map(|(p, _)| (p, None)));
    r.map_err(|e| {
        log_debug_synthetic!(
            Errno::EIO,
            "Failed to get size of attributes of {kind} public key: {e}"
        )
    })?;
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
        t.session
            .attribute(object, parts[i].0, sizes[i])
            .map_err(|e| {
                log_debug_synthetic!(
                    Errno::EIO,
                    "Failed to get attributes of {kind} public key: {e}"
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
    let key_type = t.key_type(object).map_err(|e| {
        log_debug_synthetic!(
            Errno::EIO,
            "Failed to get CKA_KEY_TYPE of a public key: {e}"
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
    let der = t.read_attribute(object, CKA_VALUE).map_err(|(size, e)| {
        log_debug_synthetic!(
            Errno::EIO,
            "Failed to read X.509 certificate {} off token: {e}",
            if size { "size" } else { "data" }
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

/// It is no error if the object does not have all attributes that were asked for.
fn if_available(r: Answer) -> Answer {
    match r {
        Err(sd_pkcs11::Error(CKR_ATTRIBUTE_TYPE_INVALID)) => Ok(()),
        r => r,
    }
}

/// The private key that the URI names. It may name the token only, if there is one suitable key on that.
pub fn pkcs11_token_find_private_key(t: &Token<'_>) -> Result<CK_OBJECT_HANDLE> {
    let mut attributes = t.uri.map(Uri::attributes).unwrap_or_default().to_vec();
    let mut found_class = false;
    for a in attributes.iter().filter(|a| a.kind == CKA_CLASS) {
        match a.as_ulong() {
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
        attributes.push(Attribute::ulong(CKA_CLASS, CKO_PRIVATE_KEY));
    }

    let mut private_keys = Vec::new();
    t.find_objects(LOG_ERR, &attributes, |candidate| {
        let mut key_type = CK_ULONG::default().to_ne_bytes();
        let (mut decrypt, mut derive) = ([0], [0]);
        let (r, sizes) = t.get_attribute_value(
            candidate,
            [
                (CKA_KEY_TYPE, Some(&mut key_type)),
                (CKA_DECRYPT, Some(&mut decrypt)),
                (CKA_DERIVE, Some(&mut derive)),
            ],
        );
        if_available(r).map_err(|e| {
            log_error_synthetic!(
                Errno::EIO,
                "Failed to get attributes of a found private key: {e}"
            )
        })?;
        if sizes[0] != size_of_val(&key_type) as CK_ULONG {
            log_debug!("A found private key does not have CKA_KEY_TYPE, rejecting the key.");
            return Ok(true);
        }
        let can = |i: usize, value: [u8; 1]| sizes[i] == 1 && value[0] != 0;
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
    let (r, sizes) = t.get_attribute_value(prototype, [(CKA_ID, None), (CKA_LABEL, None)]);
    if_available(r).map_err(|e| {
        log_debug_synthetic!(Errno::EIO, "Failed to retrieve length of attributes: {e}")
    })?;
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
    let value = t
        .session
        .attribute(prototype, kind, size)
        .map_err(|e| log_debug_synthetic!(Errno::EIO, "Failed to retrieve {name}: {e}"))?;
    let attributes = [
        Attribute::ulong(CKA_CLASS, class),
        Attribute::new(kind, &value),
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
        let (r, [size]) = t.get_attribute_value(object, [(CKA_EC_PARAMS, None)]);
        if_available(r).map(|()| size).map_err(|e| {
            log_error_synthetic!(
                Errno::EIO,
                "Failed to retrieve length of CKA_EC_PARAMS: {e}"
            )
        })
    };
    let read_params = |object, size, kind: &str| {
        t.session
            .attribute(object, CKA_EC_PARAMS, size)
            .map_err(|e| {
                log_error_synthetic!(
                    Errno::EIO,
                    "Failed to retrieve CKA_EC_PARAMS from a {kind} key: {e}"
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
    let session_info = t.session.info().map_err(|e| {
        log_error_synthetic!(
            Errno::EIO,
            "Failed to get information about the PKCS#11 session: {e}"
        )
    })?;
    let mechanism_info = t
        .session
        .module()
        .mechanism_info(session_info.slotID, CKM_ECDH1_DERIVE)
        .map_err(|e| {
            log_error_synthetic!(
                Errno::EIO,
                "Failed to get information about CKM_ECDH1_DERIVE: {e}"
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

    let template = [
        Attribute::new(CKA_TOKEN, &[0]),
        Attribute::ulong(CKA_CLASS, CKO_SECRET_KEY),
        Attribute::ulong(CKA_KEY_TYPE, CKK_GENERIC_SECRET),
        Attribute::new(CKA_SENSITIVE, &[0]),
        Attribute::new(CKA_EXTRACTABLE, &[1]),
    ];
    let mechanism = Mechanism::Ecdh1Derive {
        public_data: &public_data,
    };
    let shared_secret = t
        .session
        .derive_key(&mechanism, object, &template)
        .map_err(|e| log_error_synthetic!(Errno::EIO, "Failed to derive a shared secret: {e}"))?;

    let secret = t.read_attribute(shared_secret, CKA_VALUE);
    if let Err(e) = t.session.destroy_object(shared_secret) {
        log_warning!("Failed to destroy a shared secret, ignoring: {e}");
    }
    let secret = secret.map_err(|(size, e)| {
        log_error_synthetic!(
            Errno::EIO,
            "Failed to retrieve {}: {e}",
            if size {
                "shared secret length"
            } else {
                "a shared secret"
            }
        )
    })?;
    log_info!("Successfully derived key with security token.");
    Ok(secret)
}

fn rsa_mechanism(padding: Pkcs11RsaPadding) -> Mechanism<'static> {
    let (hash, mgf) = match padding {
        Pkcs11RsaPadding::Pkcs1V15 => return Mechanism::RsaPkcs,
        Pkcs11RsaPadding::OaepSha1 => (CKM_SHA_1, CKG_MGF1_SHA1),
        Pkcs11RsaPadding::OaepSha256 => (CKM_SHA256, CKG_MGF1_SHA256),
    };
    Mechanism::RsaPkcsOaep { hash, mgf }
}

fn pkcs11_token_decrypt_data_rsa(
    t: &Token<'_>,
    object: CK_OBJECT_HANDLE,
    encrypted_data: &[u8],
    rsa_padding: Pkcs11RsaPadding,
) -> Result<Erased> {
    t.session
        .decrypt_init(&rsa_mechanism(rsa_padding), object)
        .map_err(|e| {
            log_error_synthetic!(
                Errno::EIO,
                "Failed to initialize decryption on security token: {e}"
            )
        })?;
    let decrypted = t.session.decrypt(encrypted_data).map_err(|e| {
        log_error_synthetic!(Errno::EIO, "Failed to decrypt key on security token: {e}")
    })?;
    log_info!("Successfully decrypted key with security token ({rsa_padding} padding).");
    Ok(decrypted)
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
    t.session.random(&mut buffer).map_err(|e| {
        log_debug_synthetic!(
            Errno::EOPNOTSUPP,
            "Failed to generate RNG data on security token: {e}"
        )
    })?;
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
    module: &Module,
    slot_id: CK_SLOT_ID,
    slot_info: CK_SLOT_INFO,
    token_info: CK_TOKEN_INFO,
    search_uri: Option<&Uri>,
    callback: &mut Callback<'_, T>,
) -> Result<T> {
    let session = module.open_session(slot_id).map_err(|e| {
        log_error_synthetic!(
            Errno::EIO,
            "Failed to create session for security token '{}': {e}",
            pkcs11_token_label(&token_info)
        )
    })?;
    let token = Token {
        session,
        slot_id,
        slot_info,
        token_info,
        uri: search_uri,
    };
    let r = callback(&token);
    if let Err(e) = token.session.close() {
        log_warning!("Failed to close session on PKCS#11 token, ignoring: {e}");
    }
    r
}

/// `EAGAIN` for everything that is about this slot only, so that others are tried.
fn slot_process<T>(
    module: &Module,
    slot_id: CK_SLOT_ID,
    search_uri: Option<&Uri>,
    callback: &mut Callback<'_, T>,
) -> Result<T> {
    let slot_info = module.slot_info(slot_id).map_err(|e| {
        log_warning!("Failed to acquire slot info for slot {slot_id}, ignoring slot: {e}");
        Errno::EAGAIN
    })?;
    if log_get_max_level() >= LOG_DEBUG {
        log_debug!("Found slot with URI {}", Uri::from(&slot_info));
    }
    let token_info = module.token_info(slot_id).map_err(|e| {
        if e == sd_pkcs11::Error(CKR_TOKEN_NOT_PRESENT) {
            log_debug!("Token not present in slot, ignoring.");
        } else {
            log_warning!("Failed to acquire token info for slot {slot_id}, ignoring slot: {e}");
        }
        Errno::EAGAIN
    })?;
    let token_uri = Uri::from(&token_info);
    if search_uri.is_some_and(|u| !u.matches_token(&token_info)) {
        log_debug!("Found non-matching token with URI {token_uri}.");
        return Err(Errno::EAGAIN);
    }
    log_debug!("Found matching token with URI {token_uri}.");
    token_process(module, slot_id, slot_info, token_info, search_uri, callback)
}

/// `EAGAIN` for most errors, since one faulty module is no reason not to try the others.
fn module_process<T>(
    module: &Module,
    search_uri: Option<&Uri>,
    callback: &mut Callback<'_, T>,
) -> Result<T> {
    log_debug!("Trying PKCS#11 module {}.", module.name());
    let info = module.info().map_err(|e| {
        log_warning!("Failed to get info on PKCS#11 module, ignoring module: {e}");
        Errno::EAGAIN
    })?;
    log_debug!("Found module with URI {}", Uri::from(&info));

    let slots = module.slots().map_err(|e| {
        log_warning!("Failed to get slot list, ignoring module: {e}");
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

/// Calls the function for each token that matches the URI, or for all of them, until it returns something other than
/// `EAGAIN`. That is also what is returned if there is no such token, and the only error that is not logged.
pub fn pkcs11_find_token<T>(
    pkcs11_uri: Option<&str>,
    callback: impl FnMut(&Token<'_>) -> Result<T>,
) -> Result<T> {
    find_token_in(&Directories::default(), pkcs11_uri, callback)
}

fn find_token_in<T>(
    directories: &Directories,
    pkcs11_uri: Option<&str>,
    mut callback: impl FnMut(&Token<'_>) -> Result<T>,
) -> Result<T> {
    let search_uri = pkcs11_uri
        .map(|uri| {
            uri_from_string(uri)
                .map_err(|e| log_error_errno!(e, "Failed to parse PKCS#11 URI '{uri}'"))
        })
        .transpose()?;
    let modules = Modules::load(directories).map_err(|_logged| {
        log_error_synthetic!(Errno::EIO, "Failed to initialize pkcs11 modules")
    })?;
    for module in modules.modules() {
        match module_process(module, search_uri.as_ref(), &mut callback) {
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
    let accepted = t.session.decrypt_init(&rsa_mechanism(padding), private_key);
    if accepted.is_ok() {
        // The operation has to end again. An error does that, so this data is too short on purpose.
        let _ = t.session.decrypt(&[0]);
    }
    accepted.is_ok()
}

fn pkcs11_token_probe_rsa_oaep_padding(
    t: &Token<'_>,
    private_key: CK_OBJECT_HANDLE,
) -> Result<Pkcs11RsaPadding> {
    let key_type = t.key_type(private_key).map_err(|e| {
        log_debug_synthetic!(Errno::EIO, "Failed to retrieve private key type: {e}")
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
            CKA_CLASS if !matches!(a.as_ulong(), Some(CKO_PUBLIC_KEY | CKO_CERTIFICATE)) => {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "Selected PKCS#11 object is not a public key or certificate, refusing."
                ));
            }
            CKA_CERTIFICATE_TYPE if a.as_ulong() != Some(CKC_X_509) => {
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
        let (r, sizes) = t.get_attribute_value(
            candidate,
            [
                (CKA_CLASS, Some(&mut class)),
                (CKA_CERTIFICATE_TYPE, Some(&mut kind)),
            ],
        );
        if_available(r).map_err(|e| {
            log_error_synthetic!(
                Errno::EIO,
                "Failed to get attributes of a selected candidate: {e}"
            )
        })?;
        if sizes[0] != size_of_val(&class) as CK_ULONG {
            log_debug!("Failed to get CKA_CLASS of a selected candidate");
            return Ok(true);
        }
        match CK_ULONG::from_ne_bytes(class) {
            CKO_PUBLIC_KEY => public_keys.push(candidate),
            CKO_CERTIFICATE if sizes[1] != size_of_val(&kind) as CK_ULONG => {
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
        table.add_many([
            Cell::string(Uri::from(&t.token_info).to_string()),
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
        Ok(Uri::from(&t.token_info).to_string())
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
