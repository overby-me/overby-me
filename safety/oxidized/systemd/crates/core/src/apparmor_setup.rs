//! `src/core/apparmor-setup.c`: loads profiles that somebody has compiled for this kernel before any service runs, and puts PID 1 into its own.

use std::ffi::CStr;

use sd_basic::apparmor_util::{dlopen_libapparmor, mac_apparmor_use};
use sd_basic::fileio::read_one_line_file;
use sd_basic::log::LOG_DEBUG;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno_field, log_info,
    log_warning, log_warning_errno,
};

const EARLY_POLICY: &CStr = c"/etc/apparmor/earlypolicy";

fn current_profile() -> Option<String> {
    // The first is only there for AppArmor. The other one belongs to whichever security module comes first.
    for file in [
        "/proc/self/attr/apparmor/current",
        "/proc/self/attr/current",
    ] {
        match read_one_line_file(file) {
            Ok(profile) => return Some(profile),
            Err(Errno::ENOENT) => {}
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to read current AppArmor profile from '{file}', ignoring"
                );
            }
        }
    }
    None
}

/// Never fails: a system without its profiles is better than none.
pub fn mac_apparmor_setup() -> Result {
    if !mac_apparmor_use() {
        log_debug!(
            "Skipping AppArmor initialization: not supported by the kernel, disabled, or libapparmor not installed."
        );
        return Ok(());
    }
    let lib = dlopen_libapparmor(LOG_DEBUG)?;

    let Some(profile) = current_profile() else {
        log_warning!("Failed to get the current AppArmor profile of our own process, ignoring.");
        return Ok(());
    };
    if profile != "unconfined" {
        log_debug!("We are already confined in an AppArmor profile.");
        return Ok(());
    }

    let features = match lib.features_from_kernel() {
        Ok(f) => f,
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to get the AppArmor feature set from the kernel, ignoring"
            );
            return Ok(());
        }
    };
    let directory = match features.policy_cache_dir(EARLY_POLICY) {
        Ok(d) => d,
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to get the path of the early AppArmor policy cache directory, ignoring"
            );
            return Ok(());
        }
    };
    let cache = match features.policy_cache(EARLY_POLICY) {
        Ok(c) => c,
        Err(e @ Errno::ENOENT) => {
            log_full_errno_field!(
                LOG_DEBUG,
                e,
                "The early AppArmor policy cache directory '{directory}' does not exist."
            );
            return Ok(());
        }
        Err(e) => {
            log_warning_errno!(e, "Failed to create a new AppArmor policy cache, ignoring");
            return Ok(());
        }
    };
    if let Err(e) = cache.replace_all() {
        log_warning_errno!(
            e,
            "Failed to load the profiles from the early AppArmor policy cache directory '{directory}', ignoring"
        );
        return Ok(());
    }
    log_info!(
        "Successfully loaded all binary profiles from AppArmor early policy cache ({directory})."
    );

    match lib.change_profile(c"systemd") {
        Ok(()) => log_info!("Changed to AppArmor profile systemd."),
        Err(e @ Errno::ENOENT) => {
            log_full_errno_field!(
                LOG_DEBUG,
                e,
                "Failed to change to AppArmor profile 'systemd'.\nPlease ensure that one of the binary profile files in policy cache directory '{directory}' contains a profile with that name."
            );
        }
        Err(e) => {
            log_error_errno!(e, "Failed to change to AppArmor profile 'systemd'");
        }
    }
    Ok(())
}
