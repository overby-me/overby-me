//! `src/boot/efi-efivars.c`: variables of the firmware, and what they say about Secure Boot (`src/fundamental/efivars.c`).

use alloc::vec::Vec;
use core::ptr;

use crate::efi::*;
use crate::efi_string::{CStr16, CString16, parse_number};
use crate::runtime::RT;
use crate::ticks::time_usec;

/// The variables of the boot loader interface.
pub const LOADER_GUID: EFI_GUID = EFI_GUID::new(
    0x4a67b082,
    0x0a4c,
    0x41cf,
    [0xb6, 0xc7, 0x44, 0x0b, 0x29, 0xbb, 0x8c, 0x4f],
);

/// `EFI_LOADER_FEATURE_*`: what systemd-boot can do.
pub mod loader_feature {
    pub const CONFIG_TIMEOUT: u64 = 1 << 0;
    pub const CONFIG_TIMEOUT_ONE_SHOT: u64 = 1 << 1;
    pub const ENTRY_DEFAULT: u64 = 1 << 2;
    pub const ENTRY_ONESHOT: u64 = 1 << 3;
    pub const BOOT_COUNTING: u64 = 1 << 4;
    pub const XBOOTLDR: u64 = 1 << 5;
    pub const RANDOM_SEED: u64 = 1 << 6;
    pub const LOAD_DRIVER: u64 = 1 << 7;
    pub const SORT_KEY: u64 = 1 << 8;
    pub const SAVED_ENTRY: u64 = 1 << 9;
    pub const DEVICETREE: u64 = 1 << 10;
    pub const SECUREBOOT_ENROLL: u64 = 1 << 11;
    pub const RETAIN_SHIM: u64 = 1 << 12;
    pub const MENU_DISABLE: u64 = 1 << 13;
    pub const MULTI_PROFILE_UKI: u64 = 1 << 14;
    pub const REPORT_URL: u64 = 1 << 15;
    pub const TYPE1_UKI: u64 = 1 << 16;
    pub const TYPE1_UKI_URL: u64 = 1 << 17;
    pub const TPM2_ACTIVE_PCR_BANKS: u64 = 1 << 18;
    pub const ENTRY_PREFERRED: u64 = 1 << 19;
    pub const KEYBOARD_LAYOUT: u64 = 1 << 20;
    pub const SMBIOS_MEASURED: u64 = 1 << 21;
}

/// `EFI_STUB_FEATURE_*`: what the stub can do.
pub mod stub_feature {
    pub const REPORT_BOOT_PARTITION: u64 = 1 << 0;
    pub const PICK_UP_CREDENTIALS: u64 = 1 << 1;
    pub const PICK_UP_SYSEXTS: u64 = 1 << 2;
    pub const THREE_PCRS: u64 = 1 << 3;
    pub const RANDOM_SEED: u64 = 1 << 4;
    pub const CMDLINE_ADDONS: u64 = 1 << 5;
    pub const CMDLINE_SMBIOS: u64 = 1 << 6;
    pub const DEVICETREE_ADDONS: u64 = 1 << 7;
    pub const PICK_UP_CONFEXTS: u64 = 1 << 8;
    pub const MULTI_PROFILE_UKI: u64 = 1 << 9;
    pub const REPORT_STUB_PARTITION: u64 = 1 << 10;
    pub const REPORT_URL: u64 = 1 << 11;
    pub const SMBIOS_MEASURED: u64 = 1 << 12;
}

/// `SetVariable()` with these flags and no others.
pub fn set_variable(vendor: &EFI_GUID, name: &CStr16, flags: u32, data: &[u8]) -> Result {
    // SAFETY: the firmware only reads.
    unsafe {
        (RT().SetVariable)(
            name.as_ptr(),
            vendor,
            flags,
            data.len(),
            data.as_ptr().cast(),
        )
    }
    .ok()
}

/// The programs of the system can read what is set here, so it is not for secrets. No bytes delete the variable.
pub fn efivar_set_raw(vendor: &EFI_GUID, name: &CStr16, data: &[u8], flags: u32) -> Result {
    let access = EFI_VARIABLE_BOOTSERVICE_ACCESS | EFI_VARIABLE_RUNTIME_ACCESS;
    set_variable(vendor, name, flags | access, data)
}

pub fn efivar_set_str16(vendor: &EFI_GUID, name: &CStr16, value: &CStr16, flags: u32) -> Result {
    efivar_set_raw(vendor, name, value.as_bytes_with_nul(), flags)
}

pub fn efivar_set_uint64_str16(vendor: &EFI_GUID, name: &CStr16, i: u64, flags: u32) -> Result {
    efivar_set_str16(vendor, name, &xasprintf!("{i}"), flags)
}

pub fn efivar_set_uint32_le(vendor: &EFI_GUID, name: &CStr16, value: u32, flags: u32) -> Result {
    efivar_set_raw(vendor, name, &value.to_le_bytes(), flags)
}

pub fn efivar_set_uint64_le(vendor: &EFI_GUID, name: &CStr16, value: u64, flags: u32) -> Result {
    efivar_set_raw(vendor, name, &value.to_le_bytes(), flags)
}

/// Deletes the variable if there is one. Asking first avoids wear, the firmware may write in any case.
pub fn efivar_unset(vendor: &EFI_GUID, name: &CStr16, flags: u32) -> Result {
    efivar_get_raw(vendor, name)?;
    efivar_set_raw(vendor, name, &[], flags)
}

