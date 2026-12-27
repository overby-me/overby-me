//! updatectl: the command line client of systemd-sysupdated.

sd_basic::link_shared_library!();

fn main() -> std::process::ExitCode {
    sd_shared::main_func::main_function_with_positive_failure(systemd_sysupdate::updatectl::run)
}
