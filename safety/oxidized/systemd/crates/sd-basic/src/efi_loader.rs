//! `src/shared/efi-loader.c`: the variables of <https://systemd.io/BOOT_LOADER_INTERFACE>.

use std::sync::{Mutex, OnceLock, PoisonError};

use nix::sys::stat::{FileStat, stat};

use crate::efi_api::efi_has_tpm2;
use crate::efivars::{
    efi_get_variable, efi_get_variable_string, efi_loader_variable, efivar_path, is_efi_boot,
};
use crate::env_util::secure_getenv_bool;
use crate::errno::{Errno, Result};
use crate::id128::{Id128, sd_id128_from_string};
use crate::parse_util::{safe_atou, safe_atou64};
use crate::path_util::filename_is_valid;
use crate::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_bool};
use crate::stat_util::stat_inode_unmodified;
use crate::string_util::{StringSafeFlags, first_word, string_is_safe};
use crate::time::{USEC_INFINITY, USEC_PER_HOUR, USEC_PER_SEC, Usec};
use crate::utf8::utf16_to_utf8;

const TPM2_PCR_PLATFORM_CONFIG: u32 = 1;
const TPM2_PCR_KERNEL_BOOT: u32 = 11;

bitflags::bitflags! {
    /// What the boot loader supports, from `src/fundamental/efivars.h`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct EfiLoaderFeatures: u64 {
        const CONFIG_TIMEOUT = 1 << 0;
        const CONFIG_TIMEOUT_ONE_SHOT = 1 << 1;
        const ENTRY_DEFAULT = 1 << 2;
        const ENTRY_ONESHOT = 1 << 3;
        const BOOT_COUNTING = 1 << 4;
        const XBOOTLDR = 1 << 5;
        const RANDOM_SEED = 1 << 6;
        const LOAD_DRIVER = 1 << 7;
        const SORT_KEY = 1 << 8;
        const SAVED_ENTRY = 1 << 9;
        const DEVICETREE = 1 << 10;
        const SECUREBOOT_ENROLL = 1 << 11;
        const RETAIN_SHIM = 1 << 12;
        const MENU_DISABLE = 1 << 13;
        const MULTI_PROFILE_UKI = 1 << 14;
        const REPORT_URL = 1 << 15;
        const TYPE1_UKI = 1 << 16;
        const TYPE1_UKI_URL = 1 << 17;
        const TPM2_ACTIVE_PCR_BANKS = 1 << 18;
        const ENTRY_PREFERRED = 1 << 19;
        const KEYBOARD_LAYOUT = 1 << 20;
        const SMBIOS_MEASURED = 1 << 21;
    }

    /// What the stub of a unified kernel image supports.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct EfiStubFeatures: u64 {
        const REPORT_BOOT_PARTITION = 1 << 0;
        const PICK_UP_CREDENTIALS = 1 << 1;
        const PICK_UP_SYSEXTS = 1 << 2;
        const THREE_PCRS = 1 << 3;
        const RANDOM_SEED = 1 << 4;
        const CMDLINE_ADDONS = 1 << 5;
        const CMDLINE_SMBIOS = 1 << 6;
        const DEVICETREE_ADDONS = 1 << 7;
        const PICK_UP_CONFEXTS = 1 << 8;
        const MULTI_PROFILE_UKI = 1 << 9;
        const REPORT_STUB_PARTITION = 1 << 10;
        const REPORT_URL = 1 << 11;
        const SMBIOS_MEASURED = 1 << 12;
    }
}

fn read_usec(variable: &str) -> Result<Usec> {
    safe_atou64(&efi_get_variable_string(&efi_loader_variable(variable))?)
}

/// When the loader was started, and when it started the kernel, both since the firmware was.
pub fn efi_loader_get_boot_usec() -> Result<(Usec, Usec)> {
    if !is_efi_boot() {
        return Err(Errno::EOPNOTSUPP);
    }
    let x = read_usec("LoaderTimeInitUSec")
        .map_err(|e| log_debug_errno!(e, "Failed to read LoaderTimeInitUSec"))?;
    let y = read_usec("LoaderTimeExecUSec")
        .map_err(|e| log_debug_errno!(e, "Failed to read LoaderTimeExecUSec"))?;
    if y == 0 || y < x || y - x > USEC_PER_HOUR {
        log_debug!("Bad LoaderTimeInitUSec={x}, LoaderTimeExecUSec={y}; refusing.");
        return Err(Errno::EIO);
    }
    Ok((x, y))
}

fn get_device_part_uuid(variable: &str) -> Result<Id128> {
    if !is_efi_boot() {
        return Err(Errno::EOPNOTSUPP);
    }
    efi_get_variable_id128(&efi_loader_variable(variable))
}

pub fn efi_loader_get_device_part_uuid() -> Result<Id128> {
    get_device_part_uuid("LoaderDevicePartUUID")
}

pub fn efi_stub_get_device_part_uuid() -> Result<Id128> {
    get_device_part_uuid("StubDevicePartUUID")
}

