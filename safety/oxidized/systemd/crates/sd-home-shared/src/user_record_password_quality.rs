//! `src/home/user-record-password-quality.c`

use sd_bus::error::{BusResult, Error};
use sd_bus::names::BUS_ERROR_LOW_PASSWORD_QUALITY;
use sd_crypt_hash::test_password_many;
use sd_pwquality::check_password_quality;
use sd_userdb::UserRecord;

/// Checks every new password, i.e. those of `secret` that match a hash in `hr`, against every old one, i.e.
/// the others.
pub fn user_record_check_password_quality(hr: &UserRecord, secret: &UserRecord) -> BusResult {
    let user_name = hr.user_name.as_deref();
    let check = |password: &str, old: Option<&str>| {
        check_password_quality(password, old, user_name).map_or(Ok(()), |auxerror| {
            Err(Error::new(
                BUS_ERROR_LOW_PASSWORD_QUALITY,
                format!("Password too weak: {auxerror}"),
            ))
        })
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
            check(pp, Some(old))?;
            called = true;
        }
        if !called {
            check(pp, None)?;
        }
    }
    Ok(())
}
