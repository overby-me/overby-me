//! updatectl: the command line client of systemd-sysupdated.

fn main() -> std::process::ExitCode {
    sd_shared::main_func::main_function_with_positive_failure(systemd_sysupdate::updatectl::run)
}
