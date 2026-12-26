use crate::chattr_util::{ChattrApplyFlags, FS_IMMUTABLE_FL, chattr_fd, chattr_full, chattr_path};
use crate::fd_util::AT_FDCWD;
use crate::fs_util::futimens_opath;
use crate::io_util::loop_write;
use crate::log::{LOG_DEBUG, log_enabled};
use crate::stat_util::stat_verify_regular;
use crate::time::{USEC_PER_MSEC, Usec, format_timespan, now};
use crate::utf8::{utf8_to_utf16, utf16_to_utf8};
use crate::{Errno, Result};
use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat};
use nix::unistd::{Whence, lseek};
use std::io::IoSliceMut;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI8, Ordering};

pub const EFI_VENDOR_LOADER_STR: &str = "4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";
pub const EFI_VENDOR_GLOBAL_STR: &str = "8be4df61-93ca-11d2-aa0d-00e098032b8c";
pub const EFI_VENDOR_DATABASE_STR: &str = "d719b2cb-3d3a-4596-a3bc-dad00e67656f";
pub const EFI_VENDOR_SYSTEMD_STR: &str = "8cf2644b-4b0b-428f-9387-6d876050dc67";
pub const EFI_VENDOR_SHIMLOCK_STR: &str = "605dab50-e046-4300-abb6-3dd810dd8b23";

pub const EFI_VARIABLE_NON_VOLATILE: u32 = 0x01;
pub const EFI_VARIABLE_BOOTSERVICE_ACCESS: u32 = 0x02;
pub const EFI_VARIABLE_RUNTIME_ACCESS: u32 = 0x04;
pub const EFI_VARIABLE_TIME_BASED_AUTHENTICATED_WRITE_ACCESS: u32 = 0x20;

pub const EFIVAR_CACHE_DIR: &str = "/run/systemd/efivars";

// Reading fails with EINTR sometimes, since the kernel limits the rate.
const EFI_N_RETRIES_NO_DELAY: u32 = 20;
const EFI_N_RETRIES_TOTAL: u32 = 25;
const EFI_RETRY_DELAY: Usec = 50 * USEC_PER_MSEC;

/// The name of the variable in efivarfs.
pub fn efi_vendor_variable(vendor: &str, name: &str) -> String {
    format!("{name}-{vendor}")
}

pub fn efi_global_variable(name: &str) -> String {
    efi_vendor_variable(EFI_VENDOR_GLOBAL_STR, name)
}

pub fn efi_loader_variable(name: &str) -> String {
    efi_vendor_variable(EFI_VENDOR_LOADER_STR, name)
}

pub fn efi_systemd_variable(name: &str) -> String {
    efi_vendor_variable(EFI_VENDOR_SYSTEMD_STR, name)
}

pub fn efi_shimlock_variable(name: &str) -> String {
    efi_vendor_variable(EFI_VENDOR_SHIMLOCK_STR, name)
}

pub fn efivar_path(variable: &str) -> String {
    format!("/sys/firmware/efi/efivars/{variable}")
}

pub fn efivar_cache_path(variable: &str) -> String {
    format!("{EFIVAR_CACHE_DIR}/{variable}")
}

string_table! {
    pub enum SecureBootMode {
        Unsupported = "unsupported",
        Disabled = "disabled",
        Unknown = "unknown",
        Audit = "audit",
        Deployed = "deployed",
        Setup = "setup",
        User = "user",
        Tainted = "tainted",
    }
}

/// See figure 32-4 of the UEFI specification 2.9.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "each one is the EFI variable of that name, as in upstream's function"
)]
pub fn decode_secure_boot_mode(
    secure: bool,
    audit: bool,
    deployed: bool,
    setup: bool,
    moksb: bool,
) -> SecureBootMode {
    match (secure, audit, deployed, setup) {
        // The verification can be disabled in shim, which some vendors do.
        (true, ..) if moksb => SecureBootMode::Tainted,
        (true, false, true, false) => SecureBootMode::Deployed,
        (true, false, false, false) => SecureBootMode::User,
        (false, true, false, true) => SecureBootMode::Audit,
        (false, false, false, true) => SecureBootMode::Setup,
        // Some firmware allows that without having to clear the platform key.
        (false, false, false, false) => SecureBootMode::Disabled,
        _ => SecureBootMode::Unknown,
    }
}

