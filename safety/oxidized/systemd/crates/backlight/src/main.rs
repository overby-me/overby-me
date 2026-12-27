//! systemd-backlight: `src/backlight/backlight.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::process::ExitCode;

use nix::sys::stat::{Mode, umask};
use sd_basic::escape::cescape;
use sd_basic::fileio::{WriteStringFileFlags, read_one_line_file, write_string_file};
use sd_basic::log::LOG_WARNING;
use sd_basic::parse_util::{parse_boolean, safe_atou};
use sd_basic::percent_util::parse_percent;
use sd_basic::reboot_util::shall_restore_state;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno};
use sd_device::{
    Device, DeviceEnumerator, log_device_debug, log_device_debug_errno, log_device_error_errno,
    log_device_full_errno_field, log_device_info, log_device_warning, log_device_warning_errno,
};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, Opt, VERSION};
use sd_shared::verbs::{Cli, CommandDescription, Item, VERB_ANY, VerbFlags, command, verb};
use sd_varlink::json::FormatFlags;

const PCI_CLASS_GRAPHICS_CARD: u32 = 0x30000;

/// For backlights, and for `ID_BACKLIGHT_CLAMP=yes` and `ID_LEDS_CLAMP=yes`.
const DEFAULT_CLAMP_PERCENT: u32 = 1;

const ITEMS: &[Item<()>] = &[
    command(CommandDescription {
        names: &["systemd-backlight"],
        abstract_: "Save and restore backlight brightness at shutdown and boot.",
        argspec: &["COMMAND [backlight|leds]:DEVICE"],
        man_pages: &["systemd-backlight(8)"],
        ..CommandDescription::EMPTY
    }),
    verb(
        verb_load,
        "load",
        &["[backlight|leds]:DEVICE"],
        2,
        2,
        VerbFlags::ONLINE_ONLY,
        "Set brightness to be the previously saved value",
    ),
    verb(
        verb_save,
        "save",
        &["[backlight|leds]:DEVICE"],
        2,
        2,
        VerbFlags::ONLINE_ONLY,
        "Save current brightness",
    ),
    verb(
        verb_help,
        "help",
        &[],
        VERB_ANY,
        VERB_ANY,
        VerbFlags::empty(),
        "",
    ),
];

const OPTIONS: &[Opt] = &[HELP, VERSION, INTROSPECT_CLI];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

fn has_multiple_graphics_cards() -> Result<bool> {
    let mut e = DeviceEnumerator::new();
    e.allow_uninitialized();
    e.add_match_subsystem("pci", true);
    e.add_match_sysattr("class", None, true);
    let cards = e
        .devices()
        .iter()
        .filter(|dev| dev.sysattr_unsigned_full("class", 0) == Ok(PCI_CLASS_GRAPHICS_CARD))
        .count();
    Ok(cards > 1)
}

fn find_pci_or_platform_parent(device: &Device) -> Result<Device> {
    let mut device = device.clone();
    loop {
        device = device.parent()?;

        if device.in_subsystem(&["drm"])? {
            let s = device
                .sysname_startswith(&["card"])?
                .ok_or(Errno::ENODATA)?;
            let connector = s.trim_start_matches(|c: char| c.is_ascii_digit());
            // Of the connectors only those of built-in screens have a backlight.
            let built_in = ["-LVDS-", "-Embedded DisplayPort-", "-eDP-"];
            if connector.starts_with('-') && !built_in.iter().any(|c| connector.starts_with(c)) {
                return Err(Errno::EOPNOTSUPP);
            }
        } else if device.in_subsystem(&["pci"])? {
            match device.sysattr_unsigned_full("class", 0) {
                Ok(PCI_CLASS_GRAPHICS_CARD) => return Ok(device),
                Ok(_) | Err(Errno::ENOENT) => {}
                Err(e) => return Err(e),
            }
        } else if device.in_subsystem(&["platform"])? {
            return Ok(device);
        }
    }
}

