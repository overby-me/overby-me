//! systemd-xdg-autostart-condition: `src/xdg-autostart-generator/xdg-autostart-condition.c`
//!
//! The ExecCondition= of the units that systemd-xdg-autostart-generator makes. Whether to start one depends on the order of
//! the desktops in `$XDG_CURRENT_DESKTOP`, which is more than ConditionEnvironment= can check.

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::strv::{strv_contains, strv_split};
use sd_basic::{Errno, Result};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::main_function_with_positive_failure;

#[expect(
    clippy::needless_pass_by_value,
    reason = "the type that main_function_with_positive_failure() takes"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    let [_, only_show_in, not_show_in] = argv.as_slice() else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Wrong argument count. Expected the OnlyShowIn= and NotShowIn= sets, each colon separated."
        ));
    };
    let split = |s: &OsString| strv_split(&s.to_string_lossy(), Some(":"));
    let desktops = std::env::var_os("XDG_CURRENT_DESKTOP").map_or_else(Vec::new, |d| split(&d));
    let (only_show_in, not_show_in) = (split(only_show_in), split(not_show_in));

    for d in &desktops {
        if strv_contains(&only_show_in, d) {
            return Ok(0);
        }
        if strv_contains(&not_show_in, d) {
            return Ok(1);
        }
    }
    Ok(i32::from(!only_show_in.is_empty()))
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}
