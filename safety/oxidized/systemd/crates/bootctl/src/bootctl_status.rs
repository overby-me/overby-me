//! `src/bootctl/bootctl-status.c`

use std::os::fd::AsFd;

use nix::fcntl::{OFlag, openat};
use nix::sys::stat::Mode;
use nix::unistd::{AccessFlags, access};
use sd_basic::ansi_color::{
    ansi_green, ansi_grey, ansi_highlight, ansi_highlight_green, ansi_highlight_red,
    ansi_highlight_yellow, ansi_normal, ansi_underline,
};
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::efi_api::{
    efi_get_boot_option, efi_get_boot_options, efi_get_boot_order, efi_get_reboot_to_firmware,
};
use sd_basic::efi_loader::{
    EfiLoaderFeatures as L, EfiStubFeatures as F, efi_loader_get_device_part_uuid,
    efi_loader_get_features, efi_measured_os, efi_measured_uki, efi_stub_get_device_part_uuid,
    efi_stub_get_features,
};
use sd_basic::efivars::{
    SecureBootMode, efi_get_secure_boot_mode, efi_get_variable_path, efi_get_variable_string,
    efi_loader_variable, efi_tilt_backslashes, efivar_path,
};
use sd_basic::errno::strerror;
use sd_basic::fd_util::fd_reopen;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::id128::Id128;
use sd_basic::locale_setup::{LocaleLangFromEfiFlags, locale_lang_from_efi};
use sd_basic::log::LOG_DEBUG;
use sd_basic::path_util::{path_join, skip_leading_slash};
use sd_basic::string_util::{enabled_disabled, endswith_no_case, yes_no};
use sd_basic::tpm2_util::{Tpm2Support, tpm2_support_full};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_error_errno_field, log_info,
    log_warning_errno,
};
use sd_boot_shared::bootspec::{
    BootConfig, LoaderConfStatus, boot_config_default_entry, boot_entry_to_json, show_boot_entries,
    show_boot_entry,
};
use sd_shared::log_error_synthetic;
use sd_shared::pager::pager_open;
use sd_varlink::json::{Builder, Value};
use sd_varlink::{Link, MethodFlags};

use crate::bootctl_util::{
    gather, get_efi_arch, get_file_version, settle_entry_token, touch_variables,
};
use crate::bootspec_util::{Place, boot_config_load_and_select};
use crate::{Args, acquire_esp, acquire_xbootldr, arg_dollar_boot_path};

fn partuuid(id: Id128) -> String {
    format!("/dev/disk/by-partuuid/{}", id.to_uuid_string())
}

fn print_heading(heading: &str) {
    println!("{}{heading}:{}", ansi_underline(), ansi_normal());
}

fn status_entries(
    args: &mut Args,
    config: &BootConfig,
    esp_partition_uuid: Id128,
    xbootldr_partition_uuid: Id128,
) {
    let normal = ansi_normal();
    let dollar_boot = format!("{}$BOOT{normal}", ansi_green());
    let esp_path = args.esp_path.clone().unwrap_or_else(|| "(null)".to_owned());
    print_heading("Boot Loader Entry Locations");

    let mut notes = Vec::new();
    if esp_partition_uuid != Id128::NULL {
        notes.push(partuuid(esp_partition_uuid));
    }
    if args.xbootldr_path.is_none() {
        notes.push(dollar_boot.clone());
    }
    let notes = if notes.is_empty() {
        String::new()
    } else {
        format!(" ({})", notes.join(", "))
    };
    println!("          ESP: {esp_path}{notes}");

    if config.loader_conf_status != LoaderConfStatus::NotLoaded {
        let error = match config.loader_conf_status {
            LoaderConfStatus::Failed(e) => {
                let color = if e == Errno::ENOENT {
                    ansi_grey()
                } else {
                    ansi_highlight_yellow()
                };
                format!(": {color}{}{normal}", strerror(e))
            }
            _ => String::new(),
        };
        println!(
            "       config: {}{esp_path}/{normal}/loader/loader.conf{error}",
            ansi_grey()
        );
    }

    if let Some(xbootldr_path) = &args.xbootldr_path {
        let device = if xbootldr_partition_uuid == Id128::NULL {
            String::new()
        } else {
            format!("{}, ", partuuid(xbootldr_partition_uuid))
        };
        println!("     XBOOTLDR: {xbootldr_path} ({device}{dollar_boot})");
    }

    if let Ok(token) = settle_entry_token(args) {
        println!("        token: {token}");
    }
    println!();

    match boot_config_default_entry(config) {
        None => {
            println!(
                "{} entries, no entry could be determined as default.",
                config.entries.len()
            );
        }
        Some(entry) => {
            print_heading("Default Boot Loader Entry");
            if show_boot_entry(config, entry, false, false, false).is_some() {
                println!("\nWARNING: default boot entry is broken");
            }
        }
    }
}

