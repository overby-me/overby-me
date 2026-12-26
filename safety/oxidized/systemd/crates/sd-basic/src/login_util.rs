//! `src/basic/login-util.c`

pub const SD_LOGIND_ROOT_CHECK_INHIBITORS: u64 = 1 << 0;
pub const SD_LOGIND_REBOOT_VIA_KEXEC: u64 = 1 << 1;
pub const SD_LOGIND_SOFT_REBOOT: u64 = 1 << 2;
pub const SD_LOGIND_SOFT_REBOOT_IF_NEXTROOT_SET_UP: u64 = 1 << 3;
pub const SD_LOGIND_SKIP_INHIBITORS: u64 = 1 << 4;
/// Not part of the public interface.
pub const SD_LOGIND_INTERACTIVE: u64 = 1 << 63;

pub const SD_LOGIND_SHUTDOWN_AND_SLEEP_FLAGS_PUBLIC: u64 = SD_LOGIND_ROOT_CHECK_INHIBITORS
    | SD_LOGIND_REBOOT_VIA_KEXEC
    | SD_LOGIND_SOFT_REBOOT
    | SD_LOGIND_SOFT_REBOOT_IF_NEXTROOT_SET_UP
    | SD_LOGIND_SKIP_INHIBITORS;
pub const SD_LOGIND_SHUTDOWN_AND_SLEEP_FLAGS_ALL: u64 =
    SD_LOGIND_SHUTDOWN_AND_SLEEP_FLAGS_PUBLIC | SD_LOGIND_INTERACTIVE;

pub fn session_id_valid(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

pub fn logind_running() -> bool {
    nix::unistd::access("/run/systemd/seats/", nix::unistd::AccessFlags::F_OK).is_ok()
}
