//! systemd-homed: creates, removes, changes and inspects home areas.

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    required: "libcrypto.so.4";
    recommended: "libcrypt.so.2";
    suggested: "libpwquality.so.1";
}

mod homed;
mod homed_bus;
mod homed_conf;
mod homed_home;
mod homed_home_bus;
mod homed_manager;
mod homed_manager_bus;
mod homed_operation;
mod homed_varlink;

fn main() -> std::process::ExitCode {
    sd_shared::main_func::main_function(homed::run)
}
