//! Tokens in the header, which say where a passphrase comes from: `lib/luks2/luks2_token.c`.

use std::collections::BTreeSet;
use std::ffi::{c_int, c_void};
use std::ptr::null_mut;

use sd_basic::{Errno, Result, log_debug};
use serde_json::Value;

use super::keyslot::Opened;
use super::metadata::{
    PRIORITY_IGNORE, PRIORITY_NORMAL, PRIORITY_PREFER, Requirements, TOKENS_MAX,
};
use super::{Luks2, validate};
use crate::json;
use crate::token;
use sd_crypt::params::*;

/// What a caller has to know most: he can do something about a missing PIN, or plug in a device. `None` for an error after which no other
/// token is tried.
fn rank(e: Errno) -> Option<u32> {
    match e {
        Errno::ENOENT => Some(0),
        Errno::EPERM => Some(1),
        Errno::EAGAIN => Some(2),
        Errno::ENOANO => Some(3),
        _ => None,
    }
}

/// What to try
struct Search<'a> {
    kind: Option<&'a str>,
    pin: Option<&'a [u8]>,
    usrptr: *mut c_void,
    segment: u32,
}

impl Luks2 {
    /// The type of a token, if there is one with this number
    pub fn token_type(&self, token: c_int) -> Option<&str> {
        let token = self.metadata().get("tokens", u32::try_from(token).ok()?)?;
        json::string(token, "type").ok()
    }

    /// `EINVAL` if there is none.
    pub fn token_json(&self, token: c_int) -> Result<String> {
        let id = u32::try_from(token).map_err(|_e| Errno::EINVAL)?;
        let token = self.metadata().get("tokens", id).ok_or(Errno::EINVAL)?;
        serde_json::to_string(token).map_err(|_e| Errno::EINVAL)
    }

    /// `LUKS2_token_create()`: returns the number, a free one for [`CRYPT_ANY_TOKEN`]. Without a text the token is removed.
    pub fn set_token(&mut self, token: c_int, text: Option<&str>) -> Result<u32> {
        self.check_requirements(Requirements::OPAL | Requirements::INLINE_HW_TAGS)?;
        let id = if token == CRYPT_ANY_TOKEN {
            text.and_then(|_| self.metadata().free_token())
        } else {
            u32::try_from(token).ok().filter(|t| *t < TOKENS_MAX)
        };
        let id = id.ok_or(Errno::EINVAL)?;
        let Some(text) = text else {
            self.change(|m| m.remove("tokens", id))?;
            return Ok(id);
        };
        let bad = |e: json::Fault| {
            log_debug!("The token is not valid: {e}.");
            Errno::EINVAL
        };
        let (value, _) = json::parse_prefix(text.as_bytes()).map_err(bad)?;
        let object = value.as_object().ok_or(Errno::EINVAL)?;
        validate::token(self.metadata().root(), object).map_err(bad)?;
        token::validate(json::string(object, "type").map_err(bad)?, text)?;
        self.change(|m| {
            m.insert("tokens", id, Value::clone(&value))?;
            if m.fits() {
                return Ok(());
            }
            log_debug!("Not enough space in header json area for new token.");
            Err(Errno::ENOSPC)
        })?;
        Ok(id)
    }

    pub fn assign_token(&mut self, token: c_int, slot: c_int, there: bool) -> Result {
        self.check_requirements(Requirements::OPAL | Requirements::INLINE_HW_TAGS)?;
        let number = |n: c_int| u32::try_from(n).map_err(|_e| Errno::EINVAL);
        let (token, slot) = (number(token)?, number(slot)?);
        self.change(|m| m.assign_token(token, slot, there))
    }

    /// `token_is_usable()` for the slots of a token: those that have a key for the volume and at least this priority
    fn slots_of_token(&self, token: u32, segment: u32, priority: i64) -> Result<Vec<u32>> {
        let m = self.metadata();
        let slots = m
            .get("tokens", token)
            .and_then(|t| t.get("keyslots")?.as_array());
        let slots = slots
            .into_iter()
            .flatten()
            .filter_map(|s| json::id(s.as_str()?));
        let mut usable = Vec::new();
        for slot in slots {
            if m.priority(slot).ok_or(Errno::EINVAL)? >= priority
                && m.slot_is_for(slot, Some(segment))
            {
                usable.push(slot);
            }
        }
        Ok(usable)
    }

