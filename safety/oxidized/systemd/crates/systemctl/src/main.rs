//! systemctl, a port of upstream's `src/systemctl`: the client of the service manager, and halt,
//! poweroff, reboot and shutdown for those who are used to them.

// The log macros are called for their effect, and evaluate to the error they were given.
#![allow(clippy::manual_inspect)]

#[macro_use(eprintln, print, println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
    suggested: "libcrypto.so.4", "libcryptsetup.so.12";
}

mod add_dependency;
mod cancel_job;
mod clean_or_freeze;
mod compat_halt;
mod compat_shutdown;
mod daemon_reload;
mod edit;
mod enable;
mod is_active;
mod is_enabled;
mod is_system_running;
mod kexec;
mod kill;
mod list_dependencies;
mod list_jobs;
mod list_machines;
mod list_unit_files;
mod list_units;
mod log_setting;
mod logind;
mod mount;
mod preset_all;
mod reset_failed;
mod service_watchdogs;
mod set_default;
mod set_environment;
mod set_property;
mod show;
mod start_special;
mod start_unit;
mod switch_root;
mod systemctl;
mod trivial_method;
mod util;
mod whoami;

#[cfg(test)]
#[path = "tests/fuzz.rs"]
mod fuzz_tests;

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::ask_password_agent::ask_password_agent_close;
use sd_basic::glyph_util::{Glyph, optional_glyph};
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::polkit_agent::polkit_agent_close;
use sd_basic::stat_util::proc_mounted;
use sd_basic::virt::running_in_chroot;
use sd_basic::{Result, log_full, log_info};
use sd_dissect::dissect_image::{DissectImageFlags, mount_image_privately_interactively};
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};

use crate::systemctl::{Action, Context};

fn run_action(c: &mut Context, argv: Vec<OsString>) -> Result<i32> {
    let Some(args) = systemctl::systemctl_dispatch_parse_argv(c, argv, 0)? else {
        return Ok(0);
    };

    if proc_mounted() == Ok(false) {
        log_full!(
            if c.no_warn { LOG_DEBUG } else { LOG_WARNING },
            "{}{}/proc/ is not mounted. This is not a supported mode of operation. Please fix\n\
             your invocation environment to mount /proc/ and /sys/ properly. Proceeding anyway.\n\
             Your mileage may vary.",
            optional_glyph(Glyph::WarningSign),
            optional_glyph(Glyph::Space)
        );
    }

    if c.action != Action::Systemctl && running_in_chroot().unwrap_or(false) {
        if !c.quiet {
            log_info!("Running in chroot, ignoring request.");
        }
        return Ok(0);
    }

    // The image is there as long as the device is. It is mounted in a namespace of our own.
    let mut _device = None;
    if let Some(image) = &c.image {
        let flags = DissectImageFlags::GENERIC_ROOT
            | DissectImageFlags::REQUIRE_ROOT
            | DissectImageFlags::RELAX_VAR_CHECK
            | DissectImageFlags::VALIDATE_OS
            | DissectImageFlags::ALLOW_USERSPACE_VERITY;
        let (directory, _, device) =
            mount_image_privately_interactively(image, c.image_policy.as_ref(), flags)?;
        c.root = Some(directory);
        _device = Some(device);
    }

    match c.action {
        Action::Systemctl => systemctl::systemctl_main(c, &args),
        Action::CancelShutdown => logind::logind_cancel_shutdown(c).map(|()| 0),
        Action::ShowShutdown | Action::SystemctlShowShutdown => {
            logind::logind_show_shutdown(c).map(|()| 0)
        }
        _ => compat_halt::halt_main(c),
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    // SAFETY: there is only this thread.
    unsafe { libc::setlocale(libc::LC_ALL, c"".as_ptr()) };
    log_setup();

    let mut c = Context::default();
    let r = run_action(&mut c, argv);
    c.release_busses();
    ask_password_agent_close();
    polkit_agent_close();
    r
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