fn print_efi_option(args: &Args, id: u16, n_printed: &mut u32, in_order: bool) {
    let option = match efi_get_boot_option(id) {
        Err(Errno::ENOENT) => {
            log_debug_errno!(
                Errno::ENOENT,
                "Boot option 0x{id:04X} referenced but missing, ignoring"
            );
            return;
        }
        Err(e) => {
            log_error_errno!(e, "Failed to read boot option 0x{id:04X}");
            return;
        }
        Ok(option) => option,
    };
    let Some(path) = option.path.filter(|_| option.partition != Id128::NULL) else {
        log_debug!("Ignoring boot entry 0x{id:04X} without partition information.");
        return;
    };
    let path = efi_tilt_backslashes(&path);

    let normal = ansi_normal();
    if *n_printed == 0 {
        print_heading("Boot Loaders Listed in EFI Variables");
    }
    println!(
        "        Title: {}{}{normal}",
        ansi_highlight(),
        option.title
    );
    println!("           ID: 0x{id:04X}");
    println!(
        "       Status: {}active{}",
        if option.active { "" } else { "in" },
        if in_order { ", boot-order" } else { "" }
    );
    println!("    Partition: {}", partuuid(option.partition));
    println!(
        "         File: {}{}{}/{normal}{path}",
        glyph(Glyph::TreeRight),
        ansi_grey(),
        args.esp_path.as_deref().unwrap_or("(null)")
    );
    println!();
    *n_printed += 1;
}

fn status_variables(args: &Args) -> Result {
    let options = efi_get_boot_options().map_err(|e| match e {
        Errno::ENOENT => log_error_errno_field!(
            e,
            "Failed to access EFI variables, efivarfs needs to be available at /sys/firmware/efi/efivars/."
        ),
        e => log_error_errno!(e, "Failed to read EFI boot entries"),
    })?;
    let order = match efi_get_boot_order() {
        Err(Errno::ENOENT) => Vec::new(),
        r => r.map_err(|e| log_error_errno!(e, "Failed to read EFI boot order"))?,
    };

    let mut n_printed = 0;
    for id in &order {
        print_efi_option(args, *id, &mut n_printed, true);
    }
    for id in options.iter().filter(|id| !order.contains(id)) {
        print_efi_option(args, *id, &mut n_printed, false);
    }
    if n_printed == 0 {
        println!("No boot loaders listed in EFI Variables.\n");
    }
    Ok(())
}

/// The lines about files are a tree, so the last one can only be printed when it is known to be the last.
#[derive(Default)]
struct Binaries {
    previous: Option<String>,
    printed: bool,
}

impl Binaries {
    fn print_previous(&mut self, branch: Glyph) {
        if let Some(previous) = self.previous.take() {
            let title = if self.printed { "     " } else { "File:" };
            println!("         {title} {}{previous}", glyph(branch));
            self.printed = true;
        }
    }
}

