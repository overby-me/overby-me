//! `src/basic/initrd-util.c`

use std::sync::atomic::{AtomicI8, Ordering};

use nix::unistd::{AccessFlags, access};

use crate::env_util::secure_getenv_bool;
use crate::{Errno, Result};

static SAVED_IN_INITRD: AtomicI8 = AtomicI8::new(-1);

/// Whether /etc/initrd-release exists, or what `$SYSTEMD_IN_INITRD` says. Remembered.
pub fn in_initrd() -> bool {
    let saved = SAVED_IN_INITRD.load(Ordering::Relaxed);
    if saved >= 0 {
        return saved > 0;
    }
    let b = secure_getenv_bool("SYSTEMD_IN_INITRD").unwrap_or_else(|e| {
        if e != Errno::ENXIO {
            crate::log_debug_errno!(e, "Failed to parse $SYSTEMD_IN_INITRD, ignoring");
        }
        match access("/etc/initrd-release", AccessFlags::F_OK) {
            Ok(()) => true,
            Err(e) => {
                if e != Errno::ENOENT {
                    crate::log_debug_errno!(
                        e,
                        "Failed to check if /etc/initrd-release exists, assuming it does not"
                    );
                }
                false
            }
        }
    });
    in_initrd_force(b);
    b
}

pub fn in_initrd_force(value: bool) {
    SAVED_IN_INITRD.store(value.into(), Ordering::Relaxed);
}

pub fn in_first_boot() -> Result<bool> {
    static FROM_ENVIRONMENT: AtomicI8 = AtomicI8::new(-1);
    let saved = FROM_ENVIRONMENT.load(Ordering::Relaxed);
    if saved >= 0 {
        return Ok(saved > 0);
    }
    match secure_getenv_bool("SYSTEMD_FIRST_BOOT") {
        Ok(b) => {
            FROM_ENVIRONMENT.store(b.into(), Ordering::Relaxed);
            return Ok(b);
        }
        Err(Errno::ENXIO) => {}
        Err(e) => {
            crate::log_debug_errno!(e, "Failed to parse $SYSTEMD_FIRST_BOOT, ignoring");
        }
    }
    // Never remember this one, others write the file to signal that the state changed.
    match access("/run/systemd/first-boot", AccessFlags::F_OK) {
        Ok(()) => Ok(true),
        Err(Errno::ENOENT) => Ok(false),
        Err(e) => Err(crate::log_debug_errno!(
            e,
            "Failed to check /run/systemd/first-boot"
        )),
    }
}
