//! The configuration: loader.conf(5), variables, and strings of SMBIOS. And which entry is the default one.

use alloc::vec::Vec;

use super::entries::BootEntry;
use crate::console::*;
use crate::efi::*;
use crate::efi_efivars::*;
use crate::efi_log::log_set_max_level_from_string;
use crate::efi_string::*;
use crate::measure::tpm_log_tagged_event;
use crate::proto::file_io::File;
use crate::secure_boot::*;
use crate::smbios::smbios_find_oem_string;
use crate::sysfail::{SysFailType, sysfail_check, sysfail_get_error_str};
use crate::tpm2_pcr::{LOADER_CONF_EVENT_TAG_ID, TPM2_PCR_BOOT_LOADER_CONFIG};
use crate::util::file_read;
use crate::vmm::is_confidential_vm;

/// Whether to restart the computer if an entry does not start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RebootOnError {
    No,
    Yes,
    /// If boot counting has more tries for it
    Auto,
}

pub fn reboot_on_error_to_string(r: RebootOnError) -> &'static str {
    match r {
        RebootOnError::No => "no",
        RebootOnError::Yes => "yes",
        RebootOnError::Auto => "auto",
    }
}

// So that the user can go through them with a key: from the setting of the configuration file to the menu without a timeout, to no menu, to
// 1 s, 2 s and so on. bootctl and older versions have written these numbers into variables, so they never change.
pub const TIMEOUT_MIN: u64 = 1;
pub const TIMEOUT_MAX: u64 = u32::MAX as u64 - 2;
pub const TIMEOUT_UNSET: u64 = u32::MAX as u64 - 1;
pub const TIMEOUT_MENU_FORCE: u64 = u32::MAX as u64;
pub const TIMEOUT_MENU_HIDDEN: u64 = 0;
const TIMEOUT_TYPE_MAX: u64 = u32::MAX as u64;
/// Larger ones are in no variable.
pub const TIMEOUT_MENU_DISABLED: u64 = u32::MAX as u64 + 1;

const IDX_MAX: usize = i16::MAX as usize;

pub struct Config {
    pub entries: Vec<BootEntry>,
    pub idx_default: usize,
    /// The one that a variable says is the default
    pub idx_default_efivar: Option<usize>,
    /// What counts: that for one boot, then SMBIOS, then the variable, then the file
    pub timeout_sec: u64,
    pub timeout_sec_smbios: u64,
    pub timeout_sec_config: u64,
    pub timeout_sec_efivar: u64,
    pub entry_default_config: Option<CString16>,
    pub entry_preferred_config: Option<CString16>,
    pub entry_default_efivar: Option<CString16>,
    pub entry_preferred_efivar: Option<CString16>,
    pub entry_oneshot: Option<CString16>,
    pub entry_saved: Option<CString16>,
    pub entry_sysfail: Option<CString16>,
    pub editor: bool,
    pub auto_entries: bool,
    pub auto_firmware: bool,
    pub auto_poweroff: bool,
    pub auto_reboot: bool,
    pub reboot_for_bitlocker: bool,
    pub reboot_on_error: RebootOnError,
    pub secure_boot_enroll: secure_boot_enroll,
    pub secure_boot_enroll_action: secure_boot_enroll_action,
    pub secure_boot_enroll_timeout_sec: u64,
    pub force_menu: bool,
    pub use_saved_entry: bool,
    pub use_saved_entry_efivar: bool,
    pub use_saved_entry_preferred: bool,
    pub use_saved_entry_preferred_efivar: bool,
    pub beep: bool,
    pub sysfail_occurred: bool,
    pub console_mode: i64,
    pub console_mode_efivar: i64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            idx_default: 0,
            idx_default_efivar: None,
            timeout_sec: 0,
            timeout_sec_smbios: TIMEOUT_UNSET,
            timeout_sec_config: TIMEOUT_UNSET,
            timeout_sec_efivar: TIMEOUT_UNSET,
            entry_default_config: None,
            entry_preferred_config: None,
            entry_default_efivar: None,
            entry_preferred_efivar: None,
            entry_oneshot: None,
            entry_saved: None,
            entry_sysfail: None,
            editor: true,
            auto_entries: true,
            auto_firmware: true,
            auto_poweroff: false,
            auto_reboot: false,
            reboot_for_bitlocker: false,
            reboot_on_error: RebootOnError::Auto,
            secure_boot_enroll: secure_boot_enroll::IfSafe,
            secure_boot_enroll_action: secure_boot_enroll_action::Reboot,
            secure_boot_enroll_timeout_sec: ENROLL_TIMEOUT_DEFAULT,
            force_menu: false,
            use_saved_entry: false,
            use_saved_entry_efivar: false,
            use_saved_entry_preferred: false,
            use_saved_entry_preferred_efivar: false,
            beep: false,
            sysfail_occurred: false,
            console_mode: CONSOLE_MODE_KEEP,
            console_mode_efivar: CONSOLE_MODE_KEEP,
        }
    }
}