/// Returns how many there are.
fn enumerate_binaries(esp_path: &str, path: &str, binaries: &mut Binaries) -> Result<usize> {
    let flags =
        ChaseFlags::PREFIX_ROOT | ChaseFlags::PROHIBIT_SYMLINKS | ChaseFlags::TRIGGER_AUTOFS;
    let r = chase(path, Some(esp_path), flags).and_then(|c| {
        let fd = fd_reopen(
            c.fd.ok_or(Errno::EBADF)?.as_fd(),
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        )?;
        nix::dir::Dir::from_fd(fd)
    });
    let mut d = match r {
        Err(Errno::ENOENT) => return Ok(0),
        r => r.map_err(|e| {
            log_error_errno!(
                e,
                "Failed to read \"{esp_path}/{}\"",
                skip_leading_slash(path)
            )
        })?,
    };

    let mut c = 0;
    for de in sd_basic::dirent_util::read_entries(&mut d).unwrap_or_default() {
        let name = de.name.to_string_lossy();
        if endswith_no_case(&name, ".efi").is_none() {
            continue;
        }
        let fd = match openat(
            &d,
            de.name.as_c_str(),
            OFlag::O_RDONLY | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Err(Errno::ENOENT) => continue,
            r => r.map_err(|e| log_error_errno!(e, "Failed to open file '{name}' for reading"))?,
        };
        let version = match get_file_version(fd.as_fd()) {
            Ok(v) => format!(" ({}{v}{})", ansi_highlight(), ansi_normal()),
            Err(Errno::ESRCH) => String::new(),
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to get file version of '{name}'"
                ));
            }
        };

        binaries.print_previous(Glyph::TreeBranch);
        binaries.previous = Some(format!(
            "{}{esp_path}/{}/{path}/{name}{version}",
            ansi_grey(),
            ansi_normal()
        ));
        c += 1;
    }
    Ok(c)
}

fn status_binaries(args: &Args, esp_path: &str, partition: Id128) -> Result {
    print_heading("Available Boot Loaders on ESP");
    let device = if partition == Id128::NULL {
        String::new()
    } else {
        format!(" ({})", partuuid(partition))
    };
    println!("          ESP: {esp_path}{device}");

    let mut binaries = Binaries::default();
    let r = enumerate_binaries(esp_path, "EFI/systemd", &mut binaries)
        .and_then(|r| Ok((r, enumerate_binaries(esp_path, "EFI/BOOT", &mut binaries)?)));
    let (r, k) = match r {
        Ok(counts) => counts,
        Err(e) => {
            println!(
                "         File: (can't access {esp_path}: {})\n",
                strerror(e)
            );
            return Err(e);
        }
    };
    binaries.print_previous(Glyph::TreeRight);

    if r == 0 && !args.quiet {
        log_info!("systemd-boot not installed in ESP.");
    }
    if k == 0 && !args.quiet {
        log_info!("No default/fallback boot loader installed in ESP.");
    }
    println!();
    Ok(())
}

fn get_and_warn(name: &str, get: fn(&str) -> Result<String>) -> Option<String> {
    let variable = efi_loader_variable(name);
    match get(&variable) {
        Ok(v) => Some(v),
        Err(e) => {
            if e != Errno::ENOENT {
                log_warning_errno!(e, "Failed to read EFI variable '{variable}', ignoring");
            }
            None
        }
    }
}

fn get_string(name: &str) -> Option<String> {
    get_and_warn(name, efi_get_variable_string)
}

