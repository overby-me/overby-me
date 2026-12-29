//! `src/systemctl/systemctl-edit.c`

use std::path::Path;

use sd_basic::ansi_color::{ansi_highlight_magenta, ansi_highlight_red, ansi_normal, on_tty};
use sd_basic::edit_util::{
    DROPIN_MARKER_END, DROPIN_MARKER_START, EditFileContext, do_edit_files_and_install,
    edit_files_add,
};
use sd_basic::label_util::mac_init;
use sd_basic::path_lookup::{
    LookupPaths, LookupPathsFlags, lookup_paths_init, lookup_paths_init_or_warn,
};
use sd_basic::path_util::{filename_is_valid, path_equal, path_extract_filename, path_join};
use sd_basic::terminal_util::ask_char;
use sd_basic::unit_name::{
    UnitNameFlags, unit_name_is_valid, unit_name_replace_instance, unit_name_to_instance,
};
use sd_basic::{
    Errno, Result, log_debug_errno_field, log_error_errno, log_error_errno_field, log_info,
    log_warning,
};
use sd_bus::{Bus, RuntimeScope};
use sd_bus_shared::bus_util::BusTransport;
use sd_shared::log_error_synthetic;
use sd_shared::pretty_print::{CatFlags, cat_files};

use crate::daemon_reload::daemon_reload;
use crate::systemctl::Context;
use crate::util::*;

pub fn verb_cat(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    // Include all units, as if --all was used.
    if c.states.is_empty() {
        c.all = true;
    }
    if c.transport != BusTransport::Local {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Cannot remotely cat units."
        ));
    }

    let lp = lookup_paths_init_or_warn(
        c.runtime_scope,
        LookupPathsFlags::empty(),
        c.root.as_deref(),
    )?;

    let (bus, names) = if install_client_side(c) == InstallClientSide::No {
        let bus = c.acquire_bus(BusFocus::Manager)?;
        let (mut names, _) = expand_unit_names(c, &bus, &args[1..], None)
            .map_err(|e| log_error_errno!(e, "Failed to expand names"))?;
        maybe_extend_with_unit_dependencies(c, &bus, &mut names);
        (Some(bus), names)
    } else {
        (None, mangle_names(c, "to cat", &args[1..])?)
    };

    c.pager_open();

    let mut rc = Ok(0);
    let mut first = true;
    let mut maps = NameMaps::default();
    for name in &names {
        let (red, magenta, normal) = (
            ansi_highlight_red(),
            ansi_highlight_magenta(),
            ansi_normal(),
        );
        let paths = match unit_find_paths(c, bus.as_ref(), name, &lp, &mut maps) {
            Err(Errno::ERFKILL) => {
                println!("{magenta}# Unit {name} is masked{normal}.");
                continue;
            }
            Err(Errno::EKEYREJECTED) => {
                println!("{magenta}# Unit {name} could not be loaded.{normal}");
                continue;
            }
            r => r?,
        };
        if paths.is_empty() {
            // Skip units that are not on disk, but do not call it a success.
            if c.force == 0 {
                rc = Err(Errno::ENOENT);
            }
            continue;
        }

        if !first {
            println!();
        }
        first = false;

        if bus
            .as_ref()
            .is_some_and(|bus| need_daemon_reload(bus, name))
        {
            eprintln!(
                "{red}# Warning: {name} changed on disk, the version systemd has loaded is outdated.\n\
                 {red}# This output shows the current version of the unit's original fragment and drop-in files.\n\
                 {red}# If fragments or drop-ins were added or removed, they are not properly reflected in this output.\n\
                 {red}# Run 'systemctl{} daemon-reload' to reload units.{normal}",
                c.user_option()
            );
        }

        cat_files(
            paths.fragment_path.as_deref(),
            &paths.dropin_paths,
            CatFlags::FORMAT_HAS_SECTIONS,
        )?;
    }
    rc
}

fn exists(path: &str) -> bool {
    Path::new(path).exists()
}

/// Where the user's own version of a unit file goes.
fn get_file_to_edit(c: &Context, lp: &LookupPaths, name: &str) -> Result<String> {
    let join = |dir: &Option<String>| {
        dir.as_ref()
            .map(|d| path_join(&[d, name]))
            .ok_or(Errno::EINVAL)
    };
    let path = join(&lp.persistent_config)?;
    if !c.runtime {
        return Ok(path);
    }
    let run = join(&lp.runtime_config)?;
    if exists(&path) {
        return Err(log_error_synthetic!(
            Errno::EEXIST,
            "Refusing to create \"{run}\" because it would be overridden by \"{path}\" anyway."
        ));
    }
    Ok(run)
}