const ATTR_SIZE: usize = size_of::<u32>();

/// Opens the variable and returns its size, including the attributes.
fn efi_stat_variable(fd: &OwnedFd, p: &str) -> Result<usize> {
    let st = fstat(fd).map_err(|e| log_debug_errno!(e, "fstat(\"{p}\") failed"))?;
    stat_verify_regular(&st)
        .map_err(|e| log_debug_errno!(e, "EFI variable '{p}' is not a regular file, refusing"))?;
    match st.st_size as usize {
        0 => {
            log_debug!("EFI variable '{p}' is uncommitted");
            Err(Errno::ENOENT)
        }
        n if n < ATTR_SIZE => {
            log_debug!("EFI variable '{p}' is shorter than {ATTR_SIZE} bytes, refusing.");
            Err(Errno::ENODATA)
        }
        n if n > ATTR_SIZE + 4 * 1024 * 1024 => {
            log_debug!("EFI variable '{p}' is ridiculously large, refusing.");
            Err(Errno::E2BIG)
        }
        n => Ok(n),
    }
}

fn efi_open_variable(p: &str) -> Result<OwnedFd> {
    open(
        p,
        OFlag::O_RDONLY | OFlag::O_NOCTTY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| log_debug_errno!(e, "open(\"{p}\") failed"))
}

/// The size of the value as the file system reports it.
pub fn efi_get_variable_size(variable: &str) -> Result<usize> {
    let p = efivar_path(variable);
    Ok(efi_stat_variable(&efi_open_variable(&p)?, &p)? - ATTR_SIZE)
}

/// The attributes and the value. `ENOENT` also if there is an entry, but the firmware does not know
/// the variable. `EBUSY` if it could not be read often enough.
pub fn efi_get_variable(variable: &str) -> Result<(u32, Vec<u8>)> {
    let p = efivar_path(variable);
    let begin = if log_enabled(LOG_DEBUG) {
        now(libc::CLOCK_MONOTONIC)
    } else {
        0
    };
    log_debug!("Reading EFI variable {p}.");
    let fd = efi_open_variable(&p)?;

    let mut attempts = 0;
    let (attr, mut value, n) = loop {
        let size = efi_stat_variable(&fd, &p)?;
        // One byte more shows whether the variable has grown meanwhile.
        let mut attr = [0u8; ATTR_SIZE];
        let mut buf = vec![0u8; size - ATTR_SIZE + 1];
        match nix::sys::uio::readv(
            &fd,
            &mut [IoSliceMut::new(&mut attr), IoSliceMut::new(&mut buf)],
        ) {
            Ok(n) if n <= size => break (u32::from_ne_bytes(attr), buf, n),
            Ok(_) => log_debug!("EFI variable '{p}' larger than expected, retrying."),
            Err(Errno::EINTR) => log_debug!("Reading from '{p}' failed with EINTR, retrying."),
            Err(e) => return Err(log_debug_errno!(e, "Reading from '{p}' failed")),
        }
        if attempts >= EFI_N_RETRIES_TOTAL {
            log_debug!("Reading EFI variable '{p}' failed even after {attempts} tries, giving up.");
            return Err(Errno::EBUSY);
        }
        if attempts >= EFI_N_RETRIES_NO_DELAY {
            std::thread::sleep(std::time::Duration::from_micros(EFI_RETRY_DELAY));
        }
        attempts += 1;
        let _ = lseek(&fd, 0, Whence::SeekSet);
    };

    // An empty variable cannot exist, so the firmware does not have it, whatever the listing says.
    if n == 0 {
        log_debug!("EFI variable {p} is uncommitted");
        return Err(Errno::ENOENT);
    }
    if n < ATTR_SIZE {
        log_debug!("Read {n} bytes from EFI variable {p}, expected >= {ATTR_SIZE}");
        return Err(Errno::EIO);
    }
    value.truncate(n - ATTR_SIZE);

    if log_enabled(LOG_DEBUG) {
        let end = now(libc::CLOCK_MONOTONIC);
        if end > begin + EFI_RETRY_DELAY {
            log_debug!(
                "Detected slow EFI variable read access on {variable}: {}",
                format_timespan(end - begin, 1)
            );
        }
    }
    Ok((attr, value))
}

