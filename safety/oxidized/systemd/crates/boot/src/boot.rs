//! `src/boot/boot.c`: systemd-boot. It finds what there is to boot, lets the user choose, and starts it.

mod config;
mod entries;
mod menu;
mod start;

use self::config::*;
use self::entries::*;
use self::menu::menu_run;
use crate::config::GIT_VERSION;
use crate::console::console_key_read;
use crate::device_path_util::device_path_to_str;
use crate::drivers::load_drivers;
use crate::efi::*;
use crate::efi_efivars::*;
use crate::efi_log::log_set_max_level_from_smbios;
use crate::efi_string::CStr16;
use crate::export_vars::export_common_variables;
use crate::firmware::{reset_system, stall};
use crate::measure_smbios::measure_smbios;
use crate::proto::file_io::File;
use crate::proto::loaded_image::LoadedImage;
use crate::random_seed::process_random_seed;
use crate::shim::shim_retain_protocol;
use crate::ticks::time_usec;
use crate::util::open_volume;
use crate::vmm::{is_direct_boot, vmm_open};

/// Asks the firmware for its menu at the next start.
fn set_reboot_into_firmware() -> Result {
    let (vendor, name) = (&EFI_GLOBAL_VARIABLE_GUID, u!("OsIndications"));
    let osind = efivar_get_uint64_le(vendor, name).unwrap_or(0);
    if osind & EFI_OS_INDICATIONS_BOOT_TO_FW_UI != 0 {
        return Ok(());
    }
    let osind = osind | EFI_OS_INDICATIONS_BOOT_TO_FW_UI;
    efivar_set_uint64_le(vendor, name, osind, EFI_VARIABLE_NON_VOLATILE)
        .map_err(|err| log_warning_status!(err, "Error setting OsIndications, ignoring"))
}

/// Restarts the computer or turns it off.
fn reset(kind: EFI_RESET_TYPE) -> ! {
    reset_system(kind);
    #[expect(clippy::panic, reason = "upstream has this assertion")]
    {
        panic!("Code should not be reached");
    }
}

fn call_poweroff_system(_: &BootEntry, _: &File, _: EFI_HANDLE) -> Result {
    reset(EfiResetShutdown)
}

fn call_reboot_system(_: &BootEntry, _: &File, _: EFI_HANDLE) -> Result {
    reset(EfiResetCold)
}

fn call_reboot_into_firmware(_: &BootEntry, _: &File, _: EFI_HANDLE) -> Result {
    set_reboot_into_firmware()?;
    reset(EfiResetCold)
}

/// Tells the system which entry it is, and remembers it if the next boot should have the same one.
fn save_selected_entry(config: &Config, entry: &BootEntry) {
    if !entry.kind.save_entry() {
        return;
    }
    let _ = efivar_set_str16(&LOADER_GUID, u!("LoaderEntrySelected"), &entry.id, 0);
    if config.entry_oneshot.as_ref() == Some(&entry.id) {
        return;
    }

    let name = u!("LoaderEntryLastBooted");
    if config.use_saved_entry_efivar
        || config.entry_default_efivar.is_none() && config.use_saved_entry
    {
        // Not again if it is the same, that wears out the memory of the firmware.
        if config.entry_saved.as_ref() != Some(&entry.id) {
            let _ = efivar_set_str16(&LOADER_GUID, name, &entry.id, EFI_VARIABLE_NON_VOLATILE);
        }
    } else {
        let _ = efivar_unset(&LOADER_GUID, name, EFI_VARIABLE_NON_VOLATILE);
    }
}

fn export_loader_variables(init_usec: u64) {
    use crate::efi_efivars::loader_feature::*;

    const FEATURES: u64 = CONFIG_TIMEOUT
        | CONFIG_TIMEOUT_ONE_SHOT
        | ENTRY_DEFAULT
        | ENTRY_PREFERRED
        | ENTRY_ONESHOT
        | BOOT_COUNTING
        | XBOOTLDR
        | RANDOM_SEED
        | LOAD_DRIVER
        | SORT_KEY
        | SAVED_ENTRY
        | DEVICETREE
        | SECUREBOOT_ENROLL
        | RETAIN_SHIM
        | MENU_DISABLE
        | MULTI_PROFILE_UKI
        | REPORT_URL
        | TYPE1_UKI
        | TYPE1_UKI_URL
        | TPM2_ACTIVE_PCR_BANKS
        | KEYBOARD_LAYOUT
        | SMBIOS_MEASURED;

    efivar_set_time_usec(&LOADER_GUID, u!("LoaderTimeInitUSec"), init_usec);
    let info = u!("systemd-boot ", GIT_VERSION);
    let _ = efivar_set_str16(&LOADER_GUID, u!("LoaderInfo"), info, 0);
    let _ = efivar_set_uint64_le(&LOADER_GUID, u!("LoaderFeatures"), FEATURES, 0);
}

