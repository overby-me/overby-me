//! `src/home/homework-fido2.c`

use sd_basic::hexdecoct::base64mem;
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result};
use sd_cryptsetup::libfido2_util::{Fido2EnrollFlags as F, fido2_use_hmac_hash};
use sd_userdb::UserRecord;
use sd_userdb::user_record::Fido2HmacSalt;

/// What the token has to do is known since it was enrolled, but for records from before systemd 248. What needs the user is
/// an error unless that was permitted.
fn enroll_flags(h: &UserRecord, secret: &UserRecord, salt: &Fido2HmacSalt) -> Result<F> {
    let mut flags = F::empty();
    match salt.up {
        Some(true) if h.fido2_user_presence_permitted != Some(true) => {
            return Err(Errno::EMEDIUMTYPE);
        }
        Some(true) => flags |= F::UP,
        Some(false) => {}
        None => flags |= F::UP_IF_NEEDED,
    }
    match salt.uv {
        Some(true) if h.fido2_user_verification_permitted != Some(true) => {
            return Err(Errno::ENOCSI);
        }
        Some(true) => flags |= F::UV,
        Some(false) => {}
        None => flags |= F::UV_OMIT,
    }
    match salt.client_pin {
        Some(true) if secret.token_pin.is_empty() => return Err(Errno::ENOANO),
        Some(true) => flags |= F::PIN,
        Some(false) => {}
        None => flags |= F::PIN_IF_NEEDED,
    }
    Ok(flags)
}

/// The password that the token derives from the salt.
pub fn fido2_use_token(
    h: &UserRecord,
    secret: &UserRecord,
    salt: &Fido2HmacSalt,
) -> Result<Erased> {
    let hmac = fido2_use_hmac_hash(
        None,
        "io.systemd.home",
        &salt.salt,
        &salt.credential.id,
        &secret.token_pin,
        enroll_flags(h, secret, salt)?,
    )?;
    Ok(Erased::from(base64mem(&hmac).into_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_of_enrollment() {
        let mut h = UserRecord::new();
        let mut secret = UserRecord::new();
        let mut salt = Fido2HmacSalt {
            credential: sd_userdb::user_record::Fido2HmacCredential { id: vec![1] },
            salt: vec![2; 32],
            hashed_password: None,
            uv: None,
            up: None,
            client_pin: None,
        };
        let old = F::UP_IF_NEEDED | F::UV_OMIT | F::PIN_IF_NEEDED;
        assert_eq!(enroll_flags(&h, &secret, &salt), Ok(old));

        (salt.up, salt.uv, salt.client_pin) = (Some(false), Some(false), Some(false));
        assert_eq!(enroll_flags(&h, &secret, &salt), Ok(F::empty()));

        (salt.up, salt.uv, salt.client_pin) = (Some(true), Some(true), Some(true));
        assert_eq!(enroll_flags(&h, &secret, &salt), Err(Errno::EMEDIUMTYPE));
        h.fido2_user_presence_permitted = Some(true);
        assert_eq!(enroll_flags(&h, &secret, &salt), Err(Errno::ENOCSI));
        h.fido2_user_verification_permitted = Some(true);
        assert_eq!(enroll_flags(&h, &secret, &salt), Err(Errno::ENOANO));
        secret.token_pin.push("1234".into());
        assert_eq!(enroll_flags(&h, &secret, &salt), Ok(F::UP | F::UV | F::PIN));
    }
}
