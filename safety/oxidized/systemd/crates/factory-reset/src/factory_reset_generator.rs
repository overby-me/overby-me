//! systemd-factory-reset-generator: `src/factory-reset/factory-reset-generator.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use sd_basic::special::SPECIAL_BASIC_TARGET;
use sd_basic::{Result, log_debug, log_error_errno};
use sd_dissect::factory_reset::{FactoryResetMode, factory_reset_mode};
use sd_shared::generator::{generator_add_symlink, generator_setup};
use sd_shared::main_func::main_function;

#[expect(
    clippy::needless_pass_by_value,
    reason = "the type that main_function() takes"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    let directories = generator_setup(&argv)?;
    let f = factory_reset_mode()
        .map_err(|e| log_error_errno!(e, "Failed to determine factory reset mode"))?;
    if f != FactoryResetMode::On {
        log_debug!("Not in factory reset mode, skipping.");
        return Ok(0);
    }

    log_debug!("Detected factory reset mode, pulling in factory-reset-now.target.");
    // From basic.target, so that rescue.target and emergency.target do without.
    generator_add_symlink(
        &directories.early,
        SPECIAL_BASIC_TARGET,
        "wants",
        "factory-reset-now.target",
    )?;
    Ok(0)
}

fn main() -> ExitCode {
    main_function(run)
}