/// The firmware's strings have a NUL at the end, and nothing after it counts.
fn string_from_value(value: &[u8]) -> String {
    let mut s = utf16_to_utf8(value);
    s.truncate(s.find('\0').unwrap_or(s.len()));
    s
}

pub fn efi_get_variable_string(variable: &str) -> Result<String> {
    Ok(string_from_value(&efi_get_variable(variable)?.1))
}

pub fn efi_get_variable_path(variable: &str) -> Result<String> {
    Ok(efi_tilt_backslashes(&efi_get_variable_string(variable)?))
}

/// An empty value removes the variable.
pub fn efi_set_variable(variable: &str, value: &[u8]) -> Result {
    const ATTR: u32 =
        EFI_VARIABLE_NON_VOLATILE | EFI_VARIABLE_BOOTSERVICE_ACCESS | EFI_VARIABLE_RUNTIME_ACCESS;
    if !value.is_empty() && efi_get_variable(variable).is_ok_and(|(a, v)| a == ATTR && v == value) {
        log_debug!("Variable '{variable}' is already in wanted state, skipping write.");
        return Ok(());
    }

    // The kernel protects most variables with this flag against accidents, which we are not.
    let p = efivar_path(variable);
    let saved_flags = match chattr_full(AT_FDCWD, &p, 0, FS_IMMUTABLE_FL, ChattrApplyFlags::empty())
    {
        Ok(r) => Some(r.previous),
        Err(e) => {
            if e != Errno::ENOENT {
                log_debug_errno!(
                    e,
                    "Failed to drop FS_IMMUTABLE_FL flag from '{p}', ignoring"
                );
            }
            None
        }
    };

    let mut fd = None;
    let r = if value.is_empty() {
        nix::unistd::unlink(p.as_str())
    } else {
        efi_write_variable(&p, ATTR, value, &mut fd)
    };
    if value.is_empty() && r.is_ok() {
        return Ok(());
    }

    if let Some(saved_flags) = saved_flags {
        let q = match &fd {
            Some(fd) => chattr_fd(fd.as_fd(), saved_flags, FS_IMMUTABLE_FL),
            None => chattr_path(&p, saved_flags, FS_IMMUTABLE_FL),
        };
        if let Err(e) = q {
            log_debug_errno!(e, "Failed to restore FS_IMMUTABLE_FL on '{p}', ignoring");
        }
    }
    r
}

fn efi_write_variable(p: &str, attr: u32, value: &[u8], opened: &mut Option<OwnedFd>) -> Result {
    let flags = OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
    let fd = opened.insert(open(p, flags, Mode::from_bits_truncate(0o644))?);
    // It has to be a single write.
    loop_write(fd.as_fd(), [&attr.to_ne_bytes()[..], value].concat())?;
    // efivarfs does not do that, but whoever caches variables looks at it.
    if let Err(e) = futimens_opath(fd.as_fd(), None) {
        log_debug_errno!(e, "Failed to update mtime/atime on {p}, ignoring");
    }
    Ok(())
}

pub fn efi_set_variable_string(variable: &str, value: &str) -> Result {
    let u16: Vec<u8> = utf8_to_utf16(value)
        .into_iter()
        .chain([0])
        .flat_map(u16::to_ne_bytes)
        .collect();
    efi_set_variable(variable, &u16)
}

static CACHE_EFI_BOOT: AtomicI8 = AtomicI8::new(-1);

