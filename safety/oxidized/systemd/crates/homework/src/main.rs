//! systemd-homework: does the work on one home directory for systemd-homed, in a process of its own. The record
//! comes in through standard input, and the new one goes out through standard output.

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libcrypt.so.2", "libcrypto.so.4", "libcryptsetup.so.12", "libfdisk.so.1", "libselinux.so.1";
    suggested: "libfido2.so.1", "libp11-kit.so.0";
}

mod homework;
mod homework_blob;
mod homework_cifs;
mod homework_directory;
mod homework_fido2;
mod homework_fscrypt;
mod homework_luks;
mod homework_mount;
mod homework_password_cache;
mod homework_pkcs11;
mod homework_quota;
mod keyring_util;

fn main() -> std::process::ExitCode {
    sd_shared::main_func::main_function(|args| homework::run(&args))
}
