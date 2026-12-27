//! The part of `src/shared/udev-util.c` that is about devices.

use std::sync::atomic::{AtomicI8, Ordering};

use sd_basic::errno::errno_of;
use sd_basic::id128::Id128;
use sd_basic::log::{LOG_DEBUG, log_enabled};
use sd_basic::stat_util::path_is_read_only_fs;
use sd_basic::string_util::strna;
use sd_basic::utf8::utf8_encoded_valid_unichar;
use sd_basic::{Errno, Result};

use crate::{Device, DeviceAction};

impl Device {
    /// Whether udevd is about to rename the network interface.
    pub fn is_renaming(&self) -> Result<bool> {
        match self.property_bool("ID_RENAMING") {
            Err(Errno::ENOENT) => Ok(false),
            r => r,
        }
    }

    /// Whether udevd is done with the device. A database entry alone does not
    /// say that: programs that rules asked for may still be running.
    pub fn is_processed(&self) -> Result<bool> {
        if !self.is_initialized()? {
            return Ok(false);
        }
        match self.property_bool("ID_PROCESSING") {
            Err(Errno::ENOENT) => Ok(true),
            r => r.map(|processing| !processing),
        }
    }

    /// `device_for_action()`: whether this came with such a uevent.
    pub fn is_for_action(&self, action: DeviceAction) -> bool {
        self.action() == Ok(action)
    }

    fn first_property(&self, keys: [&str; 2]) -> Result<String> {
        match self.property_value(keys[0]) {
            Err(Errno::ENOENT) => self.property_value(keys[1]),
            r => r,
        }
    }

    pub fn vendor_string(&self) -> Result<String> {
        self.first_property(["ID_VENDOR_FROM_DATABASE", "ID_VENDOR"])
    }

    pub fn model_string(&self) -> Result<String> {
        self.first_property(["ID_MODEL_FROM_DATABASE", "ID_MODEL"])
    }
}

pub fn log_device_uevent(device: &Device, s: &str) {
    if !log_enabled(LOG_DEBUG) {
        return;
    }
    let event_id = device.trigger_uuid().unwrap_or(Id128::NULL);
    let uuid = if event_id.is_null() {
        String::new()
    } else {
        format!(", UUID={}", event_id.to_uuid_string())
    };
    log_device_debug!(
        device,
        "{s}{}(SEQNUM={}, ACTION={}{uuid})",
        if s.is_empty() { "" } else { " " },
        device.seqnum().unwrap_or(0),
        strna(device.action().ok().map(DeviceAction::as_str)),
    );
}

/// -1 if not known.
static CACHED_UDEV_AVAILABILITY: AtomicI8 = AtomicI8::new(-1);

pub fn reset_cached_udev_availability() {
    CACHED_UDEV_AVAILABILITY.store(-1, Ordering::Relaxed);
}

/// Udevd only runs if /sys is writable, which it is not in containers.
pub fn udev_available() -> bool {
    match CACHED_UDEV_AVAILABILITY.load(Ordering::Relaxed) {
        -1 => {
            let available = path_is_read_only_fs("/sys/") != Ok(true);
            CACHED_UDEV_AVAILABILITY.store(available.into(), Ordering::Relaxed);
            available
        }
        cached => cached > 0,
    }
}

pub fn udev_queue_is_empty() -> Result<bool> {
    match std::fs::symlink_metadata("/run/udev/queue") {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(errno_of(&e)),
    }
}

fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t'..=b'\r')
}

/// Copies up to `len` bytes without whitespace at the start and at the end,
/// and with an underscore for every run of whitespace in between.
pub fn udev_replace_whitespace(s: &[u8], len: usize) -> Vec<u8> {
    let s = &s[..s.iter().position(|b| *b == 0).unwrap_or(s.len()).min(len)];
    let start = s
        .iter()
        .position(|b| !b" \t\n\r".contains(b))
        .unwrap_or(s.len());
    let mut to = Vec::new();
    let mut space = false;
    for b in &s[start..] {
        if to.len() >= len {
            break;
        }
        if is_space(*b) {
            space = true;
            continue;
        }
        if std::mem::take(&mut space) {
            if to.len() + 1 >= len {
                break;
            }
            to.push(b'_');
        }
        to.push(*b);
    }
    to
}

/// `allow_listed_char_for_devnode()`
fn is_allowed_in_devnode(b: u8, additional: &str) -> bool {
    b.is_ascii_alphanumeric()
        || b"#+-.:=@_".contains(&b)
        || (b != 0 && additional.as_bytes().contains(&b))
}

/// Replaces everything by underscores that is neither allowed, nor UTF-8, nor
/// escaped as `\x..`. Returns how many characters that were.
pub fn udev_replace_chars(s: &mut [u8], allow: &str) -> usize {
    let (mut i, mut replaced) = (0, 0);
    while let Some(b) = s.get(i).copied().filter(|b| *b != 0) {
        if is_allowed_in_devnode(b, allow) {
            i += 1;
        } else if b == b'\\' && s.get(i + 1) == Some(&b'x') {
            i += 2;
        } else if let Ok(len @ 2..) = utf8_encoded_valid_unichar(&s[i..]) {
            i += len;
        } else {
            s[i] = if is_space(b) && allow.contains(' ') {
                b' '
            } else {
                b'_'
            };
            i += 1;
            replaced += 1;
        }
    }
    replaced
}