/// The value and the attributes.
pub fn efivar_get_raw_full(vendor: &EFI_GUID, name: &CStr16) -> Result<(Vec<u8>, u32)> {
    let mut size = 0;
    let mut attributes = 0;
    // SAFETY: there is a place for the size, and nothing to write to for the rest.
    let status = unsafe {
        (RT().GetVariable)(
            name.as_ptr(),
            vendor,
            ptr::null_mut(),
            &raw mut size,
            ptr::null_mut(),
        )
    };
    if status == EFI_SUCCESS {
        // Empty
        return Ok((Vec::new(), 0));
    }
    if status != EFI_BUFFER_TOO_SMALL {
        return Err(status);
    }
    let mut data = Vec::new();
    data.try_reserve_exact(size)
        .map_err(|_e| EFI_OUT_OF_RESOURCES)?;
    data.resize(size, 0);
    // SAFETY: there are places for the results, the one for the data has this size.
    unsafe {
        (RT().GetVariable)(
            name.as_ptr(),
            vendor,
            &raw mut attributes,
            &raw mut size,
            data.as_mut_ptr().cast(),
        )
    }
    .ok()?;
    data.truncate(size);
    Ok((data, attributes))
}

pub fn efivar_get_raw(vendor: &EFI_GUID, name: &CStr16) -> Result<Vec<u8>> {
    efivar_get_raw_full(vendor, name).map(|(data, _)| data)
}

/// Whether there is such a variable, `efivar_get_raw(..., NULL, NULL)`.
pub fn efivar_exists(vendor: &EFI_GUID, name: &CStr16) -> bool {
    efivar_get_raw(vendor, name).is_ok()
}

pub fn efivar_get_str16(vendor: &EFI_GUID, name: &CStr16) -> Result<CString16> {
    let data = efivar_get_raw(vendor, name)?;
    let (units, incomplete) = data.as_chunks::<2>();
    if !incomplete.is_empty() {
        return Err(EFI_INVALID_PARAMETER);
    }
    let units: Vec<u16> = units.iter().map(|u| u16::from_le_bytes(*u)).collect();
    Ok(CString16::from_units(&units))
}

pub fn efivar_get_uint64_str16(vendor: &EFI_GUID, name: &CStr16) -> Result<u64> {
    parse_number(&efivar_get_str16(vendor, name)?).ok_or(EFI_INVALID_PARAMETER)
}

fn efivar_get_bytes<const N: usize>(vendor: &EFI_GUID, name: &CStr16) -> Result<[u8; N]> {
    let data = efivar_get_raw(vendor, name)?;
    data.try_into().map_err(|_e| EFI_BUFFER_TOO_SMALL)
}

pub fn efivar_get_uint32_le(vendor: &EFI_GUID, name: &CStr16) -> Result<u32> {
    efivar_get_bytes(vendor, name).map(u32::from_le_bytes)
}

pub fn efivar_get_uint64_le(vendor: &EFI_GUID, name: &CStr16) -> Result<u64> {
    efivar_get_bytes(vendor, name).map(u64::from_le_bytes)
}

pub fn efivar_get_boolean_u8(vendor: &EFI_GUID, name: &CStr16) -> Result<bool> {
    let data = efivar_get_raw(vendor, name)?;
    data.first().map(|b| *b > 0).ok_or(EFI_BUFFER_TOO_SMALL)
}

/// Writes a time for the statistics of systemd-analyze, the present one if `usec` is 0. Nothing if there is no clock to be trusted.
pub fn efivar_set_time_usec(vendor: &EFI_GUID, name: &CStr16, usec: u64) {
    let usec = if usec == 0 { time_usec() } else { usec };
    if usec > 0 {
        let _ = efivar_set_uint64_str16(vendor, name, usec, 0);
    }
}

/// What the firmware can be asked to do. Nothing if it does not say.
pub fn get_os_indications_supported() -> u64 {
    efivar_get_uint64_le(&EFI_GLOBAL_VARIABLE_GUID, u!("OsIndicationsSupported")).unwrap_or(0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecureBootMode {
    Unsupported,
    Disabled,
    Unknown,
    Audit,
    Deployed,
    Setup,
    User,
    Tainted,
}

pub fn secure_boot_mode_to_string(m: SecureBootMode) -> &'static str {
    match m {
        SecureBootMode::Unsupported => "unsupported",
        SecureBootMode::Disabled => "disabled",
        SecureBootMode::Unknown => "unknown",
        SecureBootMode::Audit => "audit",
        SecureBootMode::Deployed => "deployed",
        SecureBootMode::Setup => "setup",
        SecureBootMode::User => "user",
        SecureBootMode::Tainted => "tainted",
    }
}

/// See figure 32-4, "Secure Boot Modes", of the UEFI specification 2.9.
#[expect(clippy::fn_params_excessive_bools, reason = "they are five variables")]
pub fn decode_secure_boot_mode(
    secure: bool,
    audit: bool,
    deployed: bool,
    setup: bool,
    moksb: bool,
) -> SecureBootMode {
    match (secure, deployed, audit, setup) {
        // This turns shim's verification off. Some manufacturers set it.
        (true, ..) if moksb => SecureBootMode::Tainted,
        (true, true, false, false) => SecureBootMode::Deployed,
        (true, false, false, false) => SecureBootMode::User,
        (false, false, true, true) => SecureBootMode::Audit,
        (false, false, false, true) => SecureBootMode::Setup,
        // Some firmware can turn it off without going to setup mode.
        (false, false, false, false) => SecureBootMode::Disabled,
        _ => SecureBootMode::Unknown,
    }
}
