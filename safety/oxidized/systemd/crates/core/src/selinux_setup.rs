//! `src/core/selinux-setup.c`: loads the policy, in the first PID 1 that finds one.

use std::ffi::c_int;

use nix::unistd::{AccessFlags, access};
use sd_basic::config::SYSTEMD_BINARY_PATH;
use sd_basic::initrd_util::in_initrd;
use sd_basic::log::{LOG_DEBUG, LOG_EMERG, log_close, log_open};
use sd_basic::sd_messages::SD_MESSAGE_SELINUX_FAILED;
use sd_basic::selinux_util::{
    dlopen_libselinux, mac_selinux_disable_logging, mac_selinux_get_create_label_from_exe,
    mac_selinux_retest,
};
use sd_basic::string_util::yes_no;
use sd_basic::time::{format_timespan, now};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_info, log_notice, log_struct, log_warning_errno,
};

/// Returns whether a policy was loaded.
pub fn mac_selinux_setup() -> Result<bool> {
    let Ok(lib) = dlopen_libselinux(LOG_DEBUG) else {
        return Ok(false);
    };
    mac_selinux_disable_logging();

    // The initrd need not have a policy. The real system looks below whether one is loaded already.
    let path = lib.selinux_path();
    if in_initrd()
        && let Err(e) = access(path.as_str(), AccessFlags::F_OK)
    {
        if e != Errno::ENOENT {
            log_warning_errno!(e, "Unable to check if {path} exists, assuming it does not");
        }
        return Ok(false);
    }

    // The file in /proc that this reads can belong to another security module, which leaves it empty.
    let mut initialized = false;
    match lib.getcon() {
        Err(e) => {
            log_debug_errno!(
                e,
                "getcon_raw() failed, assuming SELinux is not initialized"
            );
        }
        Ok(Some(con)) => {
            initialized = con != "kernel";
            log_debug!("SELinux already initialized: {}", yes_no(initialized));
        }
        Ok(None) => {}
    }

    // Nothing may be open while the policy is loaded and the context changes.
    log_close();

    let before_load = now(libc::CLOCK_MONOTONIC);
    let mut enforce: c_int = 0;
    // SAFETY: the pointer is valid for the call. There is no useful errno.
    if unsafe { (lib.selinux_init_load_policy)(&raw mut enforce) } == 0 {
        mac_selinux_retest();

        match mac_selinux_get_create_label_from_exe(SYSTEMD_BINARY_PATH) {
            Err(e) => {
                let _ = log_open();
                log_warning_errno!(e, "Failed to compute init label, ignoring");
            }
            Ok(label) => {
                let r = lib.setcon(&label);
                let _ = log_open();
                match r {
                    Err(e) => {
                        log_warning_errno!(
                            e,
                            "Failed to transition into init label '{label}', ignoring"
                        );
                    }
                    Ok(()) => {
                        log_debug!("Successfully switched to calculated init label '{label}'.");
                    }
                }
            }
        }

        let duration = now(libc::CLOCK_MONOTONIC).saturating_sub(before_load);
        log_info!(
            "Successfully loaded SELinux policy in {}.",
            format_timespan(duration, 0)
        );
        return Ok(true);
    }

    let _ = log_open();
    if enforce > 0 {
        if !initialized {
            log_struct!(
                LOG_EMERG,
                ["MESSAGE_ID" => SD_MESSAGE_SELINUX_FAILED],
                "Failed to load SELinux policy."
            );
            return Err(Errno::EIO);
        }
        log_notice!("Failed to load new SELinux policy. Continuing with old policy.");
    } else {
        log_debug!("Unable to load SELinux policy. Ignoring.");
    }
    Ok(false)
}
