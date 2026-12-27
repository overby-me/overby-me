//! `src/home/user-record-sign.c`

use crate::secret::format_record_for_log;
use sd_basic::hexdecoct::unbase64mem;
use sd_basic::log::{LOG_DEBUG, log_enabled};
use sd_basic::{Errno, Result};
use sd_shared::crypto_util::{Pkey, digest_and_sign, digest_verify, openssl_pubkey_to_pem};
use sd_userdb::{UserRecord, UserRecordLoadFlags as L};
use sd_varlink::json::{self, Builder, FormatFlags, Value};

fn user_record_signable_json(ur: &UserRecord) -> Result<String> {
    let mut j = ur
        .clone_with(
            L::REQUIRE_REGULAR
                | L::ALLOW_PRIVILEGED
                | L::ALLOW_PER_MACHINE
                | L::STRIP_SECRET
                | L::STRIP_BINDING
                | L::STRIP_STATUS
                | L::STRIP_SIGNATURE
                | L::PERMISSIVE,
        )?
        .json;
    json::normalize(&mut j)?;
    json::format(&j, FormatFlags::empty())
}

pub fn user_record_sign(ur: &UserRecord, private_key: &Pkey) -> Result<UserRecord> {
    let text = user_record_signable_json(ur)?;
    let signature = digest_and_sign(None, private_key, text.as_bytes())?;
    let key = openssl_pubkey_to_pem(private_key)?;

    let mut v = ur.json.clone();
    let entry = Builder::new()
        .base64("data", &signature)
        .string("key", key.as_str());
    json::set_field(&mut v, "signature", Value::Array(vec![entry.build()]))?;

    if log_enabled(LOG_DEBUG) {
        let flags = FormatFlags::PRETTY | FormatFlags::COLOR_AUTO;
        print!("{}", format_record_for_log(&v, flags)?);
    }
    UserRecord::load(&v, L::LOAD_FULL | L::PERMISSIVE)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserRecordSignature {
    /// It has no signature.
    Unsigned,
    /// It only has a signature by our own key.
    SignedExclusive,
    /// It is signed by us, but by others too.
    Signed,
    /// It is not signed by us, but by others.
    Foreign,
}

pub fn user_record_verify(ur: &UserRecord, public_key: &Pkey) -> Result<UserRecordSignature> {
    use UserRecordSignature as S;

    let array = match ur.json.get("signature") {
        None => return Ok(S::Unsigned),
        Some(v) => v.as_array().ok_or(Errno::EINVAL)?,
    };
    if array.is_empty() {
        return Ok(S::Unsigned);
    }

    let text = user_record_signable_json(ur)?;
    let (mut n_good, mut n_bad) = (0, 0);
    for e in array {
        let data = e.get("data").and_then(Value::as_str).ok_or(Errno::EINVAL)?;
        if digest_verify(None, public_key, &unbase64mem(data)?, text.as_bytes())? {
            n_good += 1;
        } else {
            n_bad += 1;
        }
    }
    Ok(match (n_good > 0, n_bad > 0) {
        (true, false) => S::SignedExclusive,
        (true, true) => S::Signed,
        (false, true) => S::Foreign,
        (false, false) => S::Unsigned,
    })
}

pub fn user_record_has_signature(ur: &UserRecord) -> Result<bool> {
    match ur.json.get("signature") {
        None => Ok(false),
        Some(v) => Ok(!v.as_array().ok_or(Errno::EINVAL)?.is_empty()),
    }
}
