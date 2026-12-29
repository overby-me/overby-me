//! `src/cryptenroll/cryptenroll-wipe.c`

use std::collections::BTreeSet;

use sd_basic::log::{LOG_DEBUG, LOG_NOTICE};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_full, log_info, log_warning_errno,
};
use sd_shared::cryptsetup_util::{CRYPT_LUKS2, CryptDevice};
use sd_shared::log_error_synthetic;

use crate::context::{EnrollContext, EnrollType, WipeScope};
use crate::cryptenroll_list::{active_slots, token_keyslots, token_type, tokens};

type Slots = BTreeSet<i32>;

/// The slots that the empty passphrase is for.
fn find_empty_passphrase_slots(cd: &CryptDevice, wipe: &mut Slots, keep: &Slots) -> Result {
    cd.volume_key_size()
        .inspect_err(|_| log_error!("Failed to determine LUKS volume key size"))?;
    for slot in active_slots(cd) {
        if keep.contains(&slot) || wipe.contains(&slot) {
            continue;
        }
        match cd.volume_key_get(slot, b"") {
            Ok((slot, _)) => {
                wipe.insert(slot);
            }
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to acquire volume key from slot {slot} with empty password, ignoring"
                );
            }
        }
    }
    Ok(())
}

fn find_slots_by_mask(cd: &CryptDevice, wipe: &mut Slots, keep: &Slots, mask: u32) {
    if mask == 0 {
        return;
    }
    let passwords = mask & EnrollType::Password.bit() != 0;
    let mut listed = Slots::new();
    for (_, v) in tokens(cd) {
        let Some(kind) = token_type(&v).map(EnrollType::from_luks2_token_type) else {
            continue;
        };
        let slots = token_keyslots(&v).unwrap_or_default();
        if kind.is_some_and(|t| mask & t.bit() != 0) {
            wipe.extend(slots);
        } else {
            listed.extend(slots);
        }
    }
    // Passwords are what no token claims.
    if passwords {
        let password = |slot: &i32| !keep.contains(slot) && !listed.contains(slot);
        wipe.extend(active_slots(cd).filter(password));
    }
}

/// The tokens to remove with the slots. Other slots of such a token go as well, but a token with a slot to keep stays,
/// and so do all its slots.
fn find_slot_tokens(cd: &CryptDevice, wipe: &mut Slots, keep: &mut Slots) -> BTreeSet<i32> {
    let mut wipe_tokens = BTreeSet::new();
    for (token, v) in tokens(cd) {
        let Some(slots) = token_keyslots(&v) else {
            continue;
        };
        let shall_wipe =
            !slots.iter().any(|s| keep.contains(s)) && slots.iter().any(|s| wipe.contains(s));
        if shall_wipe {
            wipe.extend(slots);
            wipe_tokens.insert(token);
        } else {
            keep.extend(slots);
        }
    }
    wipe_tokens
}

/// Removes what `c` selects, with the tokens, and returns the slots that are gone. Fails with `EPERM` if none would be
/// left.
pub fn wipe_slots(c: &EnrollContext, cd: &CryptDevice) -> Result<Vec<i32>> {
    if !c.wipe_requested() {
        return Ok(Vec::new());
    }

    let mut keep: Slots = c.wipe_except_slot.into_iter().collect();
    let slot_max = cd.keyslot_max(CRYPT_LUKS2);
    if let Some(slot) = c.wipe_slots.iter().find(|s| **s >= slot_max) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Slot index {slot} out of range."
        ));
    }
    let mut wipe: Slots = c.wipe_slots.iter().copied().collect();
    match c.wipe_slots_scope {
        WipeScope::Explicit => {}
        WipeScope::All => wipe.extend(active_slots(cd).filter(|s| !keep.contains(s))),
        WipeScope::EmptyPassphrase => find_empty_passphrase_slots(cd, &mut wipe, &keep)?,
    }
    find_slots_by_mask(cd, &mut wipe, &keep, c.wipe_slots_mask);
    let wipe_tokens = find_slot_tokens(cd, &mut wipe, &mut keep);

    // A slot in both sets stays: what was just enrolled may be of the type that all slots are wiped of.
    wipe.retain(|s| !keep.contains(s));
    if active_slots(cd).all(|s| wipe.contains(&s)) {
        return Err(log_error_synthetic!(
            Errno::EPERM,
            "Wipe operation would leave no valid slots around, can't allow that, sorry."
        ));
    }
    if wipe.is_empty() && wipe_tokens.is_empty() {
        let level = if c.wipe_except_slot.is_none() {
            LOG_NOTICE
        } else {
            LOG_DEBUG
        };
        log_full!(level, "No slots to remove selected.");
        return Ok(Vec::new());
    }
    wipe.iter()
        .for_each(|s| log_debug!("Going to wipe slot {s}."));
    wipe_tokens
        .iter()
        .for_each(|t| log_debug!("Going to wipe token {t}."));

    let mut wiped = Vec::new();
    let mut ret = Ok(());
    for slot in wipe.into_iter().rev() {
        match cd.keyslot_destroy(slot) {
            Ok(()) => {
                log_info!("Wiped slot {slot}.");
                wiped.push(slot);
            }
            Err(e) => {
                if e == Errno::ENOENT {
                    sd_basic::log_warning_errno_field!(
                        Errno::ENOENT,
                        "Failed to wipe non-existent slot {slot}, continuing."
                    );
                } else {
                    log_warning_errno!(e, "Failed to wipe slot {slot}, continuing");
                }
                ret = ret.and(Err(e));
            }
        }
    }
    for token in wipe_tokens.into_iter().rev() {
        if let Err(e) = cd.token_json_set(token, None) {
            log_warning_errno!(e, "Failed to wipe token {token}, continuing");
            ret = ret.and(Err(e));
        }
    }
    wiped.reverse();
    ret.map(|()| wiped)
}