/// Splits a series of UTF-16 strings, each with a NUL character at the end, except perhaps the last.
fn parse_loader_entries(data: &[u8]) -> Vec<String> {
    let (units, _) = data.as_chunks::<2>();
    let mut strings: Vec<_> = units.split(|unit| *unit == [0, 0]).collect();
    strings.pop_if(|last| last.is_empty());
    strings
        .iter()
        .map(|s| utf16_to_utf8(s.as_flattened()))
        .filter(|s| {
            let valid = efi_loader_entry_name_valid(s);
            if !valid {
                log_debug!("Ignoring invalid loader entry '{s}'.");
            }
            valid
        })
        .collect()
}

pub fn efi_loader_get_entries() -> Result<Vec<String>> {
    if !is_efi_boot() {
        return Err(Errno::EOPNOTSUPP);
    }
    Ok(parse_loader_entries(
        &efi_get_variable(&efi_loader_variable("LoaderEntries"))?.1,
    ))
}

/// The variable with the features was added at some point, after which they changed. Older versions
/// all had the same ones and are recognized by the name in `info`.
fn get_features(variable: &str, info: &str, name: &str, old_features: u64) -> Result<u64> {
    if !is_efi_boot() {
        return Ok(0);
    }
    match efi_get_variable(&efi_loader_variable(variable)) {
        Err(Errno::ENOENT) => match efi_get_variable_string(&efi_loader_variable(info)) {
            Ok(info) if first_word(&info, name).is_some() => Ok(old_features),
            Ok(_) | Err(Errno::ENOENT) => Ok(0),
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
        Ok((_, v)) => v.try_into().map(u64::from_ne_bytes).map_err(|_e| {
            log_debug!("{variable} EFI variable doesn't have the right size.");
            Errno::EINVAL
        }),
    }
}

/// None if the system was not booted with our loader.
pub fn efi_loader_get_features() -> Result<EfiLoaderFeatures> {
    use EfiLoaderFeatures as F;
    let old = F::CONFIG_TIMEOUT | F::ENTRY_DEFAULT | F::ENTRY_ONESHOT;
    get_features("LoaderFeatures", "LoaderInfo", "systemd-boot", old.bits())
        .map(F::from_bits_retain)
}

/// None if the system was not booted with our stub.
pub fn efi_stub_get_features() -> Result<EfiStubFeatures> {
    use EfiStubFeatures as F;
    get_features(
        "StubFeatures",
        "StubInfo",
        "systemd-stub",
        F::REPORT_BOOT_PARTITION.bits(),
    )
    .map(F::from_bits_retain)
}

/// Remembers the first answer that is not an error.
fn cached(cache: &OnceLock<bool>, f: impl FnOnce() -> Result<bool>) -> Result<bool> {
    if let Some(b) = cache.get() {
        return Ok(*b);
    }
    let b = f()?;
    Ok(*cache.get_or_init(|| b))
}

/// Whether the variable says that something was measured, into the PCR we expect. Otherwise logs what
/// `mismatch` makes of the PCR.
fn measured_into(
    variable: &str,
    expected: u32,
    log_level: i32,
    mismatch: impl Fn(u32) -> String,
) -> Result<bool> {
    let pcr_string = match efi_get_variable_string(&efi_loader_variable(variable)) {
        Ok(s) => s,
        Err(Errno::ENOENT) => return Ok(false),
        Err(e) => {
            return Err(log_full_errno!(
                log_level,
                e,
                "Failed to get {variable} EFI variable"
            ));
        }
    };
    let pcr_nr = safe_atou(&pcr_string).map_err(|e| {
        log_full_errno_field!(
            log_level,
            e,
            "Failed to parse {variable} EFI variable: {pcr_string}"
        )
    })?;
    if pcr_nr != expected {
        log_full!(log_level, "{}", mismatch(pcr_nr));
        return Err(Errno::EREMOTE);
    }
    Ok(true)
}

/// Whether we were booted as a unified kernel image that our stub measured into PCR 11 of a TPM2.
/// `EREMOTE` if it was measured into another one.
pub fn efi_measured_uki(log_level: i32) -> Result<bool> {
    static CACHED: OnceLock<bool> = OnceLock::new();
    cached(&CACHED, || {
        const EXPECTED: u32 = TPM2_PCR_KERNEL_BOOT;
        Ok(efi_has_tpm2()
            && measured_into("StubPcrKernelImage", EXPECTED, log_level, |pcr| {
                format!(
                    "Kernel stub measured kernel image into PCR {pcr}, which is different than expected {EXPECTED}."
                )
            })?)
    })
}

/// Whether to measure the operating system, too. If not configured that depends on whether the
/// kernel was.
pub fn efi_measured_os(log_level: i32) -> Result<bool> {
    static CACHED: OnceLock<bool> = OnceLock::new();
    cached(&CACHED, || {
        match secure_getenv_bool("SYSTEMD_FORCE_MEASURE") {
            Ok(b) => return Ok(b),
            Err(Errno::ENXIO) => {}
            Err(e) => {
                log_debug_errno!(e, "Failed to parse $SYSTEMD_FORCE_MEASURE, ignoring");
            }
        }
        match proc_cmdline_get_bool("systemd.tpm2_measured_os", ProcCmdlineFlags::empty()) {
            Ok(Some(b)) => return Ok(b),
            Ok(None) => {}
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to parse systemd.tpm2_measured_os= kernel command line argument, ignoring"
                );
            }
        }
        efi_measured_uki(log_level)
    })
}

