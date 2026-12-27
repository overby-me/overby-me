//! `src/home/homectl-fido2.c`

use sd_basic::ask_password_api::AskPasswordFlags;
use sd_basic::hexdecoct::base64mem;
use sd_basic::libcrypt_util::hash_password;
use sd_basic::{Errno, Result, log_error_errno};
use sd_cryptsetup::fido2_util::fido2_generate_salt;
use sd_cryptsetup::libfido2_util::{Fido2Enroll, Fido2EnrollFlags, fido2_generate_hmac_hash};
use sd_shared::log_error_synthetic;
use sd_varlink::json::{self, Builder, Value};

use crate::homectl_pkcs11::identity_add_token_pin;

fn add_fido2_credential_id(v: &mut Value, cid: &[u8]) -> Result {
    let escaped = base64mem(cid);
    let mut l = json::variant_strv(v.get("fido2HmacCredential").unwrap_or(&Value::Null))
        .map_err(|e| log_error_errno!(e, "Failed to parse FIDO2 credential ID list"))?;
    if l.contains(&escaped) {
        return Ok(());
    }
    l.push(escaped);
    json::set_field(v, "fido2HmacCredential", json::strv(&l))
        .map_err(|e| log_error_errno!(e, "Failed to update FIDO2 credential ID"))
}

fn add_fido2_salt(
    v: &mut Value,
    cid: &[u8],
    salt: &[u8],
    secret: &[u8],
    lock_with: Fido2EnrollFlags,
) -> Result {
    // The key is binary, but crypt() takes strings.
    let hashed = hash_password(&base64mem(secret))
        .map_err(|e| log_error_errno!(e, "Failed to UNIX hash secret key"))?;
    let e = Builder::new()
        .base64("credential", cid)
        .base64("salt", salt)
        .string("hashedPassword", hashed.as_str())
        .boolean("up", lock_with.contains(Fido2EnrollFlags::UP))
        .boolean("uv", lock_with.contains(Fido2EnrollFlags::UV))
        .boolean("clientPin", lock_with.contains(Fido2EnrollFlags::PIN))
        .build();

    let mut w = v.get("privileged").cloned().unwrap_or(Value::Null);
    let mut l = w.get("fido2HmacSalt").cloned().unwrap_or(Value::Null);
    json::append_array(&mut l, e)
        .map_err(|e| log_error_errno!(e, "Failed to append FIDO2 salt"))?;
    json::set_field(&mut w, "fido2HmacSalt", l)
        .map_err(|e| log_error_errno!(e, "Failed to set FIDO2 salt"))?;
    json::set_field(v, "privileged", w)
        .map_err(|e| log_error_errno!(e, "Failed to update privileged field"))
}

fn string_field<'a>(v: &'a Value, field: &str) -> Result<Option<&'a str>> {
    let Some(f) = v.get(field) else {
        return Ok(None);
    };
    f.as_str().map(Some).ok_or_else(|| {
        log_error_synthetic!(
            Errno::EINVAL,
            "{field} field of user record is not a string"
        )
    })
}

pub fn identity_add_fido2_parameters(
    v: &mut Value,
    device: &str,
    lock_with: Fido2EnrollFlags,
    cred_alg: i32,
) -> Result {
    let un = string_field(v, "userName")?.ok_or_else(|| {
        log_error_synthetic!(Errno::EINVAL, "userName field of user record is missing")
    })?;
    // Without a separator, as upstream has it.
    let fido_un = format!("{un}{}", string_field(v, "realm")?.unwrap_or(""));
    let rn = string_field(v, "realName")?;

    let salt = fido2_generate_salt()?;
    let enrolled = fido2_generate_hmac_hash(&Fido2Enroll {
        device,
        rp_id: "io.systemd.home",
        rp_name: "Home Directory",
        user_id: fido_un.as_bytes(),
        user_name: &fido_un,
        user_display_name: rn,
        user_icon: None,
        askpw_icon: Some("user-home"),
        askpw_credential: Some("home.token-pin"),
        askpw_flags: AskPasswordFlags::empty(),
        pin: None,
        lock_with,
        cred_alg,
        salt: &salt,
    })?;

    add_fido2_credential_id(v, &enrolled.cid)?;
    add_fido2_salt(
        v,
        &enrolled.cid,
        &salt,
        &enrolled.secret,
        enrolled.locked_with,
    )?;
    // Homed most likely has to get the key from the token again, for LUKS or fscrypt.
    identity_add_token_pin(v, enrolled.used_pin.as_deref())
}
