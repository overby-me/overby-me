// SPDX-License-Identifier: LGPL-2.1-or-later

//! `src/udev/udev-builtin-keyboard.c`

use std::ffi::CString;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use nix::fcntl::OFlag;
use sd_basic::errno::errno_is_device_absent_or_empty;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::parse_util::{safe_atoi, safe_atou, safe_atou_full};
use sd_basic::{Errno, Result};
use sd_device::{
    Device, log_device_debug, log_device_error, log_device_error_errno,
    log_device_error_errno_field, log_device_full_errno, log_device_warning,
    log_device_warning_errno,
};

use crate::udev_builtin::UdevBuiltin;
use crate::udev_def::EventMode;
use crate::udev_event::UdevEvent;

mod keys;

use keys::KEYS;

const EV_ABS: u32 = 0x03;

const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

/// `struct input_absinfo`
#[repr(C)]
#[derive(Default)]
struct InputAbsinfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

/// `_IOC(dir, 'E', nr, sizeof(T))`, where a number that is too large changes the rest, as it does in C.
fn input_ioctl<T>(fd: BorrowedFd, dir: u32, nr: u32, arg: &mut T) -> Result {
    let request = dir << 30 | (size_of::<T>() as u32) << 16 | u32::from(b'E') << 8 | nr;
    // SAFETY: the argument has the size that is part of the request.
    Errno::result(unsafe {
        libc::ioctl(
            fd.as_raw_fd(),
            libc::Ioctl::from(request),
            std::ptr::from_mut(arg),
        )
    })
    .map(drop)
}

fn keyboard_lookup_key(name: &str) -> Option<u32> {
    let find = |name: &str| {
        KEYS.binary_search_by_key(&name, |k| k.0)
            .ok()
            .map(|i| KEYS[i].1.into())
    };
    find(name).or_else(|| find(&format!("key_{name}")))
}

fn install_force_release(dev: &Device, release: &[u32]) -> Result {
    let atkbd = dev
        .parent_with_subsystem_devtype("serio", None)
        .map_err(|e| log_device_error_errno!(dev, e, "Failed to get serio parent"))?;
    let mut codes = atkbd
        .sysattr_safe_string("force_release")
        .map_err(|e| log_device_error_errno!(&atkbd, e, "Failed to get force-release attribute"))?;
    for code in release {
        codes += &format!(",{code}");
    }

    log_device_debug!(
        &atkbd,
        "keyboard: updating force-release list with '{codes}'"
    );
    atkbd
        .set_sysattr_value("force_release", Some(&codes))
        .map_err(|e| log_device_error_errno!(&atkbd, e, "Failed to set force-release attribute"))
}

fn map_keycode(dev: &Device, fd: BorrowedFd, scan: u32, keycode: &str) -> Result {
    let key = keyboard_lookup_key(keycode)
        .map_or_else(|| safe_atou(keycode), Ok)
        .map_err(|e| {
            log_device_error_errno!(dev, e, "Failed to parse key identifier '{keycode}'")
        })?;

    log_device_debug!(
        dev,
        "keyboard: mapping scan code {scan} ({scan:#x}) to key code {key} ({key:#x})"
    );
    // EVIOCSKEYCODE
    input_ioctl(fd, IOC_WRITE, 0x04, &mut [scan, key]).map_err(|e| {
        log_device_error_errno!(
            dev,
            e,
            "Failed to call EVIOCSKEYCODE with scan code {scan:#x}, and key code {key}"
        )
    })
}

/// Reads a number that ends with a colon, unless there is none. Returns what comes after it.
fn parse_token<'a>(current: Option<&'a str>, val: &mut i32) -> Option<&'a str> {
    let current = current?;
    let s = CString::new(current).ok()?;
    let mut next = std::ptr::null_mut();
    // SAFETY: strtol() stays within the string, and lets `next` point into it.
    let parsed = unsafe { libc::strtol(s.as_ptr(), &raw mut next, 0) };
    // SAFETY: both point into the same string.
    let len = unsafe { next.offset_from(s.as_ptr()) } as usize;
    let rest = &current[len..];
    if !rest.is_empty() && !rest.starts_with(':') {
        return None;
    }
    if len > 0 {
        *val = parsed as i32;
    }
    Some(rest.strip_prefix(':').unwrap_or(rest))
}

