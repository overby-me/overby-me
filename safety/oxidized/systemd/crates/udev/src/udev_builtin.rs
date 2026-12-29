// SPDX-License-Identifier: LGPL-2.1-or-later

//! `src/udev/udev-builtin.c`

use sd_basic::Result;
use sd_basic::extract_word::ExtractFlags;
use sd_basic::string_util::{WHITESPACE, empty_to_null};
use sd_basic::strv::strv_split_full;
use sd_device::{log_device_debug_errno, log_device_debug_errno_field};

use crate::udev_def::{EventMode, UdevBuiltinCommand, UdevReloadFlags};
use crate::udev_event::UdevEvent;

/// What a rule can call without running a program. State that is kept between
/// calls lives in thread local variables of the module.
pub struct UdevBuiltin {
    pub name: &'static str,
    /// The first argument is the name.
    pub cmd: fn(&mut UdevEvent, &[String]) -> Result,
    pub help: &'static str,
    pub init: Option<fn()>,
    pub exit: Option<fn()>,
    pub should_reload: Option<fn() -> bool>,
    pub run_once: bool,
}

fn builtin(cmd: UdevBuiltinCommand) -> &'static UdevBuiltin {
    match cmd {
        UdevBuiltinCommand::Blkid => &crate::udev_builtin_blkid::UDEV_BUILTIN_BLKID,
        UdevBuiltinCommand::Btrfs => &crate::udev_builtin_btrfs::UDEV_BUILTIN_BTRFS,
        UdevBuiltinCommand::DissectImage => {
            &crate::udev_builtin_dissect_image::UDEV_BUILTIN_DISSECT_IMAGE
        }
        UdevBuiltinCommand::FactoryReset => {
            &crate::udev_builtin_factory_reset::UDEV_BUILTIN_FACTORY_RESET
        }
        UdevBuiltinCommand::Hwdb => &crate::udev_builtin_hwdb::UDEV_BUILTIN_HWDB,
        UdevBuiltinCommand::InputId => &crate::udev_builtin_input_id::UDEV_BUILTIN_INPUT_ID,
        UdevBuiltinCommand::Keyboard => &crate::udev_builtin_keyboard::UDEV_BUILTIN_KEYBOARD,
        UdevBuiltinCommand::Kmod => &crate::udev_builtin_kmod::UDEV_BUILTIN_KMOD,
        UdevBuiltinCommand::NetDriver => &crate::udev_builtin_net_driver::UDEV_BUILTIN_NET_DRIVER,
        UdevBuiltinCommand::NetId => &crate::udev_builtin_net_id::UDEV_BUILTIN_NET_ID,
        UdevBuiltinCommand::NetLink => {
            &crate::udev_builtin_net_setup_link::UDEV_BUILTIN_NET_SETUP_LINK
        }
        UdevBuiltinCommand::PathId => &crate::udev_builtin_path_id::UDEV_BUILTIN_PATH_ID,
        UdevBuiltinCommand::Tpm2Id => &crate::udev_builtin_tpm2_id::UDEV_BUILTIN_TPM2_ID,
        UdevBuiltinCommand::Uaccess => &crate::udev_builtin_uaccess::UDEV_BUILTIN_UACCESS,
        UdevBuiltinCommand::UsbId => &crate::udev_builtin_usb_id::UDEV_BUILTIN_USB_ID,
    }
}

pub fn udev_builtin_init() {
    UdevBuiltinCommand::ALL
        .iter()
        .filter_map(|c| builtin(*c).init)
        .for_each(|init| init());
}

pub fn udev_builtin_exit() {
    UdevBuiltinCommand::ALL
        .iter()
        .filter_map(|c| builtin(*c).exit)
        .for_each(|exit| exit());
}

/// `UDEV_BUILTIN_DESTRUCTOR`
#[derive(Default)]
pub struct UdevBuiltinDestructor(());

impl Drop for UdevBuiltinDestructor {
    fn drop(&mut self) {
        udev_builtin_exit();
    }
}

pub fn udev_builtin_should_reload() -> UdevReloadFlags {
    let flags = UdevBuiltinCommand::ALL
        .into_iter()
        .filter(|c| builtin(*c).should_reload.is_some_and(|f| f()))
        .fold(UdevReloadFlags::empty(), |flags, c| flags | c.reload_flag());
    if flags.is_empty() {
        flags
    } else {
        flags | UdevReloadFlags::KILL_WORKERS
    }
}

pub fn udev_builtin_reload(flags: UdevReloadFlags) {
    for cmd in UdevBuiltinCommand::ALL {
        if !flags.contains(cmd.reload_flag()) {
            continue;
        }
        let b = builtin(cmd);
        if let Some(exit) = b.exit {
            exit();
        }
        if let Some(init) = b.init {
            init();
        }
    }
}

pub fn udev_builtin_list() {
    for cmd in UdevBuiltinCommand::ALL {
        let b = builtin(cmd);
        println!("  {:<14}  {}", b.name, b.help);
    }
}

pub fn udev_builtin_name(cmd: UdevBuiltinCommand) -> &'static str {
    builtin(cmd).name
}

pub fn udev_builtin_run_once(cmd: UdevBuiltinCommand) -> bool {
    builtin(cmd).run_once
}

/// Looks at the first word of `command`.
pub fn udev_builtin_lookup(command: &str) -> Option<UdevBuiltinCommand> {
    let is_space = |c: char| WHITESPACE.contains(c);
    let name = command
        .trim_start_matches(is_space)
        .split(is_space)
        .next()?;
    UdevBuiltinCommand::ALL
        .into_iter()
        .find(|c| builtin(*c).name == name)
}

pub fn udev_builtin_run(event: &mut UdevEvent, cmd: UdevBuiltinCommand, command: &str) -> Result {
    let flags = ExtractFlags::UNQUOTE | ExtractFlags::RELAX | ExtractFlags::RETAIN_ESCAPE;
    let argv = strv_split_full(command, None, flags)?;
    (builtin(cmd).cmd)(event, &argv)
}

/// An empty value removes the property, as does none.
pub fn udev_builtin_add_property(event: &UdevEvent, key: &str, val: Option<&str>) -> Result {
    let val = empty_to_null(val);
    event.dev.add_property(key, val).map_err(|e| {
        log_device_debug_errno_field!(
            &event.dev,
            e,
            "Failed to {} property '{key}{}{}'",
            if val.is_some() { "add" } else { "remove" },
            if val.is_some() { "=" } else { "" },
            val.unwrap_or_default()
        )
    })?;

    if event.event_mode == EventMode::UdevadmTestBuiltin {
        match val {
            Some(val) => println!("{key}={val}"),
            None => println!("{key} (removed)"),
        }
    }
    Ok(())
}

/// Takes a property over from the database. Returns whether it was there.
pub fn udev_builtin_import_property(event: &UdevEvent, key: &str) -> Result<bool> {
    let Some(old) = &event.dev_db_clone else {
        return Ok(false);
    };
    let val = match old.property_value(key) {
        Err(nix::errno::Errno::ENOENT) => return Ok(false),
        r => r.map_err(|e| {
            log_device_debug_errno!(old, e, "Failed to get property \"{key}\", ignoring")
        })?,
    };
    udev_builtin_add_property(event, key, Some(&val))?;
    Ok(true)
}
