//! systemd-sysupdated: updates of the operating system and its parts as a service on the bus.

sd_basic::link_shared_library!();

fn main() -> std::process::ExitCode {
    sd_shared::main_func::main_function(systemd_sysupdate::sysupdated::run)
}