/// Upstream stops the computer if there are too many. Here the rest is left out, and the result is None.
pub fn config_add_entry(config: &mut Config, entry: BootEntry) -> Option<&mut BootEntry> {
    if config.entries.len() >= IDX_MAX {
        return None;
    }
    config.entries.push(entry);
    config.entries.last_mut()
}

/// The entry for a key: a digit is its number, a letter belongs to the first with that letter from `start` on, and then from the beginning.
pub fn entry_lookup_key(config: &Config, start: usize, key: u16) -> Option<usize> {
    if key == 0 {
        return None;
    }
    if (u16::from(b'1')..=u16::from(b'9')).contains(&key) {
        let n = usize::from(key - u16::from(b'0'));
        return n.min(config.entries.len()).checked_sub(1);
    }
    let n = config.entries.len();
    (start..n)
        .chain(0..start.min(n))
        .find(|i| config.entries[*i].key == key)
}

fn config_timeout_sec_from_string(value: &[u8]) -> Option<u64> {
    match value {
        b"menu-disabled" => Some(TIMEOUT_MENU_DISABLED),
        b"menu-force" => Some(TIMEOUT_MENU_FORCE),
        b"menu-hidden" => Some(TIMEOUT_MENU_HIDDEN),
        _ => parse_number(value).filter(|u| *u <= TIMEOUT_TYPE_MAX),
    }
}

fn config_timeout_load_from_smbios(config: &mut Config) {
    if is_confidential_vm() {
        // The host is not trusted there.
        return;
    }
    let Some(value) = smbios_find_oem_string(b"io.systemd.boot.timeout=", None) else {
        return;
    };
    match config_timeout_sec_from_string(value) {
        Some(timeout) => {
            config.timeout_sec_smbios = timeout;
            config.timeout_sec = timeout;
        }
        None => log_warning!(
            "Error parsing 'timeout' smbios option, ignoring: {}",
            Str8(value)
        ),
    }
}

fn console_mode_from_string(value: &[u8]) -> Option<i64> {
    match value {
        b"auto" => Some(CONSOLE_MODE_AUTO),
        b"max" => Some(CONSOLE_MODE_FIRMWARE_MAX),
        b"keep" => Some(CONSOLE_MODE_KEEP),
        _ => i64::try_from(parse_number(value)?)
            .ok()
            .filter(|m| *m <= CONSOLE_MODE_RANGE_MAX),
    }
}

/// Puts a value into its place if it could be parsed.
fn set<T>(place: &mut T, value: Option<T>) -> bool {
    match value {
        Some(value) => {
            *place = value;
            true
        }
        None => false,
    }
}

