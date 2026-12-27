//! The part of `src/login/logind-dbus.c` about what happens after a reboot: the parameter for the kernel, the setup of
//! the firmware, and the boot loader.

use nix::unistd::{AccessFlags, access, unlink};
use sd_basic::efi_api::{
    efi_get_reboot_to_firmware, efi_reboot_to_firmware_supported, efi_set_reboot_to_firmware,
};
use sd_basic::efi_loader::{
    EfiLoaderFeatures, efi_loader_entry_name_valid, efi_loader_get_config_timeout_one_shot,
    efi_loader_get_features, efi_loader_update_entry_one_shot_cache,
};
use sd_basic::efivars::{efi_loader_variable, efi_set_variable, efi_set_variable_string};
use sd_basic::env_util::getenv_bool;
use sd_basic::fileio::{WriteStringFileFlags, read_one_line_file, write_string_file};
use sd_basic::fs_util::touch;
use sd_basic::parse_util::safe_atou64;
use sd_basic::reboot_util::{reboot_parameter_is_valid, update_reboot_parameter_and_warn};
use sd_basic::time::USEC_PER_SEC;
use sd_basic::virt::{Virtualization, detect_container};
use sd_basic::{Errno, Result, log_warning, log_warning_errno};
use sd_boot_shared::bootspec::{
    BootConfig, boot_config_augment_from_loader, boot_config_find_entry, boot_config_load_auto,
};
use sd_bus::names::SD_BUS_ERROR_NOT_SUPPORTED;
use sd_bus::{BusResult, Error, Message};
use sd_daemon_shared::bus_polkit::bus_verify_polkit_async;

use crate::logind::Manager;
use crate::logind_core::manager_read_efi_boot_loader_entries;
use crate::logind_dbus::{BusObject, invalid_args, reply, return_test_polkit};

const FIRMWARE_SETUP: &str = "/run/systemd/reboot-to-firmware-setup";
const BOOT_LOADER_MENU: &str = "/run/systemd/reboot-to-boot-loader-menu";
const BOOT_LOADER_ENTRY: &str = "/run/systemd/reboot-to-boot-loader-entry";

/// How to pass something on to the next boot.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Means {
    Efi,
    /// A variable in our environment says that somebody looks at a file in /run/.
    File,
    None,
}

impl Means {
    fn new(variable: &str) -> Self {
        match getenv_bool(variable) {
            Err(Errno::ENXIO) => Self::Efi,
            Err(e) => {
                log_warning_errno!(e, "Failed to parse ${variable}");
                Self::None
            }
            Ok(true) => Self::File,
            Ok(false) => Self::None,
        }
    }

    /// The same, and `None` if it is up to a boot loader that cannot do it.
    fn with_loader_feature(variable: &str, feature: EfiLoaderFeatures, what: &str) -> Self {
        let means = Self::new(variable);
        if means != Self::Efi {
            return means;
        }
        match efi_loader_get_features() {
            Ok(features) if features.contains(feature) => Self::Efi,
            Ok(_) => Self::None,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to determine whether reboot to boot loader {what} is supported"
                );
                Self::None
            }
        }
    }
}

fn not_supported<T>(message: &str) -> BusResult<T> {
    Err(Error::new(SD_BUS_ERROR_NOT_SUPPORTED, message))
}

fn unlink_if_exists(path: &str) -> Result {
    match unlink(path) {
        Err(Errno::ENOENT) => Ok(()),
        r => r,
    }
}

fn write_run_file(path: &str, line: &str) -> Result {
    let flags =
        WriteStringFileFlags::CREATE | WriteStringFileFlags::ATOMIC | WriteStringFileFlags::LABEL;
    write_string_file(path, line, flags)
}

fn read_run_file(path: &str) -> Option<String> {
    match read_one_line_file(path) {
        Ok(v) => Some(v),
        Err(e) => {
            if e != Errno::ENOENT {
                log_warning_errno!(e, "Failed to read {path}");
            }
            None
        }
    }
}

// The parameter

pub fn method_set_reboot_parameter(m: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    let arg: &str = message.read()?;
    if !reboot_parameter_is_valid(arg) {
        return invalid_args(format!("Invalid reboot parameter '{arg}'."));
    }
    if detect_container()? != Virtualization::None {
        return not_supported("Reboot parameter not supported in containers, refusing.");
    }
    if !bus_verify_polkit_async(
        m,
        message,
        "org.freedesktop.login1.set-reboot-parameter",
        &[],
    )? {
        return Ok(());
    }
    update_reboot_parameter_and_warn(Some(arg), false)?;
    reply(message, &())
}

