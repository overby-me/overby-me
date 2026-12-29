//! systemd-nspawn: `src/nspawn`

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libcrypto.so.4", "libselinux.so.1";
    suggested: "libcryptsetup.so.12";
}

mod nspawn;
mod nspawn_bind_user;
mod nspawn_cgroup;
mod nspawn_expose_ports;
mod nspawn_mount;
mod nspawn_network;
mod nspawn_oci;
mod nspawn_register;
mod nspawn_seccomp;
mod nspawn_settings;
mod nspawn_setuid;
mod nspawn_stub_pid1;

use std::process::ExitCode;

use sd_shared::main_func::main_function_with_positive_failure;

fn main() -> ExitCode {
    main_function_with_positive_failure(nspawn::run)
}