fn parse_abs_override(value: &str, absinfo: &mut InputAbsinfo) -> bool {
    [
        &mut absinfo.minimum,
        &mut absinfo.maximum,
        &mut absinfo.resolution,
        &mut absinfo.fuzz,
        &mut absinfo.flat,
    ]
    .into_iter()
    .fold(Some(value), parse_token)
    .is_some()
}

fn override_abs(dev: &Device, fd: BorrowedFd, evcode: u32, value: &str) -> Result {
    let mut absinfo = InputAbsinfo::default();
    // EVIOCGABS()
    input_ioctl(fd, IOC_READ, 0x40u32.wrapping_add(evcode), &mut absinfo).inspect_err(|e| {
        log_device_error_errno_field!(dev, e, "Failed to call EVIOCGABS");
    })?;

    if !parse_abs_override(value, &mut absinfo) {
        log_device_error!(dev, "Failed to parse EV_ABS override '{value}'");
        return Err(Errno::EINVAL);
    }

    let InputAbsinfo {
        minimum,
        maximum,
        resolution,
        fuzz,
        flat,
        ..
    } = absinfo;
    log_device_debug!(
        dev,
        "keyboard: {evcode:x} overridden with {minimum}/{maximum}/{resolution}/{fuzz}/{flat}"
    );
    // EVIOCSABS()
    input_ioctl(fd, IOC_WRITE, 0xc0u32.wrapping_add(evcode), &mut absinfo).inspect_err(|e| {
        log_device_error_errno_field!(dev, e, "Failed to call EVIOCSABS");
    })
}

fn set_trackpoint_sensitivity(dev: &Device, value: &str) -> Result {
    // The attribute belongs to the serio parent device.
    let pdev = dev
        .parent_with_subsystem_devtype("serio", None)
        .map_err(|e| log_device_error_errno!(dev, e, "Failed to get serio parent"))?;

    let val = safe_atoi(value).map_err(|e| {
        log_device_error_errno!(
            dev,
            e,
            "Failed to parse POINTINGSTICK_SENSITIVITY '{value}'"
        )
    })?;
    if !(0..=255).contains(&val) {
        log_device_error!(
            dev,
            "POINTINGSTICK_SENSITIVITY {val} outside range [0..255]"
        );
        return Err(Errno::ERANGE);
    }

    pdev.set_sysattr_value("sensitivity", Some(&val.to_string()))
        .map_err(|e| log_device_error_errno!(dev, e, "Failed to write 'sensitivity' attribute"))
}

/// The device node, opened when it is needed first.
struct Node<'a> {
    dev: &'a Device,
    name: String,
    fd: Option<OwnedFd>,
    has_abs: Option<bool>,
}

impl Node<'_> {
    /// None if the device is gone.
    fn open(&mut self) -> Result<Option<BorrowedFd<'_>>> {
        if self.fd.is_none() {
            let flags = OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY;
            match self.dev.open(flags) {
                Ok(fd) => self.fd = Some(fd),
                Err(e) => {
                    let ignore = errno_is_device_absent_or_empty(e);
                    log_device_full_errno!(
                        self.dev,
                        if ignore { LOG_DEBUG } else { LOG_WARNING },
                        e,
                        "Failed to open device '{}'{}",
                        self.name,
                        if ignore { ", ignoring" } else { "" }
                    );
                    return if ignore { Ok(None) } else { Err(e) };
                }
            }
        }
        Ok(self.fd.as_ref().map(AsFd::as_fd))
    }

    fn has_abs(&mut self) -> Result<bool> {
        if let Some(has_abs) = self.has_abs {
            return Ok(has_abs);
        }
        let Some(fd) = self.open()? else {
            return Ok(false);
        };
        let mut bits: libc::c_ulong = 0;
        // EVIOCGBIT(0)
        input_ioctl(fd, IOC_READ, 0x20, &mut bits).inspect_err(|e| {
            log_device_error_errno_field!(self.dev, e, "Failed to set EVIOCGBIT");
        })?;
        let has_abs = bits >> EV_ABS & 1 == 1;
        if !has_abs {
            log_device_warning!(
                self.dev,
                "EVDEV_ABS override set but no EV_ABS present on device"
            );
        }
        self.has_abs = Some(has_abs);
        Ok(has_abs)
    }
}

