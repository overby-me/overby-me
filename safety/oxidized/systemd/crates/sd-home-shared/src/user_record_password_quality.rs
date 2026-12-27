//! `src/home/user-record-password-quality.c`

use sd_basic::errno::errno_is_not_supported;
use sd_basic::libcrypt_util::test_password_many;
use sd_basic::log_debug_errno;
use sd_basic::password_quality_util::check_password_quality;
use sd_bus::error::{BusResult, Error};
use sd_bus::names::BUS_ERROR_LOW_PASSWORD_QUALITY;
use sd_userdb::UserRecord;

/// Checks every new password, i.e. those of `secret` that match a hash in `hr`, against every old one, i.e.
/// the others. Returns false if there is no library to do that.
pub fn user_record_check_password_quality(hr: &UserRecord, secret: &UserRecord) -> BusResult<bool> {
    let user_name = hr.user_name.as_deref();
    let check = |password: &str, old: Option<&str>| match check_password_quality(
        password, old, user_name,
    ) {
        Ok(None) => Ok(true),
        Ok(Some(auxerror)) => Err(Error::new(
            BUS_ERROR_LOW_PASSWORD_QUALITY,
            format!("Password too weak: {auxerror}"),
        )),
        Err(e) if errno_is_not_supported(e) => Ok(false),
        Err(e) => Err(log_debug_errno!(e, "Failed to check password quality").into()),
    };

    for pp in &secret.password {
        if !test_password_many(&hr.hashed_password, pp)? {
            continue;
        }
        let mut called = false;
        for old in &secret.password {
            if pp == old || test_password_many(&hr.hashed_password, old)? {
                continue;
            }
            if !check(pp, Some(old))? {
                return Ok(false);
            }
            called = true;
        }
        if !called && !check(pp, None)? {
            return Ok(false);
        }
    }
    Ok(true)
}
