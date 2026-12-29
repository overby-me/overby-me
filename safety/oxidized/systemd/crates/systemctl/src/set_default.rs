//! `src/systemctl/systemctl-set-default.c`

use sd_basic::install::{
    UnitFileFlags, install_changes_dump, unit_file_get_default, unit_file_set_default,
};
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_parse, proc_cmdline_value_missing};
use sd_basic::unit_file::runlevel_to_target;
use sd_basic::unit_name::{UnitNameFlags, unit_name_is_valid, unit_name_mangle_with_suffix};
use sd_basic::{
    Errno, Result, log_debug_errno, log_error_errno, log_error_errno_field, log_notice, log_warning,
};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_bus_shared::bus_unit_util::bus_deserialize_and_dump_unit_file_changes;
use sd_bus_shared::bus_util::bus_log_parse_error;

use crate::daemon_reload::daemon_reload;
use crate::systemctl::Context;
use crate::util::{BusFocus, InstallClientSide, install_client_side};

fn emit_cmdline_warning(c: &Context) {
    // The command line does not concern a container.
    if c.quiet || c.root.is_some() {
        return;
    }

    let mut override_ = None;
    let r = proc_cmdline_parse(
        |key, value| {
            if key == "systemd.unit" {
                if proc_cmdline_value_missing(key, value) {
                    return Ok(());
                }
                let value = value.unwrap_or("");
                if !unit_name_is_valid(value, UnitNameFlags::PLAIN | UnitNameFlags::INSTANCE) {
                    log_warning!("Unit name specified on {key}= is not valid, ignoring: {value}");
                    return Ok(());
                }
                override_ = Some(key.to_owned());
            } else if value.is_none() && runlevel_to_target(key).is_some() {
                override_ = Some(key.to_owned());
            }
            Ok(())
        },
        ProcCmdlineFlags::empty(),
    );
    if let Err(e) = r {
        log_debug_errno!(e, "Failed to parse kernel command line, ignoring");
    }
    if let Some(o) = override_ {
        log_notice!(
            "Note: found \"{o}\" on the kernel command line, which overrides the default unit."
        );
    }
}

fn determine_default(c: &mut Context) -> Result<String> {
    if install_client_side(c) != InstallClientSide::No {
        return unit_file_get_default(c.runtime_scope, c.root.as_deref()).map_err(|e| match e {
            Errno::ERFKILL => {
                log_error_errno_field!(e, "Failed to get default target: Unit file is masked.")
            }
            _ => log_error_errno!(e, "Failed to get default target"),
        });
    }
    let bus = c.acquire_bus(BusFocus::Manager)?;
    let reply = bus_call_method(&bus, &BUS_SYSTEMD_MGR, "GetDefaultTarget", &())
        .map_err(|e| log_error_errno_field!(e.errno(), "Failed to get default target: {e}"))?;
    reply.read().map_err(bus_log_parse_error)
}

pub fn verb_get_default(_args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    println!("{}", determine_default(c)?);
    emit_cmdline_warning(c);
    Ok(0)
}

pub fn verb_set_default(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let unit =
        unit_name_mangle_with_suffix(&args[1], Some("set-default"), c.mangle_flags(), ".target")
            .map_err(|e| log_error_errno!(e, "Failed to mangle unit name"))?;

    if install_client_side(c) != InstallClientSide::No {
        let mut changes = vec![];
        let r = unit_file_set_default(
            c.runtime_scope,
            UnitFileFlags::FORCE,
            c.root.as_deref(),
            &unit,
            &mut changes,
        );
        install_changes_dump(r, "set default", &changes, c.quiet)?;
    } else {
        c.polkit_agent_open_maybe();
        let bus = c.acquire_bus(BusFocus::Manager)?;
        let reply = bus_call_method(&bus, &BUS_SYSTEMD_MGR, "SetDefaultTarget", &(&unit, true))
            .map_err(|e| log_error_errno_field!(e.errno(), "Failed to set default target: {e}"))?;
        bus_deserialize_and_dump_unit_file_changes(&reply, c.quiet)?;
        if !c.no_reload {
            daemon_reload(c, "Reload", false)?;
        }
    }

    emit_cmdline_warning(c);

    if !c.quiet {
        let default = determine_default(c)?;
        if default != unit {
            log_notice!("Note: \"{default}\" is the default unit (possibly a runtime override).");
        }
    }
    Ok(0)
}
