//! systemd-system-update-generator: `src/system-update-generator/system-update-generator.c`
//!
//! The logic described in systemd.offline-updates(7).

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use nix::fcntl::AT_FDCWD;
use sd_basic::fs_util::access_nofollow;
use sd_basic::initrd_util::in_initrd;
use sd_basic::path_util::path_join;
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_parse, proc_cmdline_value_missing};
use sd_basic::special::SPECIAL_DEFAULT_TARGET;
use sd_basic::unit_file::runlevel_to_target;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_warning, log_warning_errno};
use sd_shared::generator::{SYSTEM_DATA_UNIT_DIR, generator_setup};
use sd_shared::main_func::main_function;

/// Returns whether there is an update.
fn generate_symlink(dest: &str) -> Result<bool> {
    for p in ["/system-update", "/etc/system-update"] {
        match access_nofollow(p, libc::F_OK) {
            Ok(()) => {}
            Err(Errno::ENOENT) => continue,
            Err(e) => {
                log_warning_errno!(e, "Failed to check if {p} symlink exists, ignoring");
                continue;
            }
        }
        let j = path_join(&[dest, SPECIAL_DEFAULT_TARGET]);
        let target = path_join(&[SYSTEM_DATA_UNIT_DIR, "system-update.target"]);
        nix::unistd::symlinkat(target.as_str(), AT_FDCWD, j.as_str())
            .map_err(|e| log_error_errno!(e, "Failed to create symlink {j}"))?;
        return Ok(true);
    }
    Ok(false)
}

/// What the command line says about the target takes precedence over our symlink.
fn warn_about_proc_cmdline_item(key: &str, value: Option<&str>) {
    if key == "systemd.unit" && !proc_cmdline_value_missing(key, value) {
        log_warning!(
            "Offline system update overridden by kernel command line systemd.unit= setting"
        );
    } else if value.is_none() && runlevel_to_target(key).is_some() {
        log_warning!(
            "Offline system update overridden by runlevel \"{key}\" on the kernel command line"
        );
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "main_function() hands over the arguments"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    let dest = generator_setup(&argv)?.early;
    if in_initrd() {
        log_debug!("Skipping generator, running in the initrd.");
        return Ok(0);
    }
    if !generate_symlink(&dest)? {
        return Ok(0);
    }
    let parsed = proc_cmdline_parse(
        |key: &str, value: Option<&str>| {
            warn_about_proc_cmdline_item(key, value);
            Ok(())
        },
        ProcCmdlineFlags::empty(),
    );
    if let Err(e) = parsed {
        log_warning_errno!(e, "Failed to parse kernel command line, ignoring");
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