/// Reads the configuration and finds all entries.
fn config_load_all_entries(
    loaded_image: LoadedImage,
    loaded_image_path: Option<&CStr16>,
    root_dir: &File,
) -> Config {
    let device = loaded_image.DeviceHandle;
    let mut config = config_load_defaults(root_dir);

    config_load_type2_entries(&mut config, device, root_dir);
    config_load_type1_entries(&mut config, device, root_dir, loaded_image_path);
    config_load_xbootldr(&mut config, device);
    config_load_smbios_entries(&mut config, device, root_dir, loaded_image_path);
    crate::util::sort_pointer_array(&mut config.entries, boot_entry_compare);

    // What we know without a configuration comes last.
    config_add_auto_entries(&mut config, device, root_dir, loaded_image_path);
    config_add_system_entries(&mut config);
    let _ = secure_boot_discover_keys(&mut config, root_dir);

    if !config.entries.is_empty() {
        config_write_entries_to_variable(&config);
        generate_boot_entry_titles(&mut config);
        config_select_default_entry(&mut config);
    }
    config
}

/// The file system with the configuration.
fn discover_root_dir(loaded_image: LoadedImage) -> Result<File> {
    if !is_direct_boot(loaded_image.DeviceHandle) {
        return open_volume(loaded_image.DeviceHandle);
    }
    let (device, root_dir) = vmm_open()?;
    loaded_image.set_device_handle(device);
    Ok(root_dir)
}

/// Returns if the user leaves the menu, or an entry could not be started.
pub fn run(image: EFI_HANDLE) -> Result {
    // Before loader.conf is read, so that one can see what goes on until then.
    log_set_max_level_from_smbios();
    let init_usec = time_usec();

    let loaded_image = LoadedImage::of(image)
        .map_err(|err| log_error_status!(err, "Error getting a LoadedImageProtocol handle"))?;
    let root_dir = discover_root_dir(loaded_image).inspect_err(|err| {
        log_error_status!(*err, "Unable to open root directory");
        if *err == EFI_UNSUPPORTED {
            log_info!(
                "| Note that invoking systemd-boot directly as UEFI network boot NBP is not\n\
                 | supported. Instead of booting the systemd-boot PE binary (i.e. an .efi file)\n\
                 | via the network, use an EFI GPT disk image (i.e. a file with .img suffix)\n\
                 | containing systemd-boot instead."
            );
        }
    })?;

    // The stub needs shim to check addons.
    shim_retain_protocol();
    export_common_variables(loaded_image);
    export_loader_variables(init_usec);
    measure_smbios();
    let _ = load_drivers(image, loaded_image, &root_dir);

    let loaded_image_path = loaded_image
        .file_path()
        .and_then(|path| device_path_to_str(&path).ok());
    let path = loaded_image_path.as_deref();
    let mut config = config_load_all_entries(loaded_image, path, &root_dir);
    sysfail_process(&mut config);

    if config.entries.is_empty() {
        return Err(log_error_synthetic!(
            EFI_NOT_FOUND,
            "No loader found. Configuration files in \\loader\\entries\\*.conf are needed."
        ));
    }

    let mut menu = false;
    if config.force_menu
        || ![TIMEOUT_MENU_HIDDEN, TIMEOUT_MENU_DISABLED].contains(&config.timeout_sec)
    {
        menu = true;
    } else if config.timeout_sec != TIMEOUT_MENU_DISABLED
        // The input of the firmware may not work at once, so there are 100 ms.
        && let Ok(key) = console_key_read(100 * 1000)
    {
        match entry_lookup_key(&config, config.idx_default, key.unicode) {
            Some(i) => config.idx_default = i,
            None => menu = true,
        }
    }

    loop {
        let mut chosen = config.idx_default;
        if menu {
            efivar_set_time_usec(&LOADER_GUID, u!("LoaderTimeMenuUSec"), 0);
            match menu_run(&mut config, path) {
                Some(i) => chosen = i,
                None => return Ok(()),
            }
        }

        let _ = boot_entry_bump_counters(&mut config.entries[chosen]);
        let entry = &config.entries[chosen];
        save_selected_entry(&config, entry);
        if entry.kind.process_random_seed() {
            let _ = process_random_seed(&root_dir);
        }

        if let Err(err) = (entry.call)(entry, &root_dir, image) {
            let more_tries = entry.tries.as_ref().is_some_and(|t| t.left > 0);
            if config.reboot_on_error == RebootOnError::Yes
                || config.reboot_on_error == RebootOnError::Auto && more_tries
            {
                printf!("Failed to start boot entry. Rebooting in 5s.\n");
                stall(5 * 1000 * 1000);
                reset(EfiResetCold);
            }
            return Err(err);
        }

        // The program has ended.
        menu = true;
        config.timeout_sec = 0;
    }
}

#[cfg(test)]
#[path = "tests/boot/oracle.rs"]
mod oracle;