fn same_device(a: &Device, b: &Device) -> Result<bool> {
    Ok(a.subsystem()? == b.subsystem()? && a.sysname()? == b.sysname()?)
}

/// Whether to care for the device at all.
///
/// The same light can show up as "firmware" (ACPI), as "platform" (the embedded controller), and as
/// "raw" (the graphics card). The kernel offers only one of the first two, which are the ones to use,
/// so as not to confuse the firmware. That leaves "raw" devices to be ignored if there is another one
/// for the same light.
fn validate_device(device: &Device) -> Result<bool> {
    let sysname = device
        .sysname()
        .map_err(|e| log_device_debug_errno!(device, e, "Failed to get sysname"))?;
    let is_led = device.in_subsystem(&["leds"]).map_err(|e| {
        log_device_debug_errno!(device, e, "Failed to check if device is in leds subsystem")
    })?;
    if is_led {
        return Ok(true);
    }
    let is_raw = device
        .sysattr_streq("type", "raw")
        .map_err(|e| log_device_debug_errno!(device, e, "Failed to read 'type' sysattr"))?;
    if !is_raw {
        return Ok(true);
    }

    let parent = find_pci_or_platform_parent(device)
        .map_err(|e| log_device_debug_errno!(device, e, "Failed to find PCI or platform parent"))?;
    log_device_debug!(
        device,
        "Found {} parent device: {}",
        parent.subsystem().as_deref().unwrap_or("n/a"),
        parent.syspath()
    );
    let parent_is_pci = parent.in_subsystem(&["pci"]) == Ok(true);

    let mut enumerate = DeviceEnumerator::new();
    enumerate.allow_uninitialized();
    enumerate.add_match_subsystem("backlight", true);
    enumerate.add_nomatch_sysname(&sysname);
    enumerate.add_match_sysattr("type", Some("platform"), true);
    enumerate.add_match_sysattr("type", Some("firmware"), true);
    if parent_is_pci {
        let multiple = has_multiple_graphics_cards().map_err(|e| {
            log_debug_errno!(
                e,
                "Failed to check if the system has multiple graphics cards"
            )
        })?;
        if multiple {
            // Then there is no way to tell which card a device on another bus, especially WMI, is for.
            log_debug!(
                "Found multiple graphics cards on PCI bus; \
                 skipping deduplication of platform backlight devices not on PCI bus."
            );
            enumerate.add_match_parent(&parent);
        }
    }

    for other in enumerate.devices() {
        let other_parent = match find_pci_or_platform_parent(&other) {
            Ok(other_parent) => other_parent,
            Err(e) => {
                log_device_debug_errno!(
                    &other,
                    e,
                    "Failed to get PCI or platform parent, ignoring"
                );
                continue;
            }
        };
        let or_na = |r: Result<String>| r.unwrap_or_else(|_| "n/a".into());
        let name = or_na(other.sysname());
        if same_device(&parent, &other_parent) == Ok(true) {
            log_device_debug!(
                device,
                "Found another {} backlight device {name} on the same PCI, skipping.",
                or_na(other.sysattr_safe_string("type"))
            );
            return Ok(false);
        }
        if parent_is_pci && other_parent.in_subsystem(&["platform"]) == Ok(true) {
            log_device_debug!(
                device,
                "Found another {} backlight device {name}, which has higher precedence, skipping.",
                or_na(other.sysattr_safe_string("type"))
            );
            return Ok(false);
        }
    }
    Ok(true)
}

/// None if there is no light. That happens on desktops, with mainboards for which eeepc-wmi is loaded.
fn read_max_brightness(device: &Device) -> Result<Option<u32>> {
    let max_brightness = device.sysattr_unsigned("max_brightness").map_err(|e| {
        log_device_warning_errno!(device, e, "Failed to read 'max_brightness' attribute")
    })?;
    if max_brightness == 0 {
        log_device_warning!(device, "Maximum brightness is 0, ignoring device.");
        return Ok(None);
    }
    log_device_debug!(device, "Maximum brightness is {max_brightness}");
    Ok(Some(max_brightness))
}

