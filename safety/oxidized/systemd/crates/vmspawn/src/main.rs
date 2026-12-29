//! systemd-vmspawn: `src/vmspawn`

sd_basic::link_shared_library!();

#[cfg(test)]
#[path = "tests/qmp_client_qemu.rs"]
mod qmp_client_qemu;
mod vmspawn;
mod vmspawn_bind_volume;
mod vmspawn_mount;
mod vmspawn_qemu_config;
mod vmspawn_qmp;
mod vmspawn_scope;
mod vmspawn_settings;
mod vmspawn_util;
mod vmspawn_varlink;

use std::process::ExitCode;

use sd_shared::main_func::main_function_with_positive_failure;

fn main() -> ExitCode {
    main_function_with_positive_failure(vmspawn::run)
}
