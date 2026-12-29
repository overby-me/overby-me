//! `src/systemctl/systemctl-enable.c`

use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::install::*;
use sd_basic::path_lookup::{LookupPathsFlags, lookup_paths_init_or_warn};
use sd_basic::path_util::{
    is_path, path_extract_filename, path_is_absolute, path_make_absolute_cwd, path_simplify,
};
use sd_basic::unit_name::{UnitNameFlags, unit_name_is_valid, unit_name_replace_instance_full};
use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field, log_notice, log_warning};
use sd_bus::{Bus, RuntimeScope};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_message_new_method_call};
use sd_bus_shared::bus_unit_util::bus_deserialize_and_dump_unit_file_changes;
use sd_bus_shared::bus_util::{bus_log_create_error, bus_log_parse_error};
use sd_shared::log_error_synthetic;
use sd_shared::verbs::should_bypass;

use crate::daemon_reload::daemon_reload;
use crate::start_unit::verb_start;
use crate::systemctl::Context;
use crate::util::*;

fn normalize_link_paths(c: &Context, paths: &mut [String]) -> Result {
    for u in paths.iter_mut().filter(|u| !path_is_absolute(u)) {
        if c.root.as_ref().is_some_and(|r| !r.is_empty()) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Non-absolute paths are not allowed when --root= is used: {u}"
            ));
        }
        if !is_path(u) {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Link argument must contain at least one directory separator.\n\
                 If you intended to link a file in the current directory, try './{u}' instead."
            ));
        }
        let absolute = path_make_absolute_cwd(u)
            .map_err(|e| log_error_errno!(e, "Failed to normalize path '{u}'"))?;
        *u = path_simplify(&absolute);
    }
    Ok(())
}

fn normalize_names(names: &mut [String]) -> Result {
    let mut was_path = false;
    for u in names.iter_mut().filter(|u| is_path(u)) {
        *u = path_extract_filename(u)
            .map_err(|e| log_error_errno!(e, "Failed to extract file name from '{u}'"))?;
        was_path = true;
    }
    if was_path {
        log_warning!(
            "Warning: Can't execute disable on the unit file path. Proceeding with the unit name."
        );
    }
    Ok(())
}

/// Returns whether there is something in the [Install] sections, `None` if the verb does not care.
fn enable_server_side(
    c: &mut Context,
    bus: &Bus,
    verb: &str,
    names: &[String],
) -> Result<Option<bool>> {
    c.polkit_agent_open_maybe();

    // What the reply starts with, and what is sent after the names.
    let mut expect_carries_install_info = false;
    let (mut send_runtime, mut send_force) = (true, true);
    let mut warn_trigger = None;
    let method = match verb {
        "enable" => {
            expect_carries_install_info = true;
            "EnableUnitFiles"
        }
        "disable" => {
            expect_carries_install_info = true;
            send_force = false;
            warn_trigger = Some(("Disabling", true));
            "DisableUnitFilesWithFlagsAndInstallInfo"
        }
        "reenable" => {
            expect_carries_install_info = true;
            "ReenableUnitFiles"
        }
        "link" => "LinkUnitFiles",
        "preset" => {
            expect_carries_install_info = true;
            if c.preset_mode == UnitFilePresetMode::Full {
                "PresetUnitFiles"
            } else {
                "PresetUnitFilesWithMode"
            }
        }
        "mask" => {
            warn_trigger = Some(("Masking", false));
            "MaskUnitFiles"
        }
        "unmask" => {
            send_force = false;
            "UnmaskUnitFiles"
        }
        _ => {
            (send_runtime, send_force) = (false, false);
            "RevertUnitFiles"
        }
    };

    let mut m =
        bus_message_new_method_call(bus, &BUS_SYSTEMD_MGR, method).map_err(bus_log_create_error)?;
    let mut append = || {
        m.append(names)?;
        if method == "PresetUnitFilesWithMode" {
            m.append(c.preset_mode.as_str())?;
        }
        if send_runtime && verb == "disable" {
            let flags = if c.runtime {
                UnitFileFlags::RUNTIME
            } else {
                UnitFileFlags::empty()
            };
            m.append(&u64::from(flags.bits()))?;
        } else if send_runtime {
            m.append(&c.runtime)?;
        }
        if send_force {
            m.append(&(c.force > 0))?;
        }
        Ok(())
    };
    append().map_err(|e: Errno| bus_log_create_error(e))?;

    let reply = bus
        .call(m, 0)
        .map_err(|e| log_error_errno_field!(e.errno(), "Failed to {verb} unit: {e}"))?;

    let carries_install_info = if expect_carries_install_info {
        Some(reply.read::<bool>().map_err(bus_log_parse_error)?)
    } else {
        None
    };
    bus_deserialize_and_dump_unit_file_changes(&reply, c.quiet)?;

    if !c.no_reload {
        daemon_reload(c, "Reload", false)?;
    }

    if let Some((operation, ignore_masked)) = warn_trigger
        && !c.quiet
        && !c.no_warn
    {
        for unit in names {
            warn_triggering_units(bus, unit, operation, ignore_masked);
        }
    }
    Ok(carries_install_info)
}