/// At the lowest levels some screens are so dark that nobody could turn the brightness up again.
fn clamp_brightness(
    device: &Device,
    percent: u32,
    saved: bool,
    max_brightness: u32,
    brightness: u32,
) -> Result<u32> {
    let share = u64::from(max_brightness) * u64::from(percent) / 100;
    let mut min_brightness = u32::try_from(share).unwrap_or(max_brightness);
    if device.in_subsystem(&["backlight"])? {
        min_brightness = min_brightness.max(1);
    }

    let new_brightness = brightness.clamp(min_brightness.min(max_brightness), max_brightness);
    if new_brightness != brightness {
        log_device_info!(
            device,
            "{} brightness {brightness} is {} to {new_brightness}.",
            if saved { "Saved" } else { "Current" },
            if new_brightness > brightness {
                "too low; increasing"
            } else {
                "too high; decreasing"
            }
        );
    }
    Ok(new_brightness)
}

/// The percentage below which not to go, None if anything will do.
fn shall_clamp(device: &Device) -> Result<Option<u32>> {
    let (property, default) = if device.in_subsystem(&["backlight"])? {
        ("ID_BACKLIGHT_CLAMP", Some(DEFAULT_CLAMP_PERCENT))
    } else {
        ("ID_LEDS_CLAMP", None)
    };
    let s = match device.property_value(property) {
        Ok(s) => s,
        Err(e) => {
            if e != Errno::ENOENT {
                log_device_debug_errno!(device, e, "Failed to get {property} property, ignoring");
            }
            return Ok(default);
        }
    };
    if let Ok(b) = parse_boolean(&s) {
        return Ok(b.then_some(DEFAULT_CLAMP_PERCENT));
    }
    match parse_percent(&s).map(u32::try_from) {
        Ok(Ok(percent)) => Ok(Some(percent)),
        Ok(Err(_)) => Ok(default),
        Err(e) => {
            log_device_debug_errno!(device, e, "Failed to parse {property} property, ignoring");
            Ok(default)
        }
    }
}

fn read_brightness(device: &Device, max_brightness: u32) -> Result<u32> {
    let brightness = device
        .sysattr_unsigned("brightness")
        .map_err(|e| log_device_debug_errno!(device, e, "Failed to read 'brightness' attribute"))?;
    if brightness > max_brightness {
        log_device_debug!(
            device,
            "brightness={brightness} is larger than max_brightness={max_brightness}"
        );
        return Err(Errno::EINVAL);
    }
    log_device_debug!(device, "Current brightness is {brightness}");
    Ok(brightness)
}

fn build_save_file_path(device: &Device) -> Result<String> {
    let subsystem = device
        .subsystem()
        .map_err(|e| log_device_error_errno!(device, e, "Failed to get subsystem"))?;
    let sysname = device
        .sysname()
        .map_err(|e| log_device_error_errno!(device, e, "Failed to get sysname"))?;
    let id_path = device
        .property_value("ID_PATH")
        .map(|s| format!("{}:", cescape(s)))
        .unwrap_or_default();
    Ok(format!(
        "/var/lib/systemd/backlight/{id_path}{}:{}",
        cescape(subsystem),
        cescape(sysname)
    ))
}

fn read_saved_brightness(device: &Device) -> Result<u32> {
    let path = build_save_file_path(device)?;
    let value = read_one_line_file(&path).inspect_err(|e| {
        if *e != Errno::ENOENT {
            log_device_error_errno!(device, *e, "Failed to read {path}");
        }
    })?;
    let brightness = safe_atou(&value).inspect_err(|e| {
        log_device_full_errno_field!(
            device,
            LOG_WARNING,
            *e,
            "Failed to parse saved brightness '{value}', removing {path}."
        );
        let _ = nix::unistd::unlink(path.as_str());
    })?;
    log_device_debug!(device, "Using saved brightness {brightness}.");
    Ok(brightness)
}