pub fn method_can_reboot_parameter(_: &mut Manager, _: &BusObject, message: &Message) -> BusResult {
    // A container is only started again, the kernel does not get to see it.
    if detect_container()? != Virtualization::None {
        return reply(message, &("na",));
    }
    return_test_polkit(message, "org.freedesktop.login1.set-reboot-parameter")
}

// The setup of the firmware

pub fn reboot_to_firmware_setup() -> bool {
    match Means::new("SYSTEMD_REBOOT_TO_FIRMWARE_SETUP") {
        Means::Efi => match efi_get_reboot_to_firmware() {
            Ok(b) => b,
            Err(Errno::EOPNOTSUPP) => false,
            Err(e) => {
                log_warning_errno!(e, "Failed to determine reboot-to-firmware-setup state");
                false
            }
        },
        Means::File => match access(FIRMWARE_SETUP, AccessFlags::F_OK) {
            Ok(()) => true,
            Err(Errno::ENOENT) => false,
            Err(e) => {
                log_warning_errno!(e, "Failed to check whether {FIRMWARE_SETUP} exists");
                false
            }
        },
        Means::None => false,
    }
}

pub fn method_set_reboot_to_firmware_setup(
    m: &mut Manager,
    _: &BusObject,
    message: &Message,
) -> BusResult {
    const UNSUPPORTED: &str = "Firmware does not support boot into firmware.";
    let b: bool = message.read()?;

    let means = Means::new("SYSTEMD_REBOOT_TO_FIRMWARE_SETUP");
    match means {
        Means::Efi => match efi_reboot_to_firmware_supported() {
            Ok(()) => (),
            Err(Errno::EOPNOTSUPP) => return not_supported(UNSUPPORTED),
            Err(e) => return Err(e.into()),
        },
        Means::File => (),
        Means::None => return not_supported(UNSUPPORTED),
    }
    if !bus_verify_polkit_async(
        m,
        message,
        "org.freedesktop.login1.set-reboot-to-firmware-setup",
        &[],
    )? {
        return Ok(());
    }

    if means == Means::Efi {
        efi_set_reboot_to_firmware(b)?;
    } else if b {
        touch(FIRMWARE_SETUP)?;
    } else {
        unlink_if_exists(FIRMWARE_SETUP)?;
    }
    reply(message, &())
}

pub fn method_can_reboot_to_firmware_setup(
    _: &mut Manager,
    _: &BusObject,
    message: &Message,
) -> BusResult {
    match Means::new("SYSTEMD_REBOOT_TO_FIRMWARE_SETUP") {
        Means::Efi => {
            if let Err(e) = efi_reboot_to_firmware_supported() {
                if e != Errno::EOPNOTSUPP {
                    log_warning_errno!(
                        e,
                        "Failed to determine whether reboot to firmware is supported"
                    );
                }
                return reply(message, &("na",));
            }
        }
        Means::File => (),
        Means::None => return reply(message, &("na",)),
    }
    return_test_polkit(
        message,
        "org.freedesktop.login1.set-reboot-to-firmware-setup",
    )
}

// The menu of the boot loader

/// For how long it is to be shown the next time, 0 for as long as it takes, and `u64::MAX` for not at all.
pub fn reboot_to_boot_loader_menu() -> u64 {
    match Means::new("SYSTEMD_REBOOT_TO_BOOT_LOADER_MENU") {
        Means::Efi => match efi_loader_get_config_timeout_one_shot() {
            Ok(x) => x,
            Err(e) => {
                if e != Errno::ENOENT {
                    log_warning_errno!(
                        e,
                        "Failed to read LoaderConfigTimeoutOneShot variable, ignoring"
                    );
                }
                u64::MAX
            }
        },
        Means::File => read_run_file(BOOT_LOADER_MENU).map_or(u64::MAX, |v| {
            safe_atou64(&v).unwrap_or_else(|e| {
                log_warning_errno!(e, "Failed to parse {BOOT_LOADER_MENU}");
                u64::MAX
            })
        }),
        Means::None => u64::MAX,
    }
}

fn menu_means() -> Means {
    let feature = EfiLoaderFeatures::CONFIG_TIMEOUT_ONE_SHOT;
    Means::with_loader_feature("SYSTEMD_REBOOT_TO_BOOT_LOADER_MENU", feature, "menu")
}

