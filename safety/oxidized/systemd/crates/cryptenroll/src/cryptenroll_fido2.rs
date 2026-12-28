//! `src/cryptenroll/cryptenroll-fido2.c`

use sd_basic::ansi_color::{ansi_highlight, ansi_normal};
use sd_basic::ask_password_api::AskPasswordFlags;
use sd_basic::glyph_util::{Glyph, emoji_enabled, glyph};
use sd_basic::hexdecoct::base64mem;
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result, log_error_errno, log_info};
use sd_cryptsetup::cryptsetup_fido2::acquire_fido2_key_auto;
use sd_cryptsetup::fido2_util::{fido2_generate_salt, fido2_read_salt_file};
use sd_cryptsetup::libfido2_util::{
    COSE_ES256, Fido2Enroll, Fido2EnrollFlags, fido2_generate_hmac_hash,
};
pub use sd_cryptsetup::libfido2_util::{
    fido2_find_device_auto, fido2_list_devices, parse_fido2_algorithm,
};
use sd_shared::cryptsetup_util::{CRYPT_ANY_SLOT, CryptDevice, cryptsetup_add_token_json};
use sd_shared::log_error_synthetic;
use sd_shared::pretty_print::terminal_urlify_man;
use sd_varlink::json::Builder;

use crate::context::EnrollContext;

/// The labels for a menu, and the paths, of all tokens that can be enrolled. None without libfido2.
pub fn fido2_enumerate_devices() -> Vec<(String, String)> {
    sd_cryptsetup::libfido2_util::fido2_enumerate_devices()
        .unwrap_or_default()
        .into_iter()
        .map(|d| {
            let mut label = d.manufacturer.unwrap_or_else(|| "Security Token".into());
            if let Some(product) = d.product {
                label.push(' ');
                label.push_str(&product);
            }
            (label, d.path)
        })
        .collect()
}

/// The slot, and the volume key.
pub fn load_volume_key_fido2(c: &EnrollContext, cd: &CryptDevice) -> Result<(i32, Erased)> {
    let mut flags = AskPasswordFlags::PUSH_CACHE | AskPasswordFlags::ACCEPT_CACHED;
    flags.set(AskPasswordFlags::HEADLESS, !c.interactive);
    let device = c.unlock_fido2_device.as_deref();
    let key = acquire_fido2_key_auto(cd, &c.node, device, 0, flags).map_err(|e| match e {
        Errno::EAGAIN => log_error_synthetic!(
            e,
            "FIDO2 token does not exist, or UV is blocked. Please try again."
        ),
        e => e,
    })?;
    // A LUKS volume takes a passphrase, which is the Base64 of what the token gives.
    let passphrase = Erased::from(base64mem(&*key).into_bytes());
    cd.volume_key_get(CRYPT_ANY_SLOT, &passphrase)
        .map_err(|e| log_error_errno!(e, "Unlocking via FIDO2 device failed"))
}

/// The ID goes to standard output, so that it can be redirected, and everything around it to standard error.
fn print_credential_id(cid: &[u8]) {
    use std::io::Write;
    let link = terminal_urlify_man("crypttab", Some("5"), " man page");
    let key = if emoji_enabled() {
        format!("{} ", glyph(Glyph::LockAndKey))
    } else {
        String::new()
    };
    let (mut out, mut err) = (sd_basic::stdio::stdout(), std::io::stderr());
    let _ = out.flush();
    let _ = write!(
        err,
        "A FIDO2 credential has been registered for this volume:\n\n    {key}fido2-cid={}",
        ansi_highlight()
    );
    let _ = write!(out, "{}", base64mem(cid)).and_then(|()| out.flush());
    let _ = write!(err, "{}", ansi_normal());
    let _ = writeln!(out).and_then(|()| out.flush());
    let _ = write!(
        err,
        "\nPlease save this FIDO2 credential ID. It is required when unlocking the volume\n\
         using the associated FIDO2 keyslot which we just created. To configure automatic\n\
         unlocking using this FIDO2 token, add an appropriate entry to your /etc/crypttab\n\
         file, see {link} for details.\n"
    );
}

pub fn enroll_fido2(c: &EnrollContext, cd: &CryptDevice, volume_key: &[u8]) -> Result<i32> {
    type F = Fido2EnrollFlags;
    let node = cd.device_name().unwrap_or_default();
    let un = cd.uuid().unwrap_or_default();
    let salt = match &c.fido2_salt_file {
        Some(file) => fido2_read_salt_file(file, 0, "cryptenroll", un)?,
        None => fido2_generate_salt()?,
    };
    // From here on it waits for the user.
    c.notify_state("touch")?;

    let mut lock_with = F::empty();
    lock_with.set(F::PIN, c.fido2_lock_with.client_pin);
    lock_with.set(F::UP, c.fido2_lock_with.user_presence);
    lock_with.set(F::UV, c.fido2_lock_with.user_verification);
    let pin = c
        .fido2_pin
        .as_ref()
        .map(|p| std::str::from_utf8(p).map_err(|_not_utf8| Errno::EINVAL))
        .transpose()?;
    let enrolled = fido2_generate_hmac_hash(&Fido2Enroll {
        device: c.fido2_device.as_deref().unwrap_or_default(),
        rp_id: "io.systemd.cryptsetup",
        rp_name: "Encrypted Volume",
        user_id: un.as_bytes(),
        user_name: un,
        user_display_name: Some(node),
        user_icon: None,
        askpw_icon: Some("drive-harddisk"),
        askpw_credential: Some("cryptenroll.fido2-pin"),
        askpw_flags: if c.interactive {
            AskPasswordFlags::empty()
        } else {
            AskPasswordFlags::HEADLESS
        },
        pin,
        lock_with,
        cred_alg: c.fido2_cred_alg.unwrap_or(COSE_ES256),
        salt: &salt,
    })?;
    // In Base64, for compatibility with systemd-homed, and because it might have to be typed in.
    let passphrase = Erased::from(base64mem(&*enrolled.secret).into_bytes());

    cd.set_minimal_pbkdf()
        .map_err(|e| log_error_errno!(e, "Failed to set minimal PBKDF"))?;
    let keyslot = cd
        .keyslot_add_by_volume_key(CRYPT_ANY_SLOT, volume_key, &passphrase)
        .map_err(|e| log_error_errno!(e, "Failed to add new FIDO2 key to {node}"))?;

    if c.fido2_parameters_in_header {
        let required = |flag| enrolled.locked_with.contains(flag);
        let v = Builder::new()
            .string("type", "systemd-fido2")
            .strv("keyslots", &[keyslot.to_string()])
            .base64("fido2-credential", &enrolled.cid)
            .base64("fido2-salt", &salt)
            .string("fido2-rp", "io.systemd.cryptsetup")
            .boolean("fido2-clientPin-required", required(F::PIN))
            .boolean("fido2-up-required", required(F::UP))
            .boolean("fido2-uv-required", required(F::UV));
        cryptsetup_add_token_json(cd, &v.into())
            .map_err(|e| log_error_errno!(e, "Failed to add FIDO2 JSON token to LUKS2 header"))?;
    } else {
        print_credential_id(&enrolled.cid);
    }
    log_info!("New FIDO2 token enrolled as key slot {keyslot}.");
    Ok(keyslot)
}