/// The options are also in `sd_boot_shared::bootspec`, for bootctl and others.
pub fn config_defaults_load_from_file(config: &mut Config, content: &[u8]) {
    let mut pos = 0;
    while let Some((key, value)) = line_get_key_value(content, b" \t", &mut pos) {
        let ok = match key {
            b"timeout" => {
                let timeout = config_timeout_sec_from_string(value);
                set(&mut config.timeout_sec_config, timeout)
                    && set(&mut config.timeout_sec, timeout)
            }
            b"default" | b"preferred" => {
                if value.starts_with(b"@") && !strcaseeq(value, b"@saved") {
                    log_warning!(
                        "Unsupported special entry identifier, ignoring: {}",
                        Str8(value)
                    );
                } else if key == b"default" {
                    config.entry_default_config = Some(xstr8_to_16(value));
                } else {
                    config.entry_preferred_config = Some(xstr8_to_16(value));
                }
                true
            }
            b"editor" => set(&mut config.editor, parse_boolean(value)),
            b"auto-entries" => set(&mut config.auto_entries, parse_boolean(value)),
            b"auto-firmware" => set(&mut config.auto_firmware, parse_boolean(value)),
            b"auto-poweroff" => set(&mut config.auto_poweroff, parse_boolean(value)),
            b"auto-reboot" => set(&mut config.auto_reboot, parse_boolean(value)),
            b"beep" => set(&mut config.beep, parse_boolean(value)),
            b"reboot-for-bitlocker" => set(&mut config.reboot_for_bitlocker, parse_boolean(value)),
            b"reboot-on-error" => set(
                &mut config.reboot_on_error,
                match (value, parse_boolean(value)) {
                    (b"auto", _) => Some(RebootOnError::Auto),
                    (_, Some(true)) => Some(RebootOnError::Yes),
                    (_, Some(false)) => Some(RebootOnError::No),
                    _ => None,
                },
            ),
            b"secure-boot-enroll" => set(
                &mut config.secure_boot_enroll,
                match value {
                    b"manual" => Some(secure_boot_enroll::Manual),
                    b"force" => Some(secure_boot_enroll::Force),
                    b"if-safe" => Some(secure_boot_enroll::IfSafe),
                    b"off" => Some(secure_boot_enroll::Off),
                    _ => None,
                },
            ),
            b"secure-boot-enroll-action" => set(
                &mut config.secure_boot_enroll_action,
                match value {
                    b"reboot" => Some(secure_boot_enroll_action::Reboot),
                    b"shutdown" => Some(secure_boot_enroll_action::Shutdown),
                    _ => None,
                },
            ),
            b"secure-boot-enroll-timeout-sec" => set(
                &mut config.secure_boot_enroll_timeout_sec,
                match value {
                    b"hidden" => Some(ENROLL_TIMEOUT_HIDDEN),
                    _ => parse_number(value).filter(|u| *u <= ENROLL_TIMEOUT_MAX),
                },
            ),
            b"console-mode" => set(&mut config.console_mode, console_mode_from_string(value)),
            b"log-level" => log_set_max_level_from_string(value),
            _ => true,
        };
        if !ok {
            log_warning!(
                "Error parsing '{}' config option, ignoring: {}",
                Str8(key),
                Str8(value)
            );
        }
    }
}

fn efivar_get_timeout(var: &CStr16) -> Result<u64> {
    let value = efivar_get_str16(&LOADER_GUID, var)?;
    let ascii = xstr16_to_ascii(&value).ok_or(EFI_INVALID_PARAMETER)?;
    match &ascii[..] {
        b"menu-disabled" => Ok(TIMEOUT_MENU_DISABLED),
        b"menu-force" => Ok(TIMEOUT_MENU_FORCE),
        b"menu-hidden" => Ok(TIMEOUT_MENU_HIDDEN),
        s => parse_number(s)
            .map(|u| u.min(TIMEOUT_TYPE_MAX))
            .ok_or(EFI_INVALID_PARAMETER),
    }
}

/// The settings, before there are entries.
pub fn config_load_defaults(root_dir: &File) -> Config {
    let mut config = Config::default();

    if let Ok(content) = file_read(root_dir, u!("\\loader\\loader.conf"), 0, 0) {
        // It is measured before anybody looks at it.
        let r = tpm_log_tagged_event(
            TPM2_PCR_BOOT_LOADER_CONFIG,
            &content,
            LOADER_CONF_EVENT_TAG_ID,
            u!("loader.conf"),
        );
        if let Err(err) = r {
            log_error_status!(err, "Error measuring loader.conf into TPM");
        }
        config_defaults_load_from_file(&mut config, &content);
    }

    match efivar_get_timeout(u!("LoaderConfigTimeout")) {
        Ok(timeout) => {
            config.timeout_sec_efivar = timeout;
            config.timeout_sec = timeout;
        }
        Err(EFI_NOT_FOUND) => {}
        Err(err) => {
            log_warning_status!(
                err,
                "Error reading LoaderConfigTimeout EFI variable, ignoring"
            );
        }
    }
    config_timeout_load_from_smbios(&mut config);

    let forget = |name| {
        let _ = efivar_unset(&LOADER_GUID, name, EFI_VARIABLE_NON_VOLATILE);
    };
    match efivar_get_timeout(u!("LoaderConfigTimeoutOneShot")) {
        Ok(timeout) => {
            config.timeout_sec = timeout;
            forget(u!("LoaderConfigTimeoutOneShot"));
            config.force_menu = true;
        }
        Err(EFI_NOT_FOUND) => {}
        Err(err) => {
            log_warning_status!(
                err,
                "Error reading LoaderConfigTimeoutOneShot EFI variable, ignoring"
            );
        }
    }

    let mode = efivar_get_uint64_str16(&LOADER_GUID, u!("LoaderConfigConsoleMode"));
    if let Some(mode) = mode.ok().and_then(|m| i64::try_from(m).ok()) {
        config.console_mode_efivar = mode;
    }

    // Patterns are compared with IDs in lower case.
    let entry = |name| {
        let mut value = efivar_get_str16(&LOADER_GUID, name).ok()?;
        value.make_lowercase();
        Some(value)
    };
    config.entry_oneshot = entry(u!("LoaderEntryOneShot"));
    if config.entry_oneshot.is_some() {
        forget(u!("LoaderEntryOneShot"));
    }
    config.entry_default_efivar = entry(u!("LoaderEntryDefault"));
    config.entry_preferred_efivar = entry(u!("LoaderEntryPreferred"));
    config.entry_sysfail = entry(u!("LoaderEntrySysFail"));
    for pattern in [
        &mut config.entry_default_config,
        &mut config.entry_preferred_config,
    ] {
        pattern.iter_mut().for_each(CString16::make_lowercase);
    }

    let saved = |pattern: &Option<CString16>| pattern.as_deref() == Some(u!("@saved"));
    config.use_saved_entry = saved(&config.entry_default_config);
    config.use_saved_entry_efivar = saved(&config.entry_default_efivar);
    config.use_saved_entry_preferred = saved(&config.entry_preferred_config);
    config.use_saved_entry_preferred_efivar = saved(&config.entry_preferred_efivar);
    if config.use_saved_entry
        || config.use_saved_entry_efivar
        || config.use_saved_entry_preferred
        || config.use_saved_entry_preferred_efivar
    {
        // This one was written by us, from an ID.
        config.entry_saved = efivar_get_str16(&LOADER_GUID, u!("LoaderEntryLastBooted")).ok();
    }
    config
}