/// Whether our loader or stub measured the SMBIOS tables 1, 2 and 11 into PCR 1. Firmware does not do
/// that for the strings of the vendor.
pub fn efi_measured_smbios(log_level: i32) -> Result<bool> {
    static CACHED: OnceLock<bool> = OnceLock::new();
    cached(&CACHED, || {
        const EXPECTED: u32 = TPM2_PCR_PLATFORM_CONFIG;
        measured_into("LoaderPcrSMBIOS", EXPECTED, log_level, |pcr| {
            format!("Loader measured SMBIOS into PCR {pcr}, but PCR {EXPECTED} is expected.")
        })
    })
}

pub fn efi_loader_get_config_timeout_one_shot() -> Result<Usec> {
    static CACHE: Mutex<Option<(FileStat, Usec)>> = Mutex::new(None);

    let variable = efi_loader_variable("LoaderConfigTimeoutOneShot");
    let new_stat = stat(efivar_path(&variable).as_str())?;
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((old_stat, usec)) = &*cache
        && stat_inode_unmodified(&new_stat, old_stat)
    {
        return Ok(*usec);
    }
    let sec = safe_atou64(&efi_get_variable_string(&variable)?)?;
    if sec > USEC_INFINITY / USEC_PER_SEC {
        return Err(Errno::ERANGE);
    }
    let usec = sec * USEC_PER_SEC;
    *cache = Some((new_stat, usec));
    Ok(usec)
}

/// Reads the entry to boot next time, unless it did not change since the last call.
pub fn efi_loader_update_entry_one_shot_cache(
    cache: &mut Option<String>,
    cache_stat: &mut Option<FileStat>,
) -> Result {
    let variable = efi_loader_variable("LoaderEntryOneShot");
    let new_stat = stat(efivar_path(&variable).as_str())?;
    if cache_stat
        .as_ref()
        .is_some_and(|old_stat| stat_inode_unmodified(&new_stat, old_stat))
    {
        return Ok(());
    }
    let v = efi_get_variable_string(&variable)?;
    if !efi_loader_entry_name_valid(&v) {
        return Err(Errno::EINVAL);
    }
    *cache_stat = Some(new_stat);
    *cache = Some(v);
    Ok(())
}

pub fn efi_get_variable_id128(variable: &str) -> Result<Id128> {
    sd_id128_from_string(&efi_get_variable_string(variable)?)
}

pub fn efi_loader_entry_name_valid(s: &str) -> bool {
    filename_is_valid(s)
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"+-_.@".contains(&c))
}

pub fn efi_loader_entry_title_valid(s: &str) -> bool {
    string_is_safe(s, StringSafeFlags::empty())
}

/// Whether the name is safe to use in boot loader entries of type #1.
pub fn efi_loader_entry_resource_filename_valid(s: &str) -> bool {
    string_is_safe(s, StringSafeFlags::ASCII | StringSafeFlags::FILENAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_loader_entries() {
        let utf16 = |s: &str| {
            s.encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<u8>>()
        };
        for (data, expected) in [
            ("", &[][..]),
            ("a.conf\0b.conf\0", &["a.conf", "b.conf"]),
            ("a.conf\0b.conf", &["a.conf", "b.conf"]),
            ("a.conf\0\0b/c\0auto-windows\0", &["a.conf", "auto-windows"]),
        ] {
            assert_eq!(parse_loader_entries(&utf16(data)), expected, "{data:?}");
        }
    }

    #[test]
    fn test_efi_loader_entry_names() {
        for good in ["foo.conf", "a+3-1.efi", "foo_bar@1"] {
            assert!(efi_loader_entry_name_valid(good), "{good}");
        }
        for bad in ["", ".", "..", "foo bar", "a/b", "f\u{f6}\u{f6}"] {
            assert!(!efi_loader_entry_name_valid(bad), "{bad}");
        }
        assert!(
            efi_loader_entry_title_valid("My System 1.0") && !efi_loader_entry_title_valid("a\nb")
        );
        assert!(efi_loader_entry_resource_filename_valid("linux-6.efi"));
        assert!(
            !efi_loader_entry_resource_filename_valid("l\u{ef}nux")
                && !efi_loader_entry_resource_filename_valid("a/b")
        );
    }

    #[test]
    fn test_errors_without_firmware() {
        if !is_efi_boot() {
            assert_eq!(efi_loader_get_entries(), Err(Errno::EOPNOTSUPP));
            assert_eq!(efi_loader_get_features(), Ok(EfiLoaderFeatures::empty()));
        }
    }
}
