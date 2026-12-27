//! `src/systemctl/systemctl-is-active.c`

use sd_basic::unit_def::UnitActiveState;
use sd_basic::{Result, log_error_errno};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_get_property_value};
use sd_bus_shared::bus_unit_util::unit_load_state;
use sd_shared::log_error_synthetic;

use crate::systemctl::Context;
use crate::util::*;

/// `code` is the exit status if none of the units is in a good state.
fn check_unit_generic(
    c: &mut Context,
    code: i32,
    good_states: &[UnitActiveState],
    args: &[String],
) -> Result<i32> {
    let bus = c.acquire_bus(BusFocus::Manager)?;
    let (names, _) = expand_unit_names(c, &bus, args, None)
        .map_err(|e| log_error_errno!(e, "Failed to expand names"))?;

    let (mut not_found, mut ok) = (true, false);
    for name in &names {
        let active_state = get_state_one_unit(&bus, name)?;
        let load_state = unit_load_state(&bus, name)?;
        if !c.quiet {
            println!("{active_state}");
        }
        ok |= good_states.contains(&active_state);
        not_found &= load_state == "not-found";
    }

    Ok(match (ok, not_found) {
        (true, _) => libc::EXIT_SUCCESS,
        // The LSB's "program or service status is unknown" is for units without a unit file.
        (false, true) => EXIT_PROGRAM_OR_SERVICES_STATUS_UNKNOWN,
        (false, false) => code,
    })
}

pub fn verb_is_active(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let states = [
        UnitActiveState::Active,
        UnitActiveState::Reloading,
        UnitActiveState::Refreshing,
    ];
    check_unit_generic(c, EXIT_PROGRAM_NOT_RUNNING, &states, &args[1..])
}

pub fn verb_is_failed(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    if args.len() > 1 {
        return check_unit_generic(
            c,
            EXIT_PROGRAM_DEAD_AND_PID_EXISTS,
            &[UnitActiveState::Failed],
            &args[1..],
        );
    }

    // Without a unit the question is whether there are any failed ones.
    let bus = c.acquire_bus(BusFocus::Manager)?;
    let state: String = bus_get_property_value(&bus, &BUS_SYSTEMD_MGR, "SystemState")
        .map_err(|e| log_error_synthetic!(e.errno(), "Failed to query system state: {e}"))?;
    if !c.quiet {
        println!("{state}");
    }
    Ok(if state == "degraded" {
        libc::EXIT_SUCCESS
    } else {
        libc::EXIT_FAILURE
    })
}
