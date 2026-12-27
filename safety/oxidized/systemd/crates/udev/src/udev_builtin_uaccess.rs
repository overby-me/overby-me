//! `src/udev/udev-builtin-uaccess.c`: gives the user in front of the machine access to its devices.

use std::collections::BTreeSet;
use std::os::fd::AsFd;

use nix::fcntl::OFlag;
use nix::sys::stat::{Mode, umask};
use sd_basic::acl_util::devnode_acl;
use sd_basic::errno::errno_is_device_absent_or_empty;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_WARNING};
use sd_basic::login_util::logind_running;
use sd_basic::sd_login::{
    sd_get_sessions, sd_seat_get_active, sd_session_get_extra_device_access, sd_session_get_state,
    sd_session_get_uid,
};
use sd_basic::{Errno, Result};
use sd_device::{
    Device, log_device_debug, log_device_debug_errno, log_device_error_errno, log_device_full_errno,
};

use crate::udev_builtin::UdevBuiltin;
use crate::udev_def::EventMode;
use crate::udev_event::UdevEvent;

/// The user of a session that was granted access to devices with one of the tags of this one.
fn uid_with_extra_access(dev: &Device, session: &str) -> Option<libc::uid_t> {
    let failed = |e: Errno, what: &str| {
        log_device_debug_errno!(
            dev,
            e,
            "Failed to query {what} for session {session}, ignoring"
        );
    };
    let state = sd_session_get_state(Some(session))
        .map_err(|e| failed(e, "state"))
        .ok()?;
    if state == "closing" {
        return None;
    }
    let uid = sd_session_get_uid(Some(session))
        .map_err(|e| failed(e, "uid"))
        .ok()?;
    let extra = sd_session_get_extra_device_access(Some(session))
        .map_err(|e| failed(e, "extra device access"))
        .ok()?;
    extra
        .iter()
        .any(|id| dev.has_current_tag(&format!("xaccess-{id}")))
        .then_some(uid)
}

fn uids_with_access(dev: &Device) -> Result<BTreeSet<libc::uid_t>> {
    let mut uids = BTreeSet::new();
    if dev.has_tag("uaccess") {
        let seat = dev
            .seat()
            .map_err(|e| log_device_error_errno!(dev, e, "Failed to get seat"))?;
        match sd_seat_get_active(Some(&seat)) {
            // Nobody is there.
            Err(Errno::ENXIO | Errno::ENODATA) => {}
            Err(e) => {
                log_device_error_errno!(
                    dev,
                    e,
                    "Failed to determine active user on seat {seat}, ignoring"
                );
            }
            Ok((_, uid)) => uids.extend(uid),
        }
    }
    if dev.current_tags().iter().any(|t| t.starts_with("xaccess-")) {
        let sessions = sd_get_sessions()
            .map_err(|e| log_device_error_errno!(dev, e, "Failed to list sessions"))?;
        uids.extend(
            sessions
                .iter()
                .filter_map(|s| uid_with_extra_access(dev, s)),
        );
    }
    Ok(uids)
}

fn builtin_uaccess(event: &mut UdevEvent, _: &[String]) -> Result {
    let dev = &event.dev;
    if event.event_mode != EventMode::UdevWorker {
        log_device_debug!(
            dev,
            "Running in test mode, skipping execution of 'uaccess' builtin command."
        );
        return Ok(());
    }

    umask(Mode::from_bits_truncate(0o022));

    // The access lists are none of our business without systemd.
    if !logind_running() {
        return Ok(());
    }

    let fd = match dev.open(OFlag::O_CLOEXEC | OFlag::O_PATH) {
        Err(e) => {
            let ignore = errno_is_device_absent_or_empty(e);
            log_device_full_errno!(
                dev,
                if ignore { LOG_DEBUG } else { LOG_WARNING },
                e,
                "Failed to open device node{}",
                if ignore { ", ignoring" } else { "" }
            );
            return if ignore { Ok(()) } else { Err(e) };
        }
        Ok(fd) => fd,
    };

    let uids: Vec<_> = uids_with_access(dev)?.into_iter().collect();
    let level = |e| {
        if e == Errno::ENOENT {
            LOG_DEBUG
        } else {
            LOG_ERR
        }
    };
    devnode_acl(fd.as_fd(), &uids).inspect_err(|e| {
        log_device_full_errno!(dev, level(*e), *e, "Failed to apply ACL");
        // Rather nobody than the wrong ones.
        if let Err(e) = devnode_acl(fd.as_fd(), &[]) {
            log_device_full_errno!(dev, level(e), e, "Failed to flush ACLs");
        }
    })
}

pub const UDEV_BUILTIN_UACCESS: UdevBuiltin = UdevBuiltin {
    name: "uaccess",
    cmd: builtin_uaccess,
    help: "Manage device node user ACL",
    init: None,
    exit: None,
    should_reload: None,
    run_once: false,
};