    /// One token: its passphrase, and the first slot that it opens.
    fn try_token(&self, id: u32, s: &Search<'_>, priority: i64) -> Result<Opened> {
        let kind = self.token_type(id.cast_signed()).ok_or(Errno::EINVAL)?;
        if s.kind.is_some_and(|k| k != kind) {
            return Err(Errno::ENOENT);
        }
        if self.slots_of_token(id, s.segment, priority)?.is_empty() {
            log_debug!(
                "Token {id} unusable for segment {} with desired keyslot priority {priority}.",
                s.segment
            );
            return Err(Errno::ENOENT);
        }
        let text = self.token_json(id.cast_signed())?;
        // SAFETY: whoever has made the search has promised what is needed for this.
        let passphrase = unsafe { token::open(id.cast_signed(), kind, &text, s.pin, s.usrptr) }?;
        let mut result = Errno::ENOENT;
        for priority in (priority..=PRIORITY_PREFER).rev() {
            for slot in self.slots_of_token(id, s.segment, priority)? {
                log_debug!("Trying to open keyslot {slot} with token {id} (type {kind}).");
                match self.open_for(slot.cast_signed(), &passphrase, s.segment) {
                    Err(Errno::EPERM) => result = Errno::EPERM,
                    Err(Errno::ENOENT) => {}
                    r => return r,
                }
            }
        }
        Err(result)
    }

    /// `LUKS2_token_unlock_key()`: [`Self::open()`] with the passphrase of a token, or of any one if it is [`CRYPT_ANY_TOKEN`]. `ENOANO` if one
    /// wants a PIN, or another one, `EAGAIN` if one waits for its device, `EPERM` if a passphrase was wrong, and `ENOENT` if there was
    /// nothing to try.
    ///
    /// # Safety
    /// `usrptr` is what the plugin for this type expects, or NULL.
    pub unsafe fn open_by_token(
        &self,
        token: c_int,
        kind: Option<&str>,
        pin: Option<&[u8]>,
        usrptr: *mut c_void,
    ) -> Result<Opened> {
        let (segment, _) = self.metadata().default_segment().ok_or(Errno::EINVAL)?;
        // SAFETY: as the caller says.
        unsafe { self.open_by_token_for(segment, token, kind, pin, usrptr) }
    }

    /// The same for a segment that may be one of a reencryption
    ///
    /// # Safety
    /// `usrptr` is what the plugin for this type expects, or NULL.
    pub unsafe fn open_by_token_for(
        &self,
        segment: u32,
        token: c_int,
        kind: Option<&str>,
        pin: Option<&[u8]>,
        usrptr: *mut c_void,
    ) -> Result<Opened> {
        let m = self.metadata();
        let ids: Vec<u32> = m.all("tokens").map(|(id, _)| id).collect();
        let any = token == CRYPT_ANY_TOKEN;
        let search = Search {
            kind,
            pin,
            // It is meant for one plugin, and any may be called without a type.
            usrptr: if any && kind.is_none() {
                null_mut()
            } else {
                usrptr
            },
            segment,
        };
        if !any {
            let id = u32::try_from(token).ok().filter(|t| *t < TOKENS_MAX);
            let id = id.ok_or(Errno::EINVAL)?;
            if !ids.contains(&id) {
                return Err(Errno::ENOENT);
            }
            return self.try_token(id, &search, PRIORITY_IGNORE);
        }
        let mut result = Errno::ENOENT;
        // Nobody is asked a second time for a PIN.
        let mut blocked = BTreeSet::new();
        for priority in [PRIORITY_PREFER, PRIORITY_NORMAL] {
            for id in &ids {
                if blocked.contains(id) {
                    continue;
                }
                let e = match self.try_token(*id, &search, priority) {
                    Ok(opened) => return Ok(opened),
                    Err(e) => e,
                };
                if e == Errno::ENOANO {
                    blocked.insert(*id);
                }
                let new = rank(e).ok_or(e)?;
                if rank(result).is_none_or(|old| new > old) {
                    result = e;
                }
            }
        }
        Err(result)
    }
}
