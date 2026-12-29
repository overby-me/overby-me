//! `src/shared/libfido2-util.c`: FIDO2 security tokens. [`sd_fido2`] talks to them, by means of libfido2 unless the build has another option.

use std::ffi::{CStr, c_int};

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
    Errno, Result, log_debug, log_debug_errno_field, log_error_errno, log_info, log_notice,
    log_warning,
};
/// `EOPNOTSUPP` if there is no libfido2. All functions here do this themselves.
pub use sd_fido2::dlopen_libfido2;
use sd_fido2::{Algorithm, Assertion, Credential, Device, DeviceInfo, Error};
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

const FIDO_CRED_PROT_UV_REQUIRED: u8 = 0x03;

pub const COSE_ES256: c_int = Algorithm::Es256 as c_int;
pub const COSE_EDDSA: c_int = Algorithm::EdDsa as c_int;
pub const COSE_RS256: c_int = Algorithm::Rs256 as c_int;

/// `EIO` and a message for everything but success
trait Check<T> {
    fn check(self, what: impl std::fmt::Display) -> Result<T>;
}

impl<T> Check<T> for sd_fido2::Result<T> {
    fn check(self, what: impl std::fmt::Display) -> Result<T> {
        self.map_err(|e| log_error_synthetic!(Errno::EIO, "Failed to {what}: {e}"))
    }
}

/// No string in C can have one in the middle.
fn without_nul(s: &str) -> Result<&str> {
    if s.contains('\0') {
        Err(Errno::EINVAL)
    } else {
        Ok(s)
    }
}

fn devices() -> Result<Vec<DeviceInfo>> {
    sd_fido2::devices().check("enumerate FIDO2 devices")
}