const LOADER_FLAGS: &[(L, &str)] = &[
    (L::BOOT_COUNTING, "Boot counting"),
    (L::CONFIG_TIMEOUT, "Menu timeout control"),
    (L::CONFIG_TIMEOUT_ONE_SHOT, "One-shot menu timeout control"),
    (L::ENTRY_DEFAULT, "Default entry control"),
    (L::ENTRY_ONESHOT, "One-shot entry control"),
    (L::XBOOTLDR, "Support for XBOOTLDR partition"),
    (L::RANDOM_SEED, "Support for passing random seed to OS"),
    (L::LOAD_DRIVER, "Load drop-in drivers"),
    (L::SORT_KEY, "Support Type #1 sort-key field"),
    (L::SAVED_ENTRY, "Support @saved pseudo-entry"),
    (L::DEVICETREE, "Support Type #1 devicetree field"),
    (L::SECUREBOOT_ENROLL, "Enroll SecureBoot keys"),
    (L::RETAIN_SHIM, "Retain SHIM protocols"),
    (L::MENU_DISABLE, "Menu can be disabled"),
    (L::MULTI_PROFILE_UKI, "Multi-Profile UKIs are supported"),
    (L::REPORT_URL, "Loader reports network boot URL"),
    (L::TYPE1_UKI, "Support Type #1 uki field"),
    (L::TYPE1_UKI_URL, "Support Type #1 uki-url field"),
    (
        L::TPM2_ACTIVE_PCR_BANKS,
        "Loader reports active TPM2 PCR banks",
    ),
    (
        L::KEYBOARD_LAYOUT,
        "Loader reports firmware keyboard layout",
    ),
    (L::SMBIOS_MEASURED, "Loader measures SMBIOS information"),
];

const STUB_FLAGS: &[(F, &str)] = &[
    (
        F::REPORT_BOOT_PARTITION,
        "Stub reports loader partition information",
    ),
    (
        F::REPORT_STUB_PARTITION,
        "Stub reports stub partition information",
    ),
    (F::REPORT_URL, "Stub reports network boot URL"),
    (
        F::PICK_UP_CREDENTIALS,
        "Picks up credentials from boot partition",
    ),
    (
        F::PICK_UP_SYSEXTS,
        "Picks up system extension images from boot partition",
    ),
    (
        F::PICK_UP_CONFEXTS,
        "Picks up configuration extension images from boot partition",
    ),
    (F::THREE_PCRS, "Measures kernel+command line+sysexts"),
    (F::RANDOM_SEED, "Support for passing random seed to OS"),
    (F::CMDLINE_ADDONS, "Pick up .cmdline from addons"),
    (F::CMDLINE_SMBIOS, "Pick up .cmdline from SMBIOS Type 11"),
    (F::DEVICETREE_ADDONS, "Pick up .dtb from addons"),
    (F::MULTI_PROFILE_UKI, "Stub understands profile selector"),
    (F::SMBIOS_MEASURED, "Stub measures SMBIOS information"),
];