pub fn method_set_reboot_to_boot_loader_menu(
    m: &mut Manager,
    _: &BusObject,
    message: &Message,
) -> BusResult {
    let x: u64 = message.read()?;
    let means = menu_means();
    if means == Means::None {
        return not_supported("Boot loader does not support boot into boot loader menu.");
    }
    if !bus_verify_polkit_async(
        m,
        message,
        "org.freedesktop.login1.set-reboot-to-boot-loader-menu",
        &[],
    )? {
        return Ok(());
    }

    if means == Means::Efi {
        let variable = efi_loader_variable("LoaderConfigTimeoutOneShot");
        match x {
            u64::MAX => efi_set_variable(&variable, &[])?,
            x => efi_set_variable_string(&variable, &x.div_ceil(USEC_PER_SEC).to_string())?,
        }
    } else {
        match x {
            u64::MAX => unlink_if_exists(BOOT_LOADER_MENU)?,
            x => write_run_file(BOOT_LOADER_MENU, &x.to_string())?,
        }
    }
    reply(message, &())
}

pub fn method_can_reboot_to_boot_loader_menu(
    _: &mut Manager,
    _: &BusObject,
    message: &Message,
) -> BusResult {
    if menu_means() == Means::None {
        return reply(message, &("na",));
    }
    return_test_polkit(
        message,
        "org.freedesktop.login1.set-reboot-to-boot-loader-menu",
    )
}

// The entry the boot loader is to start

pub fn reboot_to_boot_loader_entry(m: &mut Manager) -> Option<String> {
    match Means::new("SYSTEMD_REBOOT_TO_BOOT_LOADER_ENTRY") {
        Means::Efi => {
            let (cache, stat) = (
                &mut m.efi_loader_entry_one_shot,
                &mut m.efi_loader_entry_one_shot_stat,
            );
            match efi_loader_update_entry_one_shot_cache(cache, stat) {
                Ok(()) => cache.clone(),
                Err(e) => {
                    if e != Errno::ENOENT {
                        log_warning_errno!(
                            e,
                            "Failed to read LoaderEntryOneShot variable, ignoring"
                        );
                    }
                    None
                }
            }
        }
        Means::File => read_run_file(BOOT_LOADER_ENTRY).filter(|v| {
            let valid = efi_loader_entry_name_valid(v);
            if !valid {
                log_warning!("{BOOT_LOADER_ENTRY} is not valid, ignoring.");
            }
            valid
        }),
        Means::None => None,
    }
}

fn entry_means() -> Means {
    Means::with_loader_feature(
        "SYSTEMD_REBOOT_TO_BOOT_LOADER_ENTRY",
        EfiLoaderFeatures::ENTRY_ONESHOT,
        "entry",
    )
}

/// What is on the boot partitions, and what the boot loader found by itself.
fn boot_config(m: &mut Manager) -> Result<BootConfig> {
    let mut config = BootConfig::default();
    match boot_config_load_auto(&mut config, None, None) {
        // There are no boot partitions.
        Ok(()) | Err(Errno::ENOKEY) => (),
        Err(e) => return Err(e),
    }
    if manager_read_efi_boot_loader_entries(m).is_ok() {
        boot_config_augment_from_loader(&mut config, &m.efi_boot_loader_entries, true);
    }
    Ok(config)
}

pub fn boot_loader_entries(m: &mut Manager) -> Result<Vec<String>> {
    Ok(boot_config(m)?.entries.into_iter().map(|e| e.id).collect())
}

pub fn method_set_reboot_to_boot_loader_entry(
    m: &mut Manager,
    _: &BusObject,
    message: &Message,
) -> BusResult {
    let v: &str = message.read()?;
    if !v.is_empty() {
        if !efi_loader_entry_name_valid(v) {
            return invalid_args(format!(
                "Boot loader entry name '{v}' is not valid, refusing."
            ));
        }
        if boot_config_find_entry(&mut boot_config(m)?, v).is_none() {
            return not_supported(&format!("Boot loader entry '{v}' is not known."));
        }
    }

    let means = entry_means();
    if means == Means::None {
        return not_supported("Loader does not support boot into boot loader entry.");
    }
    if !bus_verify_polkit_async(
        m,
        message,
        "org.freedesktop.login1.set-reboot-to-boot-loader-entry",
        &[],
    )? {
        return Ok(());
    }

    match (means, v) {
        (Means::Efi, "") => efi_set_variable(&efi_loader_variable("LoaderEntryOneShot"), &[])?,
        (Means::Efi, v) => efi_set_variable_string(&efi_loader_variable("LoaderEntryOneShot"), v)?,
        (_, "") => unlink_if_exists(BOOT_LOADER_ENTRY)?,
        (_, v) => write_run_file(BOOT_LOADER_ENTRY, v)?,
    }
    reply(message, &())
}

pub fn method_can_reboot_to_boot_loader_entry(
    _: &mut Manager,
    _: &BusObject,
    message: &Message,
) -> BusResult {
    if entry_means() == Means::None {
        return reply(message, &("na",));
    }
    return_test_polkit(
        message,
        "org.freedesktop.login1.set-reboot-to-boot-loader-entry",
    )
}
