//! systemd-sysupdated: updates of the operating system and its parts as a service on the bus.

fn main() -> std::process::ExitCode {
    sd_shared::main_func::main_function(systemd_sysupdate::sysupdated::run)
}