fn print_features(features: impl Iterator<Item = (bool, &'static str)>) {
    for (i, (good, name)) in features.enumerate() {
        let title = if i == 0 {
            "       Features: "
        } else {
            "                 "
        };
        let (color, mark) = if good {
            (ansi_highlight_green(), glyph(Glyph::CheckMark))
        } else {
            (ansi_highlight_red(), glyph(Glyph::CrossMark))
        };
        println!("{title}{color}{mark}{} {name}", ansi_normal());
    }
}

/// A line of the section about the system.
fn print_system(name: &str, value: &str) {
    println!("{name:>14}: {value}");
}

/// A line about something that is active, not, or cannot be determined.
fn print_state(name: &str, r: Result<bool>, color: &str, active: &str, inactive: &str) {
    let normal = ansi_normal();
    let value = match r {
        Ok(true) => format!("{color}{active}{normal}"),
        Ok(false) => inactive.to_owned(),
        Err(e) => format!("{}failed{normal} ({})", ansi_highlight_red(), strerror(e)),
    };
    print_system(name, &value);
}

fn status_system() {
    let (highlight, normal) = (ansi_highlight(), ansi_normal());
    let na = |s: Option<String>| s.unwrap_or_else(|| "n/a".to_owned());
    print_heading("System");
    let (fw_type, fw_info) = (
        na(get_string("LoaderFirmwareType")),
        na(get_string("LoaderFirmwareInfo")),
    );
    print_system(
        "Firmware",
        &format!("{highlight}{fw_type} ({fw_info}){normal}"),
    );
    print_system("Firmware Arch", get_efi_arch());

    let secure = efi_get_secure_boot_mode();
    let enabled = matches!(secure, SecureBootMode::User | SecureBootMode::Deployed);
    let mode = match secure {
        SecureBootMode::Disabled => String::new(),
        mode => format!(" ({})", mode.as_str()),
    };
    let color = if enabled {
        ansi_highlight_green()
    } else {
        normal
    };
    print_system(
        "Secure Boot",
        &format!("{color}{}{normal}{mode}", enabled_disabled(enabled)),
    );

    let both = Tpm2Support::FIRMWARE | Tpm2Support::DRIVER;
    let s = tpm2_support_full(both) & both;
    let (color, support) = if s == both {
        (ansi_highlight_green(), "yes")
    } else if s == Tpm2Support::FIRMWARE {
        (ansi_highlight_red(), "firmware only, driver unavailable")
    } else if s == Tpm2Support::DRIVER {
        (ansi_highlight_red(), "driver only, firmware unavailable")
    } else {
        (ansi_highlight_yellow(), "no")
    };
    print_system("TPM2 Support", &format!("{color}{support}{normal}"));

    print_state(
        "Measured UKI",
        efi_measured_uki(LOG_DEBUG),
        ansi_highlight_green(),
        "yes",
        "no",
    );
    print_state(
        "Measured OS",
        efi_measured_os(LOG_DEBUG),
        ansi_highlight_green(),
        "yes",
        "no",
    );
    match efi_get_reboot_to_firmware() {
        Err(Errno::EOPNOTSUPP) => print_system("Boot into FW", "not supported"),
        r => print_state(
            "Boot into FW",
            r,
            ansi_highlight_yellow(),
            "active",
            "supported",
        ),
    }
    match locale_lang_from_efi(LocaleLangFromEfiFlags::empty()) {
        Ok(lang) => print_system("Platform Lang", &na(lang)),
        Err(e) => print_state("Platform Lang", Err(e), "", "", ""),
    }
    println!();
}

/// A line of the sections about loader and stub.
fn print_loader(name: &str, value: &str) {
    println!("{name:>15}: {value}");
}

fn status_loader(args: &Args, esp_uuid: Id128) {
    let Some(loader) = get_string("LoaderInfo") else {
        return;
    };
    let loader_path = get_and_warn("LoaderImageIdentifier", efi_get_variable_path);
    let features = efi_loader_get_features().unwrap_or(L::empty());
    let normal = ansi_normal();

    print_heading("Current Boot Loader");
    print_loader("Product", &format!("{}{loader}{normal}", ansi_highlight()));
    print_features(
        LOADER_FLAGS
            .iter()
            .map(|(flag, name)| (features.contains(*flag), *name)),
    );

    let uuid = efi_loader_get_device_part_uuid().unwrap_or(Id128::NULL);
    let loader_url = get_string("LoaderDeviceURL");
    if uuid != Id128::NULL {
        if esp_uuid != Id128::NULL && uuid != esp_uuid {
            println!(
                "WARNING: The boot loader reports a different partition UUID than the detected ESP ({} vs. {})!",
                uuid.to_uuid_string(),
                esp_uuid.to_uuid_string()
            );
        }
        print_loader("Partition", &partuuid(uuid));
    } else if loader_path.is_some() {
        print_loader("Partition", "n/a");
    }
    if let Some(path) = loader_path {
        let esp_path = args.esp_path.as_deref().unwrap_or("(null)");
        print_loader(
            "Loader",
            &format!(
                "{}{}{esp_path}/{normal}{path}",
                glyph(Glyph::TreeRight),
                ansi_grey()
            ),
        );
    }
    if let Some(url) = loader_url {
        print_loader("Net Boot URL", &url);
    }
    if features.contains(L::KEYBOARD_LAYOUT) {
        let layout = get_string("LoaderKeyboardLayout");
        print_loader(
            "Keyboard Layout",
            layout
                .as_deref()
                .unwrap_or("n/a (not reported by firmware)"),
        );
    }

    let sysfail_entry = get_string("LoaderEntrySysFail");
    let default_entry = get_string("LoaderEntryDefault");
    if sysfail_entry.is_some() {
        print_loader(
            "SysFail Reason",
            get_string("LoaderSysFailReason")
                .as_deref()
                .unwrap_or("(null)"),
        );
    }
    let oneshot_entry =
        get_string("LoaderEntryOneShot").filter(|o| Some(o) != default_entry.as_ref());
    for (name, entry) in [
        ("Current Entry", get_string("LoaderEntrySelected")),
        ("Preferred Entry", get_string("LoaderEntryPreferred")),
        ("Default Entry", default_entry),
        ("OneShot Entry", oneshot_entry),
        ("SysFail Entry", sysfail_entry),
    ] {
        if let Some(entry) = entry {
            print_loader(name, &entry);
        }
    }
    println!();
}

fn status_stub(esp_uuid: Id128, xbootldr_uuid: Id128) {
    let Some(stub) = get_string("StubInfo") else {
        return;
    };
    let stub_path = get_and_warn("StubImageIdentifier", efi_get_variable_path);
    let features = efi_stub_get_features().unwrap_or(F::empty());

    print_heading("Current Stub");
    print_loader(
        "Product",
        &format!("{}{stub}{}", ansi_highlight(), ansi_normal()),
    );
    print_features(
        STUB_FLAGS
            .iter()
            .map(|(flag, name)| (features.contains(*flag), *name)),
    );

    let uuid = efi_stub_get_device_part_uuid().unwrap_or(Id128::NULL);
    let stub_url = get_string("StubDeviceURL");
    if uuid != Id128::NULL {
        if [esp_uuid, xbootldr_uuid]
            .iter()
            .all(|other| *other != Id128::NULL && *other != uuid)
        {
            println!(
                "WARNING: The stub loader reports a different UUID than the detected ESP and XBOOTLDR partitions \
                 ({} vs. {}/{})!",
                uuid.to_uuid_string(),
                esp_uuid.to_uuid_string(),
                xbootldr_uuid.to_uuid_string()
            );
        }
        print_loader("Partition", &partuuid(uuid));
    } else if stub_path.is_some() {
        print_loader("Partition", "n/a");
    }
    if let Some(path) = stub_path {
        print_loader("Stub", &format!("{}{path}", glyph(Glyph::TreeRight)));
    }
    if let Some(url) = stub_url {
        print_loader("Net Boot URL", &url);
    }
    println!();
}

fn status_random_seed(args: &Args) {
    print_heading("Random Seed");
    let token = efivar_path(&efi_loader_variable("LoaderSystemToken"));
    let have = access(token.as_str(), AccessFlags::F_OK).is_ok();
    println!(" System Token: {}", if have { "set" } else { "not set" });
    if let Some(esp_path) = &args.esp_path {
        let p = path_join(&[esp_path, "/loader/random-seed"]);
        let exists = match access(p.as_str(), AccessFlags::F_OK) {
            Err(e) if e != Errno::ENOENT => format!("Can't access {p} ({})", strerror(e)),
            r => yes_no(r.is_ok()).to_owned(),
        };
        println!("       Exists: {exists}");
    }
    println!();
}

/// This also prints only a path, for `--print-esp-path` and `--print-boot-path`. Some things need privileges, all that
/// can be found out without them is shown to everybody.
pub fn verb_status(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    let has_efi = touch_variables(args);

    let esp = acquire_esp(args, None, false);
    if args.print_esp_path {
        esp.map_err(|e| match e {
            Errno::EACCES => log_error_errno!(e, "Failed to determine ESP location"),
            e => e,
        })?;
        println!("{}", args.esp_path.as_deref().unwrap_or_default());
        return Ok(0);
    }
    let xbootldr = acquire_xbootldr(args, None);
    if args.print_dollar_boot_path {
        xbootldr.map_err(|e| match e {
            Errno::EACCES => log_error_errno!(e, "Failed to determine XBOOTLDR partition"),
            e => e,
        })?;
        let Some(path) = arg_dollar_boot_path(args) else {
            return Err(log_error_synthetic!(
                Errno::EACCES,
                "Failed to determine XBOOTLDR location."
            ));
        };
        println!("{path}");
        return Ok(0);
    }

    let (esp_uuid, esp_devid) = esp.map_or((Id128::NULL, 0), |p| (p.uuid, p.devid));
    let (xbootldr_uuid, xbootldr_devid) = xbootldr
        .unwrap_or(None)
        .map_or((Id128::NULL, 0), |p| (p.uuid, p.devid));

    pager_open(args.pager_flags);
    if has_efi {
        status_system();
        status_loader(args, esp_uuid);
        status_stub(esp_uuid, xbootldr_uuid);
        status_random_seed(args);
    } else if args.root.is_some() {
        log_debug!("Skipping 'System' section, operating offline.");
    } else {
        print_heading("System");
        println!("Not booted with EFI\n");
    }

    let mut r = Ok(());
    if let Some(esp_path) = &args.esp_path {
        gather(&mut r, status_binaries(args, esp_path, esp_uuid));
    }
    if has_efi {
        gather(&mut r, status_variables(args));
    }
    if args.esp_path.is_some() || args.xbootldr_path.is_some() {
        match load_config(args, esp_devid, xbootldr_devid) {
            Ok(config) => status_entries(args, &config, esp_uuid, xbootldr_uuid),
            Err(e) => gather(&mut r, Err(e)),
        }
    }
    r.map(|()| 0)
}

fn load_config(
    args: &Args,
    esp_devid: libc::dev_t,
    xbootldr_devid: libc::dev_t,
) -> Result<BootConfig> {
    let esp: Place<'_> = (args.esp_path.as_deref(), esp_devid);
    let xbootldr: Place<'_> = (args.xbootldr_path.as_deref(), xbootldr_devid);
    boot_config_load_and_select(args.root.as_deref(), esp, xbootldr)
}

fn find_and_load_config(args: &mut Args, unprivileged_mode: Option<bool>) -> Result<BootConfig> {
    // The other errors have been logged already.
    let esp = acquire_esp(args, unprivileged_mode, false).map_err(|e| match e {
        Errno::EACCES => log_error_errno!(e, "Failed to determine ESP location"),
        e => e,
    })?;
    let xbootldr = acquire_xbootldr(args, unprivileged_mode).map_err(|e| match e {
        Errno::EACCES => log_error_errno!(e, "Failed to determine XBOOTLDR partition"),
        e => e,
    })?;
    load_config(args, esp.devid, xbootldr.map_or(0, |p| p.devid))
}

pub fn verb_list(_: &[String], _: usize, args: &mut Args) -> Result<i32> {
    touch_variables(args);
    let config = find_and_load_config(args, None)?;
    if config.entries.is_empty() && !args.json_format_flags.enabled() {
        log_info!("No boot loader entries found.");
        return Ok(0);
    }
    pager_open(args.pager_flags);
    show_boot_entries(&config, args.json_format_flags).map(|()| 0)
}

pub fn vl_method_list_boot_entries(
    args: &mut Args,
    link: &Link<()>,
    parameters: &Value,
    _: MethodFlags,
) -> Result {
    link.dispatch_empty(parameters)?;
    let config = find_and_load_config(args, Some(false))?;

    link.set_sentinel(Some("io.systemd.BootControl.NoSuchBootEntry"))?;
    for i in 0..config.entries.len() {
        if let Some(entry) = boot_entry_to_json(&config, i) {
            link.reply(Builder::new().pair("entry", entry).build())?;
        }
    }
    Ok(())
}
