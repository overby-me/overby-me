//! `src/systemctl/systemctl-is-enabled.c`

use sd_basic::install::{
    InstallChangeType, UnitFileFlags, UnitFileState, unit_file_disable, unit_file_get_state,
};
use sd_basic::{Errno, Result, log_error_errno};
use sd_bus::Bus;
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_bus_shared::bus_util::bus_log_parse_error;
use sd_shared::log_error_synthetic;

use crate::systemctl::Context;
use crate::util::*;

fn show_installation_targets_client_side(c: &Context, name: &str) -> Result {
    let mut flags = UnitFileFlags::DRY_RUN;
    flags.set(UnitFileFlags::RUNTIME, c.runtime);

    let mut changes = vec![];
    unit_file_disable(
        c.runtime_scope,
        flags,
        c.root.as_deref(),
        &[name.to_owned()],
        &mut changes,
    )
    .map_err(|e| log_error_errno!(e, "Failed to get file links for {name}"))?;
    for change in changes
        .iter()
        .filter(|c| c.result == Ok(InstallChangeType::Unlink))
    {
        println!("  {}", change.path);
    }
    Ok(())
}

fn show_installation_targets(c: &Context, bus: &Bus, name: &str) -> Result {
    let reply = bus_call_method(
        bus,
        &BUS_SYSTEMD_MGR,
        "GetUnitFileLinks",
        &(name, c.runtime),
    )
    .map_err(|e| {
        log_error_synthetic!(e.errno(), "Failed to get unit file links for {name}: {e}")
    })?;
    for link in reply.read::<Vec<&str>>().map_err(bus_log_parse_error)? {
        println!("  {link}");
    }
    Ok(())
}

pub fn verb_is_enabled(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let names = mangle_names(c, "to check", &args[1..])?;
    let (mut not_found, mut enabled) = (true, false);

    let bus = if install_client_side(c) == InstallClientSide::No {
        Some(c.acquire_bus(BusFocus::Manager)?)
    } else {
        None
    };

    for name in &names {
        let state = match &bus {
            None => unit_file_get_state(c.runtime_scope, c.root.as_deref(), name)
                .map(|s| s.as_str().to_owned())
                .map_err(|e| match e {
                    Errno::ENOENT => e,
                    _ => log_error_errno!(e, "Failed to get unit file state for {name}"),
                }),
            Some(bus) => match bus_call_method(bus, &BUS_SYSTEMD_MGR, "GetUnitFileState", &(name,))
            {
                Ok(reply) => Ok(reply.read::<String>().map_err(bus_log_parse_error)?),
                Err(e) if e.errno() == Errno::ENOENT => Err(Errno::ENOENT),
                Err(e) => Err(log_error_synthetic!(
                    e.errno(),
                    "Failed to get unit file state for {name}: {e}"
                )),
            },
        };
        let state = match state {
            Err(Errno::ENOENT) => {
                if !c.quiet {
                    println!("not-found");
                }
                continue;
            }
            r => r?,
        };
        not_found = false;

        enabled |= matches!(
            UnitFileState::from_string(&state),
            Some(
                UnitFileState::Enabled
                    | UnitFileState::EnabledRuntime
                    | UnitFileState::Static
                    | UnitFileState::Alias
                    | UnitFileState::Indirect
                    | UnitFileState::Generated
            )
        );

        if !c.quiet {
            println!("{state}");
            if c.full {
                match &bus {
                    Some(bus) => show_installation_targets(c, bus, name)?,
                    None => show_installation_targets_client_side(c, name)?,
                }
            }
        }
    }

    Ok(match (enabled, not_found) {
        (true, _) => libc::EXIT_SUCCESS,
        (false, true) => EXIT_PROGRAM_OR_SERVICES_STATUS_UNKNOWN,
        (false, false) => libc::EXIT_FAILURE,
    })
}