/// None if the device is gone. Some drivers remove the one of ACPI soon after it was added, see
/// <https://github.com/systemd/systemd/issues/21997>.
fn device_new_from_arg(s: &str) -> Result<Option<Device>> {
    let Some((subsystem, sysname)) = s.split_once(':') else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Requires a subsystem and sysname pair specifying a backlight or LED device."
        ));
    };
    if !matches!(subsystem, "backlight" | "leds") {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Not a backlight or LED device: '{subsystem}:{sysname}'"
        ));
    }
    match Device::new_from_subsystem_sysname(subsystem, sysname) {
        Ok(device) => Ok(Some(device)),
        Err(e @ Errno::ENODEV) => {
            log_debug_errno!(
                e,
                "Failed to get backlight or LED device '{subsystem}:{sysname}', ignoring"
            );
            Ok(None)
        }
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to get backlight or LED device '{subsystem}:{sysname}'"
        )),
    }
}

fn read_current_brightness(device: &Device, max_brightness: u32) -> Result<u32> {
    read_brightness(device, max_brightness)
        .map_err(|e| log_device_error_errno!(device, e, "Failed to read current brightness"))
}

fn verb_load(argv: &[String], _: usize, (): &mut ()) -> Result<i32> {
    if !shall_restore_state() {
        return Ok(0);
    }
    let Some(device) = &device_new_from_arg(&argv[1])? else {
        return Ok(0);
    };
    let Some(max_brightness) = read_max_brightness(device)? else {
        return Ok(0);
    };
    // If that cannot be found out, the device is used.
    if validate_device(device) == Ok(false) {
        return Ok(0);
    }

    let clamp = shall_clamp(device)?;
    let (mut brightness, saved) = match (read_saved_brightness(device), clamp) {
        (Ok(brightness), _) => (brightness, true),
        (Err(_), None) => return Ok(0),
        (Err(_), Some(_)) => (read_current_brightness(device, max_brightness)?, false),
    };
    if let Some(percent) = clamp {
        brightness = clamp_brightness(device, percent, saved, max_brightness, brightness)
            .unwrap_or(brightness);
    }
    device
        .set_sysattr_value("brightness", Some(&brightness.to_string()))
        .map_err(|e| {
            log_device_error_errno!(device, e, "Failed to write system 'brightness' attribute")
        })?;
    Ok(0)
}

fn verb_save(argv: &[String], _: usize, (): &mut ()) -> Result<i32> {
    let Some(device) = &device_new_from_arg(&argv[1])? else {
        return Ok(0);
    };
    let Some(max_brightness) = read_max_brightness(device)? else {
        return Ok(0);
    };
    let path = build_save_file_path(device)?;

    // During boot the device that takes precedence may not be there yet, so it is now that a file
    // which should not exist has to go.
    if validate_device(device) == Ok(false) {
        let _ = nix::unistd::unlink(path.as_str());
        return Ok(0);
    }

    let brightness = read_current_brightness(device, max_brightness)?;
    let flags = WriteStringFileFlags::CREATE | WriteStringFileFlags::MKDIR_0755;
    write_string_file(&path, &brightness.to_string(), flags)
        .map_err(|e| log_device_error_errno!(device, e, "Failed to write {path}"))?;
    Ok(0)
}

fn verb_help(_: &[String], _: usize, (): &mut ()) -> Result<i32> {
    CLI.command_print_help(None)
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Vec<String>>> {
    let mut opts = CLI.option_parser(argv);
    // Each of the options is the last thing we do.
    match opts.option_parse()? {
        None => Ok(Some(opts.args())),
        Some("help") => CLI.command_print_help(None).map(|_| None),
        Some("version") => {
            sd_shared::build::version();
            Ok(None)
        }
        Some(_) => CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
    }
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    umask(Mode::from_bits_truncate(0o022));
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    CLI.dispatch_verb(&args, &mut ())
}

fn main() -> ExitCode {
    main_function(run)
}
