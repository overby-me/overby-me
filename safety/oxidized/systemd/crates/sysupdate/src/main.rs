//! systemd-sysupdate: downloads and installs new versions of the operating system and its parts.

fn main() -> std::process::ExitCode {
    sd_shared::main_func::main_function_with_positive_failure(systemd_sysupdate::sysupdate::run)
}