/// The first entry that a pattern fits. With `check_assessment` only one that has tries left.
fn config_find_entry(
    config: &Config,
    pattern: Option<&CString16>,
    check_assessment: bool,
) -> Option<usize> {
    let pattern = pattern?;
    config.entries.iter().position(|e| {
        let bad = check_assessment && e.tries.as_ref().is_some_and(|t| t.left == 0);
        !bad && efi_fnmatch(pattern, &e.id)
    })
}

/// Tells the system if the last update of the firmware has failed.
///
/// Upstream does this after the default entry was chosen, so that `LoaderEntrySysFail` has no effect. So do we.
pub fn sysfail_process(config: &mut Config) {
    let fail_type = sysfail_check();
    if fail_type == SysFailType::NoFailure {
        return;
    }
    if let Some(reason) = sysfail_get_error_str(fail_type) {
        let _ = efivar_set_str16(&LOADER_GUID, u!("LoaderSysFailReason"), reason, 0);
    }
    config.sysfail_occurred = true;
}

pub fn config_select_default_entry(config: &mut Config) {
    let find = |pattern, check_assessment| config_find_entry(config, pattern, check_assessment);
    // For one boot, whatever else there is
    let sysfail = config.entry_sysfail.as_ref();
    let found = sysfail
        .filter(|_| config.sysfail_occurred)
        .and_then(|p| find(Some(p), false))
        .or_else(|| find(config.entry_oneshot.as_ref(), false));
    if let Some(i) = found {
        config.idx_default = i;
        return;
    }

    // First the preferred ones, which have to have tries left, then the default ones. Each time the variable counts more than the file, and
    // "@saved" stands for the last one that was booted.
    for (efivar, conf, saved_efivar, saved_conf, check_assessment) in [
        (
            &config.entry_preferred_efivar,
            &config.entry_preferred_config,
            config.use_saved_entry_preferred_efivar,
            config.use_saved_entry_preferred,
            true,
        ),
        (
            &config.entry_default_efivar,
            &config.entry_default_config,
            config.use_saved_entry_efivar,
            config.use_saved_entry,
            false,
        ),
    ] {
        let efivar = if saved_efivar {
            &config.entry_saved
        } else {
            efivar
        };
        let conf = if saved_conf {
            &config.entry_saved
        } else {
            conf
        };
        if let Some(i) = find(efivar.as_ref(), check_assessment) {
            config.idx_default = i;
            config.idx_default_efivar = Some(i);
            return;
        }
        if let Some(i) = find(conf.as_ref(), check_assessment) {
            config.idx_default = i;
            return;
        }
    }

    // The first one that is not a tool, and no profile but the default one
    let first = config
        .entries
        .iter()
        .position(|e| e.profile == 0 && e.kind.may_auto_select());
    config.idx_default = first.unwrap_or(0);
    if first.is_none() && config.timeout_sec == 0 {
        // Then the user has to choose.
        config.timeout_sec = 10;
    }
}

#[cfg(test)]
#[path = "../tests/boot/config.rs"]
mod tests;
