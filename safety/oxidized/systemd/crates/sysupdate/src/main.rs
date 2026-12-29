//! systemd-sysupdate: downloads and installs new versions of the operating system and its parts.

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libapparmor.so.1", "libfdisk.so.1", "libselinux.so.1";
    suggested: "libcrypto.so.4", "libcryptsetup.so.12";
}

fn main() -> std::process::ExitCode {
    sd_shared::main_func::main_function_with_positive_failure(systemd_sysupdate::sysupdate::run)
}