fn enable_client_side(c: &Context, verb: &str, names: &[String]) -> Result<Option<bool>> {
    let (scope, flags, root) = (
        c.runtime_scope,
        unit_file_flags_from_args(c),
        c.root.as_deref(),
    );
    let mut changes = vec![];
    let ch = &mut changes;
    let some = |r: Result<u32>| r.map(|r| Some(r > 0));
    let none = |r: Result| r.map(|()| None);
    let r = match verb {
        "enable" => some(unit_file_enable(scope, flags, root, names, ch)),
        "disable" => unit_file_disable(scope, flags, root, names, ch).map(Some),
        "reenable" => some(unit_file_reenable(scope, flags, root, names, ch)),
        "link" => none(unit_file_link(scope, flags, root, names, ch)),
        "preset" => unit_file_preset(scope, flags, root, names, c.preset_mode, ch).map(|_| None),
        "mask" => none(unit_file_mask(scope, flags, root, names, ch)),
        "unmask" => none(unit_file_unmask(scope, flags, root, names, ch)),
        _ => none(unit_file_revert(scope, root, names, ch)),
    };
    install_changes_dump(r.map(drop), verb, &changes, c.quiet)?;
    r
}

/// Tells about units that remain enabled for all users.
fn warn_enabled_in_global_scope(c: &Context, names: &[String]) -> Result {
    let mut enabled_in_global_scope = vec![];
    for name in names {
        match unit_file_get_state(RuntimeScope::Global, c.root.as_deref(), name) {
            Ok(UnitFileState::Enabled | UnitFileState::EnabledRuntime) => {
                enabled_in_global_scope.push(name.as_str());
            }
            Ok(_) | Err(Errno::ENOENT) => {}
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to get unit file state for {name}"
                ));
            }
        }
    }
    if !enabled_in_global_scope.is_empty() {
        log_notice!(
            "The following unit files have been enabled in global scope. This means\n\
             they will still be started automatically after a successful disablement\n\
             in user scope:\n{}",
            enabled_in_global_scope.join(", ")
        );
    }
    Ok(())
}

