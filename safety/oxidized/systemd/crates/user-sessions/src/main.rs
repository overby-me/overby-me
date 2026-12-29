//! systemd-user-sessions: `src/user-sessions/user-sessions.c`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
}

use std::ffi::OsString;
use std::process::ExitCode;

use nix::sys::stat::{Mode, umask};
use sd_basic::fs_util::unlink_or_warn;
use sd_basic::label_util::mac_init;
use sd_basic::reboot_util::create_shutdown_run_nologin_or_warn;
use sd_basic::{Errno, Result};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};

#[expect(
    clippy::needless_pass_by_value,
    reason = "main_function() hands over the arguments"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    let [_, verb] = &argv[..] else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "This program requires one argument."
        ));
    };
    log_setup();
    umask(Mode::from_bits_truncate(0o022));
    mac_init()?;

    // /etc/nologin is not ours, but the administrator's.
    match verb.to_str() {
        Some("start") => unlink_or_warn("/run/nologin")?,
        Some("stop") => create_shutdown_run_nologin_or_warn()?,
        _ => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Unknown verb '{}'.",
                verb.to_string_lossy()
            ));
        }
    }
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
