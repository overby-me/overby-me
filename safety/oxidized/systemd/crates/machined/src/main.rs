//! systemd-machined: keeps track of virtual machines and containers.

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
    suggested: "libcrypto.so.4", "libcryptsetup.so.12";
}

mod image;
mod image_dbus;
mod image_varlink;
mod machine;
mod machine_dbus;
mod machine_varlink;
mod machined;
mod machined_core;
mod machined_dbus;
mod machined_resolve_hook;
mod machined_varlink;
mod operation;

fn main() -> std::process::ExitCode {
    sd_shared::main_func::main_function(machined::run)
}