/// The part of --now: starts or stops the units.
fn start_after_enable(c: &mut Context, verb: &str, names: &[String], data: usize) -> Result<i32> {
    // Whether paths are possible, and whether templates make sense.
    let (start_verb, accept_path, prohibit_templates) = match verb {
        "enable" => ("start", true, true),
        "disable" | "mask" => ("stop", false, false),
        // As reenable is about what is enabled already, it does not start what does not run. This also
        // allows to glob the instances of templates.
        "reenable" => ("try-restart", true, false),
        _ => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "--now can only be used with verb enable, disable, reenable, or mask."
            ));
        }
    };

    match install_client_side(c) {
        InstallClientSide::No => {}
        InstallClientSide::Override | InstallClientSide::Offline | InstallClientSide::NotBooted => {
            // What does not run does not have to be stopped.
            if start_verb != "stop" {
                log_warning!(
                    "Cannot {start_verb} unit with --now when systemd is not running, ignoring."
                );
            }
            return Ok(0);
        }
        InstallClientSide::ArgRoot => {
            return Err(log_error_synthetic!(
                Errno::EREMOTE,
                "--now cannot be used with --root=."
            ));
        }
        InstallClientSide::GlobalScope => {
            return Err(log_error_synthetic!(
                Errno::EREMOTE,
                "--now cannot be used with --global."
            ));
        }
    }

    let mut new_args = vec![start_verb.to_owned()];
    for name in names {
        let unit_name = if accept_path {
            path_extract_filename(name)
                .map_err(|e| log_error_errno!(e, "Failed to extract filename of '{name}'"))?
        } else {
            name.clone()
        };
        if !unit_name_is_valid(&unit_name, UnitNameFlags::TEMPLATE) {
            new_args.push(unit_name);
        } else if prohibit_templates {
            // What was enabled is DefaultInstance=, all instances would be something else.
            log_warning!("Template unit is not supported by {verb} --now, skipping: {unit_name}");
        } else {
            new_args.push(
                unit_name_replace_instance_full(&unit_name, "*", true)
                    .map_err(|e| log_error_errno!(e, "Failed to glob unit name '{unit_name}'"))?,
            );
        }
    }
    verb_start(&new_args, data, c)
}

pub fn verb_enable(args: &[String], data: usize, c: &mut Context) -> Result<i32> {
    let verb = args[0].as_str();
    if verb == "preset" && should_bypass("SYSTEMD_PRESET") {
        return Ok(0);
    }

    let mut names = mangle_names(c, &format!("to {verb}"), &args[1..])?;
    match verb {
        "disable" => normalize_names(&mut names)?,
        "link" => normalize_link_paths(c, &mut names)?,
        _ => {}
    }

    let carries_install_info = if install_client_side(c) == InstallClientSide::No {
        if matches!(verb, "mask" | "unmask") {
            let lp = lookup_paths_init_or_warn(
                c.runtime_scope,
                LookupPathsFlags::empty(),
                c.root.as_deref(),
            )?;
            for name in &names {
                if !unit_exists(c, &lp, name)? {
                    log_notice!("Unit {name} does not exist, proceeding anyway.");
                }
            }
        }
        let bus = c.acquire_bus(BusFocus::Manager)?;
        enable_server_side(c, &bus, verb, &names)?.filter(|_| verb != "preset")
    } else {
        enable_client_side(c, verb, &names)?
    };

    if carries_install_info == Some(false) && !c.quiet && !c.no_warn {
        // The space in the fourth line keeps it from being left out.
        log_notice!(
            "The unit files have no installation config (WantedBy=, RequiredBy=, UpheldBy=,\n\
             Also=, or Alias= settings in the [Install] section, and DefaultInstance= for\n\
             template units). This means they are not meant to be enabled or disabled using systemctl.\n\
             \x20\n\
             Possible reasons for having these kinds of units are:\n\
             {bullet} A unit may be statically enabled by being symlinked from another unit's\n\
             \x20 .wants/, .requires/, or .upholds/ directory.\n\
             {bullet} A unit's purpose may be to act as a helper for some other unit which has\n\
             \x20 a requirement dependency on it.\n\
             {bullet} A unit may be started when needed via activation (socket, path, timer,\n\
             \x20 D-Bus, udev, scripted systemctl call, ...).\n\
             {bullet} In case of template units, the unit is meant to be enabled with some\n\
             \x20 instance name specified.",
            bullet = glyph(Glyph::Bullet)
        );
    }

    if verb == "disable" && c.runtime_scope == RuntimeScope::User && !c.quiet && !c.no_warn {
        warn_enabled_in_global_scope(c, &names)?;
    }

    if c.now {
        start_after_enable(c, verb, &names, data)
    } else {
        Ok(0)
    }
}
