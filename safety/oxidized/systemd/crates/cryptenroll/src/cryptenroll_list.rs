//! `src/cryptenroll/cryptenroll-list.c`

use sd_basic::parse_util::safe_atoi;
use sd_basic::{Errno, Result, log_info, log_warning, log_warning_errno, log_warning_errno_field};
use sd_shared::cryptsetup_util::{CRYPT_LUKS2, CryptDevice, cryptsetup_get_token_as_json};
use sd_shared::format_table::{Cell, Table};
use sd_varlink::json::Value;

use crate::context::EnrollType;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EnrolledSlot {
    pub slot: i32,
    /// `None` for one that we do not know.
    pub kind: Option<EnrollType>,
    /// Several tokens claim it.
    pub conflict: bool,
}

pub fn active_slots(cd: &CryptDevice) -> impl Iterator<Item = i32> + '_ {
    (0..cd.keyslot_max(CRYPT_LUKS2)).filter(|slot| cd.keyslot_is_active(*slot))
}

/// The tokens that can be read, with their index. What is wrong with others is logged.
pub fn tokens(cd: &CryptDevice) -> impl Iterator<Item = (i32, Value)> + '_ {
    (0..cd.token_max(CRYPT_LUKS2)).filter_map(|token| {
        match cryptsetup_get_token_as_json(cd, token, None) {
            Ok(v) => Some((token, v)),
            Err(Errno::ENOENT | Errno::EINVAL) => None,
            Err(e) => {
                log_warning_errno!(e, "Failed to read JSON token data off disk, ignoring");
                None
            }
        }
    })
}

/// The type of a token.
pub fn token_type(v: &Value) -> Option<&str> {
    let t = v.get("type").and_then(Value::as_str);
    if t.is_none() {
        log_warning!("Token JSON data lacks type field, ignoring.");
    }
    t
}

/// The slots of a token.
pub fn token_keyslots(v: &Value) -> Option<Vec<i32>> {
    let Some(w) = v.get("keyslots").and_then(Value::as_array) else {
        log_warning!("Token JSON data lacks keyslots field, ignoring.");
        return None;
    };
    let slot = |z: &Value| {
        let Some(s) = z.as_str() else {
            log_warning!("Token JSON data's keyslot field is not an array of strings, ignoring.");
            return None;
        };
        safe_atoi(s)
            .inspect_err(|e| {
                log_warning_errno_field!(e, "Token JSON data's keyslot field is not an integer formatted as string, ignoring.");
            })
            .ok()
    };
    Some(w.iter().filter_map(slot).collect())
}

pub fn collect_enrolled_slots(cd: &CryptDevice) -> Vec<EnrolledSlot> {
    // A slot that no token claims has a password.
    let password = Some(EnrollType::Password);
    let mut slots: Vec<EnrolledSlot> = active_slots(cd)
        .map(|slot| EnrolledSlot {
            slot,
            kind: password,
            conflict: false,
        })
        .collect();

    for (_, v) in tokens(cd) {
        let Some(kind) = token_type(&v).map(EnrollType::from_luks2_token_type) else {
            continue;
        };
        for slot in token_keyslots(&v).unwrap_or_default() {
            let Some(s) = slots.iter_mut().find(|s| s.slot == slot) else {
                continue;
            };
            if s.kind != password {
                s.conflict = true;
            } else {
                s.kind = kind;
            }
        }
    }
    slots
}

pub fn list_enrolled(cd: &CryptDevice) -> Result {
    let mut t = Table::new(&["slot", "type"]);
    t.set_align_percent(0, 100);
    for s in collect_enrolled_slots(cd) {
        let kind = if s.conflict {
            "conflict"
        } else {
            s.kind.map_or("other", EnrollType::as_str)
        };
        t.add_many([Cell::int(s.slot), Cell::string(kind)]);
    }
    if t.is_empty() {
        log_info!("No slots found.");
        return Ok(());
    }
    t.print_or_warn()
}