fn builtin_keyboard(event: &mut UdevEvent, _argv: &[String]) -> Result {
    let dev = &event.dev;
    if event.event_mode != EventMode::UdevWorker {
        log_device_debug!(
            dev,
            "Running in test mode, skipping execution of 'keyboard' builtin command."
        );
        return Ok(());
    }

    let name = dev
        .devname()
        .map_err(|e| log_device_error_errno!(dev, e, "Failed to get device name"))?;
    let mut node = Node {
        dev,
        name,
        fd: None,
        has_abs: None,
    };
    let mut release = Vec::new();

    for (key, value) in dev.properties() {
        if let Some(code) = key.strip_prefix("KEYBOARD_KEY_") {
            // KEYBOARD_KEY_<hex scan code>=<key identifier string>
            let scancode = match safe_atou_full(code, 16) {
                Ok(scancode) => scancode,
                Err(e) => {
                    log_device_warning_errno!(
                        dev,
                        e,
                        "Failed to parse scan code from \"{key}\", ignoring"
                    );
                    continue;
                }
            };

            // A leading '!' needs a force-release entry.
            let keycode = match value.strip_prefix('!') {
                Some(keycode) => {
                    if release.len() < 1023 {
                        release.push(scancode);
                    }
                    if keycode.is_empty() {
                        continue;
                    }
                    keycode
                }
                None => &value,
            };

            let Some(fd) = node.open()? else {
                return Ok(());
            };
            let _ = map_keycode(dev, fd, scancode, keycode);
        } else if let Some(code) = key.strip_prefix("EVDEV_ABS_") {
            // EVDEV_ABS_<EV_ABS code>=<min>:<max>:<res>:<fuzz>:<flat>
            let evcode = match safe_atou_full(code, 16) {
                Ok(evcode) => evcode,
                Err(e) => {
                    log_device_warning_errno!(
                        dev,
                        e,
                        "Failed to parse EV_ABS code from \"{key}\", ignoring"
                    );
                    continue;
                }
            };

            if node.open()?.is_none() {
                return Ok(());
            }
            if node.has_abs()?
                && let Some(fd) = node.open()?
            {
                let _ = override_abs(dev, fd, evcode, &value);
            }
        } else if key == "POINTINGSTICK_SENSITIVITY" {
            let _ = set_trackpoint_sensitivity(dev, &value);
        }
    }

    if !release.is_empty() {
        let _ = install_force_release(dev, &release);
    }
    Ok(())
}

pub const UDEV_BUILTIN_KEYBOARD: UdevBuiltin = UdevBuiltin {
    name: "keyboard",
    cmd: builtin_keyboard,
    help: "Keyboard scancode mapping and touchpad/pointingstick characteristics",
    init: None,
    exit: None,
    should_reload: None,
    run_once: false,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_names() {
        assert!(KEYS.is_sorted_by_key(|k| k.0));
        for (name, code) in [
            ("leftctrl", Some(29)),
            ("key_leftctrl", Some(29)),
            ("btn_left", Some(0x110)),
            // An alias
            ("btn_a", Some(0x130)),
            ("hanguel", Some(122)),
            ("left", Some(105)),
            ("key_max", None),
            ("btn_mouse", None),
            ("LEFTCTRL", None),
            ("key_key_left", None),
            ("", None),
        ] {
            assert_eq!(keyboard_lookup_key(name), code, "{name}");
        }
    }

    #[test]
    fn abs_override() {
        let parse = |value| {
            let mut i = InputAbsinfo {
                minimum: 1,
                maximum: 2,
                resolution: 3,
                fuzz: 4,
                flat: 5,
                value: 6,
            };
            parse_abs_override(value, &mut i).then_some([
                i.minimum,
                i.maximum,
                i.resolution,
                i.fuzz,
                i.flat,
            ])
        };
        assert_eq!(parse("::41:8:0"), Some([1, 2, 41, 8, 0]));
        assert_eq!(parse("-1024:0x400:010"), Some([-1024, 1024, 8, 4, 5]));
        assert_eq!(parse(""), Some([1, 2, 3, 4, 5]));
        assert_eq!(parse("::::7:9"), Some([1, 2, 3, 4, 7]));
        assert_eq!(parse("1:x"), None);
        assert_eq!(parse("1 :2"), None);
    }

    #[test]
    fn layout() {
        assert_eq!(size_of::<InputAbsinfo>(), 24);
    }
}
