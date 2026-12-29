//! Records with passwords in plain text. Upstream marks such JSON values as sensitive, and has them erased when they
//! are freed. Ours know nothing like that.

use std::ops::{Deref, DerefMut};

use sd_basic::memory_util::explicit_bzero_safe;
use sd_userdb::UserRecord;
use sd_varlink::json::{self, FormatFlags, Kind, Value};

pub fn erase_string(s: &mut str) {
    // SAFETY: zeros are valid UTF-8.
    explicit_bzero_safe(unsafe { s.as_bytes_mut() });
}

/// Overwrites all strings in the value.
pub fn erase_json(v: &mut Value) {
    match v.kind_mut() {
        Kind::String(s) => erase_string(s),
        Kind::Array(a) => a.iter_mut().for_each(erase_json),
        Kind::Object(o) => o.values_mut().for_each(erase_json),
        _ => {}
    }
}

/// The text of a record for a debug message. A record with personal data or password hashes is not shown at all, as in
/// upstream, where such a record is read as sensitive in its entirety.
pub fn format_record_for_log(record: &Value, flags: FormatFlags) -> sd_basic::Result<String> {
    const HIDDEN: &str = "<sensitive data>";
    const SENSITIVE: [&str; 5] = [
        "privileged",
        "realName",
        "location",
        "emailAddress",
        "birthDate",
    ];
    if SENSITIVE.iter().any(|field| record.get(field).is_some()) {
        return json::format(&HIDDEN.into(), flags);
    }
    match record.kind() {
        Kind::Object(fields) if fields.contains_key("secret") => {
            let visible: json::Map<String, Value> = fields
                .iter()
                .map(|(k, v)| {
                    let hide = k == "secret" && v.as_object().is_none_or(|s| !s.is_empty());
                    (k.clone(), if hide { HIDDEN.into() } else { v.clone() })
                })
                .collect();
            json::format(&Value::from(visible), flags)
        }
        _ => json::format(record, flags),
    }
}

/// A record whose secrets are overwritten when it is dropped.
#[derive(Clone, Debug)]
pub struct SecretRecord(UserRecord);

impl From<UserRecord> for SecretRecord {
    fn from(r: UserRecord) -> Self {
        Self(r)
    }
}

impl Deref for SecretRecord {
    type Target = UserRecord;
    fn deref(&self) -> &UserRecord {
        &self.0
    }
}

impl DerefMut for SecretRecord {
    fn deref_mut(&mut self) -> &mut UserRecord {
        &mut self.0
    }
}

impl Drop for SecretRecord {
    fn drop(&mut self) {
        for s in self.0.password.iter_mut().chain(&mut self.0.token_pin) {
            erase_string(s);
        }
        if let Some(secret) = self.0.json.get_mut("secret") {
            erase_json(secret);
        }
    }
}