fn open(path: &str) -> Result<Device> {
    Device::open(path).check(format_args!("open FIDO2 device {path}"))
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
fn verify_features(d: &mut Device, path: &str, log_level: i32) -> Result<Features> {
    let info = d
        .info()
        .check(format_args!("get CBOR device info for {path}"))?;
    let Some(info) = info else {
        return Err(log_full_synthetic!(
            log_level,
            Errno::ENODEV,
            "Specified device {path} is not a FIDO2 device."
        ));
    };

    let mut f = Features {
        has_rk: false,
        has_client_pin: false,
        has_up: true,
        has_uv: false,
        has_always_uv: false,
    };
    let mut found_extension = false;
    for name in &info.extensions {
        log_debug!("FIDO2 device implements extension: {name}");
        found_extension |= name == "hmac-secret";
    }
    for (name, value) in &info.options {
        log_debug!("FIDO2 device implements option {name}: {}", yes_no(*value));
        match name.as_str() {
            "rk" => f.has_rk = *value,
            "clientPin" => f.has_client_pin = *value,
            "up" => f.has_up = *value,
            "uv" => f.has_uv = *value,
            "alwaysUv" => f.has_always_uv = *value,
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

#[expect(
    clippy::panic_in_result_fn,
    reason = "an assertion that upstream has too"
)]
fn new_assertion<'a>(rp_id: &'a str, cid: &'a [u8]) -> Result<Assertion<'a>> {
    assert!(!cid.is_empty(), "a credential has an ID");
    Assertion::new(&[0; 32], without_nul(rp_id)?, cid).check("add FIDO2 assertion credential ID")
}

fn no_hmac_secret() -> Errno {
    log_error_synthetic!(Errno::EIO, "Failed to retrieve HMAC secret.")
}

fn fido2_common_assert_error_handle(e: Error) -> Errno {
    let (errno, message) = match e {
        Error::NO_CREDENTIALS => (
            Errno::EBADSLT,
            "Wrong security token; needed credentials not present on token.",
        ),
        Error::PIN_REQUIRED => (Errno::ENOANO, "Security token requires PIN."),
        Error::PIN_AUTH_BLOCKED => (
            Errno::EOWNERDEAD,
            "PIN of security token is blocked, please remove/reinsert token.",
        ),
        Error::UV_BLOCKED => (
            Errno::EOWNERDEAD,
            "Verification of security token is blocked, please remove/reinsert token.",
        ),
        Error::PIN_INVALID => (Errno::ENOLCK, "PIN of security token incorrect."),
        Error::UP_REQUIRED => (Errno::EMEDIUMTYPE, "User presence required."),
        Error::ACTION_TIMEOUT => (
            Errno::ENOSTR,
            "Token action timeout. (User didn't interact with token quickly enough.)",
        ),
        e => {
            return log_error_synthetic!(Errno::EIO, "Failed to ask token for assertion: {e}");
        }
    };
    log_error_synthetic!(errno, "{message}")
}

/// Asks the token without the user having to do anything.
fn fido2_is_cred_in_specific_token(
    path: &str,
    rp_id: &str,
    cid: &[u8],
    flags: Fido2EnrollFlags,
) -> Result<bool> {
    let mut d = open(path)?;
    let f = match verify_features(&mut d, path, LOG_ERR) {
        Err(e @ Errno::ENODEV) => {
            log_debug_errno_field!(
                e,
                "{path} is not a FIDO2 device, or it lacks the hmac-secret extension"
            );
            return Ok(false);
        }
        f => f?,
    };
    let mut a = new_assertion(rp_id, cid)?;

    // With user verification there is no way to ask without the user (CTAP 2.1, 7.4), so say yes and have it tried.
    if f.has_uv && flags.contains(Fido2EnrollFlags::UV) {
        log_debug!("Pre-flight requests with UV are unsupported, device: {path}");
        return Ok(true);
    }
    // A device that does not know "up" may refuse any value of it.
    a.up = f.has_up.then_some(false);

    match d.get_assertion(&a, None) {
        Ok(_) => Ok(true),
        Err(Error::NO_CREDENTIALS) => Ok(false),
        Err(e) => Err(fido2_common_assert_error_handle(e)),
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

/// Those that can be PINs in C. One with a NUL inside cannot be right.
fn possible_pins(pins: &[String]) -> impl Iterator<Item = &str> {
    pins.iter()
        .map(String::as_str)
        .filter(|p| without_nul(p).is_ok())
}

fn fido2_use_hmac_hash_specific_token(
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
    let mut d = open(path)?;
    let f = verify_features(&mut d, path, LOG_ERR)?;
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

    let mut a = new_assertion(rp_id, cid)?;
    a.set_salt(salt).check("set salt on FIDO2 assertion")?;

    log_info!("Asking FIDO2 token for authentication.");

    if f.has_up {
        let up = required.contains(F::UP);
        a.up = Some(up);
        if up {
            log_notice!("{}{}", touch(), CONFIRM.to_string_lossy());
            plymouth.start(CONFIRM);
        }
    }
    if f.has_uv && !required.contains(F::UV_OMIT) {
        let uv = required.contains(F::UV);
        a.uv = Some(uv);
        if uv {
            const VERIFY: &CStr = c"Please verify user on security token to unlock.";
            log_notice!("{}{}", touch(), VERIFY.to_string_lossy());
            plymouth.start(VERIFY);
        }
    }

    loop {
        let (mut retry_with_up, mut retry_with_pin) = (false, false);

        let mut r = Err(Error::PIN_REQUIRED);
        if !required.contains(F::PIN) {
            r = d.get_assertion(&a, None);
        } else if !pins.is_empty() {
            r = Err(Error::PIN_INVALID);
            for pin in possible_pins(pins) {
                r = d.get_assertion(&a, Some(pin));
                if r != Err(Error::PIN_INVALID) {
                    break;
                }
            }
        }
        let e = match r {
            Ok(secret) => return secret.ok_or_else(no_hmac_secret),
            Err(e) => e,
        };

        match e {
            Error::UP_REQUIRED => {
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
            Error::UNSUPPORTED_OPTION
                if f.has_up && required & (F::UP | F::UP_IF_NEEDED) == F::UP_IF_NEEDED =>
            {
                log_notice!(
                    "{}Got unsupported option error when user presence test is turned off. Trying with user presence test turned on.",
                    touch()
                );
                retry_with_up = true;
            }
            Error::PIN_REQUIRED => {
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
            return Err(fido2_common_assert_error_handle(e));
        }
        if retry_with_up {
            a.up = Some(true);
            required |= F::UP;
        }
        if retry_with_pin {
            required |= F::PIN;
        }
    }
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
    dlopen_libfido2(LOG_ERR)?;
    if let Some(device) = device {
        let there = fido2_is_cred_in_specific_token(device, rp_id, cid, required)
            .map_err(|e| log_error_errno!(e, "Token returned error during pre-flight"))?;
        if !there {
            // The caller tries the other slots in this case, so this is no error yet.
            return Err(log_debug_synthetic!(
                Errno::EBADSLT,
                "The credential is not in the token {device}."
            ));
        }
        return fido2_use_hmac_hash_specific_token(device, rp_id, salt, cid, pins, required);
    }

    for DeviceInfo { path, .. } in devices()? {
        let there = fido2_is_cred_in_specific_token(&path, rp_id, cid, required)
            .map_err(|e| log_error_errno!(e, "Token returned error during pre-flight"))?;
        if !there {
            log_debug!("The credential is not in the token {path}, skipping.");
            continue;
        }
        match fido2_use_hmac_hash_specific_token(&path, rp_id, salt, cid, pins, required) {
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
fn enroll_pins(d: &mut Device, e: &Fido2Enroll<'_>, flags: AskPasswordFlags) -> Result<Passwords> {
    if let Some(pin) = e.pin {
        return Ok(Passwords::from(vec![pin.to_owned()]));
    }
    if e.askpw_flags.contains(AskPasswordFlags::HEADLESS) {
        return Err(log_error_synthetic!(
            Errno::ENOPKG,
            "PIN querying disabled via 'headless' option."
        ));
    }
    let retries = d.pin_retries().unwrap_or_else(|e| {
        log_warning!(
            "Failed to obtain number of retries before lock-out for PIN authentication, ignoring: {e}"
        );
        -1
    });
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

fn enroll_cred<'a>(
    e: &Fido2Enroll<'a>,
    f: &Features,
    lock_with: Fido2EnrollFlags,
) -> Result<Credential<'a>> {
    let algorithm = [Algorithm::Es256, Algorithm::Rs256, Algorithm::EdDsa]
        .into_iter()
        .find(|a| *a as c_int == e.cred_alg)
        .ok_or(Error::INVALID_ARGUMENT)
        .check(format_args!(
            "set FIDO2 credential type to {}",
            fido2_algorithm_to_string(e.cred_alg)
        ))?;
    if e.user_id.is_empty() {
        return Err(Error::INTERNAL).check("set FIDO2 credential user data");
    }
    Ok(Credential {
        client_data_hash: &[0; 32],
        rp_id: without_nul(e.rp_id)?,
        rp_name: without_nul(e.rp_name)?,
        user_id: e.user_id,
        user_name: without_nul(e.user_name)?,
        user_display_name: e.user_display_name.map(without_nul).transpose()?,
        user_icon: e.user_icon.map(without_nul).transpose()?,
        algorithm,
        hmac_secret: true,
        // Tokens that do not know this extension ignore it.
        protection: lock_with
            .contains(Fido2EnrollFlags::UV)
            .then_some(FIDO_CRED_PROT_UV_REQUIRED),
        rk: f.has_rk.then_some(false),
        uv: f.has_uv.then_some(false),
        // "up" is implied when a credential is made, so nothing is said about it.
    })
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

    dlopen_libfido2(LOG_ERR)?;
    let mut d = open(device)?;
    let f = verify_features(&mut d, device, LOG_ERR)?;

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

    let c = enroll_cred(e, &f, lock_with)?;

    log_info!("Initializing FIDO2 credential on security token.");
    if f.has_uv || f.has_up {
        log_notice!(
            "{}(Hint: This might require confirmation of user presence on security token.)",
            touch()
        );
    }

    // The secret with a PIN is another one than without. So if the PIN is to be used, it is needed for both the credential
    // and the assertion, and is asked for right away instead of trying without first.
    let mut used_pin: Option<Passwords> = None;
    let mut r = if lock_with.contains(F::PIN) {
        Err(Error::PIN_REQUIRED)
    } else {
        d.make_credential(&c, None)
    };
    if r == Err(Error::PIN_REQUIRED) {
        if !f.has_client_pin {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Token asks for PIN but doesn't advertise 'clientPin' feature."
            ));
        }
        let mut flags = e.askpw_flags | AskPasswordFlags::ACCEPT_CACHED;
        loop {
            let pins = enroll_pins(&mut d, e, flags)?;
            flags -= AskPasswordFlags::ACCEPT_CACHED;
            r = Err(Error::PIN_INVALID);
            for pin in possible_pins(&pins) {
                if pin.is_empty() {
                    log_notice!("PIN may not be empty.");
                    continue;
                }
                r = d.make_credential(&c, Some(pin));
                if r.is_ok() {
                    used_pin = Some(Passwords::from(vec![pin.to_owned()]));
                }
                if r != Err(Error::PIN_INVALID) {
                    break;
                }
            }
            // The caller's PIN does not get better by trying it again.
            if r != Err(Error::PIN_INVALID) || e.pin.is_some() {
                break;
            }
            log_notice!("PIN incorrect, please try again.");
        }
    }
    let cid = match r {
        Err(Error::PIN_AUTH_BLOCKED) => {
            log_notice!("Token PIN is currently blocked, please remove and reinsert token.");
            return Err(Errno::EPERM);
        }
        Err(Error::UV_BLOCKED) => {
            log_notice!(
                "Token verification is currently blocked, please remove and reinsert token."
            );
            return Err(Errno::EPERM);
        }
        Err(Error::ACTION_TIMEOUT) => {
            return Err(log_error_synthetic!(
                Errno::ENOSTR,
                "Token action timeout. (User didn't interact with token quickly enough.)"
            ));
        }
        Err(Error::UNSUPPORTED_ALGORITHM) => {
            return Err(log_error_synthetic!(
                Errno::EOPNOTSUPP,
                "Token doesn't support credential algorithm {}.",
                fido2_algorithm_to_string(e.cred_alg)
            ));
        }
        Err(Error::PIN_INVALID) => {
            return Err(log_error_synthetic!(Errno::EOPNOTSUPP, "PIN incorrect."));
        }
        r => r.check("generate FIDO2 credential")?,
    };

    let mut a = new_assertion(e.rp_id, &cid)?;
    a.set_salt(e.salt).check("set salt on FIDO2 assertion")?;

    log_info!("Generating secret key on FIDO2 security token.");
    if f.has_up {
        let up = lock_with.contains(F::UP);
        a.up = Some(up);
        if up {
            log_notice!(
                "{}In order to allow secret key generation, please confirm presence on security token.",
                touch()
            );
        }
    }
    if f.has_uv {
        let uv = lock_with.contains(F::UV);
        a.uv = Some(uv);
        if uv {
            log_notice!(
                "{}In order to allow secret key generation, please verify user on security token.",
                touch()
            );
        }
    }

    let secret = loop {
        let pin = used_pin.as_deref().and_then(<[_]>::first);
        let pin = pin.filter(|_| lock_with.contains(F::PIN));
        match d.get_assertion(&a, pin.map(String::as_str)) {
            Err(Error::UP_REQUIRED) => {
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
            Err(Error::UNSUPPORTED_OPTION) if f.has_up && !lock_with.contains(F::UP) => {
                log_notice!(
                    "{}Got unsupported option error when user presence test is turned off. Trying with user presence test turned on.",
                    touch()
                );
            }
            Err(Error::PIN_REQUIRED) => {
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
            Err(Error::ACTION_TIMEOUT) => {
                return Err(log_error_synthetic!(
                    Errno::ENOSTR,
                    "Token action timeout. (User didn't interact with token quickly enough.)"
                ));
            }
            r => break r.check("ask token for assertion")?,
        }
        a.up = Some(true);
        lock_with |= F::UP;
    };

    let used_pin = used_pin.as_deref().and_then(<[_]>::first);
    Ok(Fido2Enrolled {
        secret: secret.ok_or_else(no_hmac_secret)?,
        used_pin: used_pin.map(|p| Erased::from(p.as_bytes().to_vec())),
        locked_with: lock_with,
        cid,
    })
}

/// `None` if it is no FIDO2 device or cannot do HMAC-SECRET.
fn check_device_is_fido2_with_hmac_secret(path: &str) -> Result<Option<Features>> {
    match verify_features(&mut open(path)?, path, LOG_DEBUG) {
        Err(Errno::ENODEV) => Ok(None),
        f => f.map(Some),
    }
}

pub fn fido2_list_devices() -> Result {
    dlopen_libfido2(LOG_ERR)?;
    let list = devices()?;
    if list.is_empty() {
        log_info!("No FIDO2 devices found.");
        return Ok(());
    }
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
    for entry in list {
        let f = check_device_is_fido2_with_hmac_secret(&entry.path)?;
        let mut cells = vec![
            Cell::path(entry.path),
            Cell::string(entry.manufacturer),
            Cell::string(entry.product),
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
    dlopen_libfido2(LOG_ERR)?;
    let mut found = Vec::new();
    for entry in devices()? {
        if check_device_is_fido2_with_hmac_secret(&entry.path)?.is_some() {
            found.push(Fido2DeviceInfo {
                path: entry.path,
                manufacturer: Some(entry.manufacturer).filter(|s| !s.is_empty()),
                product: Some(entry.product).filter(|s| !s.is_empty()),
            });
        }
    }
    Ok(found)
}

/// The path of the only token there is.
pub fn fido2_find_device_auto() -> Result<String> {
    dlopen_libfido2(LOG_ERR)?;
    let mut list = sd_fido2::devices().check("enumerate FIDO devices")?;
    let Some(entry) = list.pop() else {
        return Err(log_error_synthetic!(
            Errno::ENODEV,
            "No FIDO devices found."
        ));
    };
    if !list.is_empty() {
        return Err(log_error_synthetic!(
            Errno::ENOTUNIQ,
            "More than one FIDO device found."
        ));
    }
    if check_device_is_fido2_with_hmac_secret(&entry.path)?.is_none() {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "FIDO device discovered does not implement FIDO2 with 'hmac-secret' extension."
        ));
    }
    Ok(entry.path)
}

/// Whether this device is there, or any at all.
pub fn fido2_have_device(device: Option<&str>) -> Result<bool> {
    dlopen_libfido2(LOG_ERR)?;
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
    Ok(!devices()?.is_empty())
}

#[cfg(test)]
#[path = "tests/libfido2_util.rs"]
mod tests;