fn unit_file_create_copy(
    c: &Context,
    context: &mut EditFileContext,
    lp: &LookupPaths,
    unit_name: &str,
    fragment_path: &str,
) -> Result {
    let new_path = get_file_to_edit(c, lp, unit_name)?;
    if !path_equal(fragment_path, &new_path) && exists(&new_path) {
        let response = ask_char(
            "yn",
            &format!(
                "\"{new_path}\" already exists. Overwrite with \"{fragment_path}\"? [(y)es, (n)o] "
            ),
        )?;
        if response != b'y' {
            log_warning!("{unit_name} skipped.");
            return Err(Errno::EKEYREJECTED);
        }
    }
    edit_files_add(context, &new_path, Some(fragment_path), None);
    Ok(())
}

fn find_paths_to_edit(
    c: &Context,
    bus: Option<&Bus>,
    context: &mut EditFileContext,
    names: &[String],
) -> Result {
    let drop_in = match c.drop_in.as_deref() {
        None | Some("") => "override.conf".into(),
        Some(d) if d.ends_with(".conf") => d.to_owned(),
        Some(d) => format!("{d}.conf"),
    };
    if !filename_is_valid(&drop_in) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid drop-in file name '{drop_in}'."
        ));
    }
    let suffix = format!(".d/{drop_in}");

    let lp = lookup_paths_init(
        c.runtime_scope,
        LookupPathsFlags::empty(),
        c.root.as_deref(),
    )?;
    let mut maps = NameMaps::default();

    for name in names {
        let mut r = unit_find_paths(c, bus, name, &lp, &mut maps);
        if r.as_ref().err() == Some(&Errno::EKEYREJECTED) && bus.is_some() {
            // The manager does not tell the path of a unit it could not load, so find it ourselves.
            log_debug_errno_field!(
                Errno::EKEYREJECTED,
                "Unit '{name}' was not loaded correctly, retrying client-side."
            );
            r = unit_find_paths(c, None, name, &lp, &mut maps);
        }
        let UnitPaths {
            fragment_path,
            mut dropin_paths,
        } = r.map_err(|e| {
            if e == Errno::ERFKILL {
                log_error_errno_field!(Errno::ERFKILL, "Unit '{name}' masked, cannot edit.");
            }
            e
        })?;

        let Some(path) = fragment_path else {
            if c.force == 0 {
                log_info!(
                    "Run 'systemctl edit{} --force --full {name}' to create a new unit.",
                    match c.runtime_scope {
                        RuntimeScope::Global => " --global",
                        RuntimeScope::User => " --user",
                        RuntimeScope::System => "",
                    }
                );
                return Err(Errno::ENOENT);
            }
            let suffix = if c.full { "" } else { suffix.as_str() };
            let new_path = get_file_to_edit(c, &lp, &format!("{name}{suffix}"))?;
            edit_files_add(context, &new_path, None, None);
            continue;
        };

        let mut unit_name = path_extract_filename(&path)
            .map_err(|e| log_error_errno!(e, "Failed to extract unit name from path '{path}'"))?;
        // Aliases are followed, but the instance is not to be lost.
        if unit_name_is_valid(name, UnitNameFlags::INSTANCE)
            && unit_name_is_valid(&unit_name, UnitNameFlags::TEMPLATE)
        {
            let (_, instance) = unit_name_to_instance(name)?;
            unit_name = unit_name_replace_instance(&unit_name, instance.as_deref().unwrap_or(""))?;
        }

        if c.full {
            unit_file_create_copy(c, context, &lp, &unit_name, &path)?;
        } else {
            dropin_paths.insert(0, path);
            let new_path = get_file_to_edit(c, &lp, &format!("{unit_name}{suffix}"))?;
            edit_files_add(context, &new_path, None, Some(&dropin_paths));
        }
    }
    Ok(())
}

pub fn verb_edit(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let mut context = EditFileContext::default();
    context.markers = Some((DROPIN_MARKER_START, DROPIN_MARKER_END));
    context.remove_parent = !c.full;
    context.overwrite_with_origin = true;
    context.read_from_stdin = c.stdin;

    if !on_tty() && !c.stdin {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Cannot edit units interactively if not on a tty."
        ));
    }
    if c.transport != BusTransport::Local {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Cannot edit units remotely."
        ));
    }
    mac_init()?;

    let (bus, names) = if install_client_side(c) == InstallClientSide::No {
        let bus = c.acquire_bus(BusFocus::Manager)?;
        let (names, _) = expand_unit_names(c, &bus, &args[1..], None)
            .map_err(|e| log_error_errno!(e, "Failed to expand names"))?;
        (Some(bus), names)
    } else {
        (None, mangle_names(c, "to edit", &args[1..])?)
    };
    if names.is_empty() {
        return Err(log_error_synthetic!(
            Errno::ENOENT,
            "No units matched the specified patterns."
        ));
    }
    if c.stdin && c.full && names.len() != 1 {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "With 'edit --stdin --full', exactly one unit for editing must be specified."
        ));
    }

    find_paths_to_edit(c, bus.as_ref(), &mut context, &names)?;
    do_edit_files_and_install(&mut context)?;

    if !c.no_reload && install_client_side(c) == InstallClientSide::No {
        daemon_reload(c, "Reload", false)?;
    }
    Ok(0)
}