/// Overrides what [`is_efi_boot`] says.
pub fn set_efi_boot(b: bool) -> bool {
    CACHE_EFI_BOOT.store(b.into(), Ordering::Relaxed);
    b
}

pub fn is_efi_boot() -> bool {
    match CACHE_EFI_BOOT.load(Ordering::Relaxed) {
        -1 => {}
        b => return b > 0,
    }
    if crate::virt::in_container() {
        return set_efi_boot(false);
    }
    match crate::fs_util::access_nofollow("/sys/firmware/efi/", libc::F_OK) {
        Ok(()) => set_efi_boot(true),
        Err(e) => {
            if e != Errno::ENOENT {
                log_debug_errno!(
                    e,
                    "Unable to test whether /sys/firmware/efi/ exists, assuming EFI not available"
                );
            }
            set_efi_boot(false)
        }
    }
}

fn read_flag(variable: &str) -> Result<bool> {
    if !is_efi_boot() {
        return Ok(false);
    }
    match efi_get_variable(variable)?.1[..] {
        [b] => Ok(b != 0),
        _ => Err(Errno::EINVAL),
    }
}

fn log_secure_boot_error(e: Errno) {
    if e != Errno::ENOENT {
        log_debug_errno!(
            e,
            "Error reading SecureBoot EFI variable, assuming not in SecureBoot mode"
        );
    }
}

pub fn is_efi_secure_boot() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| {
        read_flag(&efi_global_variable("SecureBoot")).map_err(log_secure_boot_error) == Ok(true)
    })
}

pub fn efi_get_secure_boot_mode() -> SecureBootMode {
    static CACHED: OnceLock<SecureBootMode> = OnceLock::new();
    *CACHED.get_or_init(|| {
        let secure = match read_flag(&efi_global_variable("SecureBoot")) {
            Ok(b) => b,
            Err(e) => {
                log_secure_boot_error(e);
                return SecureBootMode::Unsupported;
            }
        };
        // Older firmware lacks some of these, which is the same as false.
        let flag = |name| read_flag(&efi_global_variable(name)) == Ok(true);
        let (audit, deployed, setup) = (flag("AuditMode"), flag("DeployedMode"), flag("SetupMode"));
        let moksb = read_flag(&efi_shimlock_variable("MokSBStateRT")) == Ok(true);
        log_debug!(
            "Secure boot variables: SecureBoot={secure} AuditMode={audit} DeployedMode={deployed} SetupMode={setup} MokSBStateRT={moksb}"
        );
        decode_secure_boot_mode(secure, audit, deployed, setup, moksb)
    })
}

pub fn efi_tilt_backslashes(s: &str) -> String {
    s.replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_end_at_nul() {
        assert_eq!(string_from_value(b"a\0b\0\0\0"), "ab");
        assert_eq!(string_from_value(b"a\0\0\0b\0"), "a");
        assert_eq!(string_from_value(b"a\0b\0"), "ab");
        assert_eq!(string_from_value(b""), "");
    }

    #[test]
    fn names_and_modes() {
        assert_eq!(
            efivar_path(&efi_loader_variable("LoaderInfo")),
            "/sys/firmware/efi/efivars/LoaderInfo-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f"
        );
        assert_eq!(efi_tilt_backslashes("\\EFI\\Linux"), "/EFI/Linux");
        assert_eq!(
            decode_secure_boot_mode(true, false, false, false, false),
            SecureBootMode::User
        );
        assert_eq!(
            decode_secure_boot_mode(true, false, false, false, true),
            SecureBootMode::Tainted
        );
        assert_eq!(
            decode_secure_boot_mode(false, true, true, true, false),
            SecureBootMode::Unknown
        );
        assert_eq!(
            decode_secure_boot_mode(false, false, false, false, true),
            SecureBootMode::Disabled
        );
        assert_eq!(
            efi_get_variable("NoSuchVariable-0").unwrap_err(),
            Errno::ENOENT
        );
    }
}
