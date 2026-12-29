//! `src/systemctl/systemctl-clean-or-freeze.c`

use sd_basic::{Result, log_error_errno, log_error_errno_field};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_bus_shared::bus_wait_for_units::*;

use crate::systemctl::Context;
use crate::util::{BusFocus, expand_unit_names, ret_gather};

pub fn verb_clean_or_freeze(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus(BusFocus::Full)?;
    c.polkit_agent_open_maybe();

    if c.clean_what.is_empty() {
        c.clean_what = ["cache", "runtime", "fdstore"].map(Into::into).into();
    }

    let (names, _) = expand_unit_names(c, &bus, &args[1..], None)
        .map_err(|e| log_error_errno!(e, "Failed to expand names"))?;
    let mut w = (!c.no_block).then(|| bus_wait_for_units_new(&bus));

    let verb = args[0].as_str();
    let method = match verb {
        "clean" => "CleanUnit",
        "freeze" => "FreezeUnit",
        _ => "ThawUnit",
    };

    let mut ret = Ok(());
    for name in &names {
        if w.is_some() {
            // The unit must not go away while we wait.
            if let Err(e) = bus_call_method(&bus, &BUS_SYSTEMD_MGR, "RefUnit", &(name,)) {
                log_error_errno_field!(e, "Failed to add reference to unit {name}: {e}");
                ret_gather::<()>(&mut ret, Err(e.errno()));
                continue;
            }
        }

        let r = if method == "CleanUnit" {
            bus_call_method(&bus, &BUS_SYSTEMD_MGR, method, &(name, &c.clean_what))
        } else {
            bus_call_method(&bus, &BUS_SYSTEMD_MGR, method, &(name,))
        };
        if let Err(e) = r {
            log_error_errno_field!(e, "Failed to {verb} unit {name}: {e}");
            ret_gather::<()>(&mut ret, Err(e.errno()));
            continue;
        }

        if let Some(w) = &mut w {
            let flags = BusWaitForUnitsFlags::REFFED | BusWaitForUnitsFlags::MAINTENANCE_END;
            bus_wait_for_units_add_unit(w, name, flags, None)
                .map_err(|e| log_error_errno!(e, "Failed to watch unit {name}"))?;
        }
    }

    if let Some(w) = &mut w {
        let r = bus_wait_for_units_run(w)
            .map_err(|e| log_error_errno!(e, "Failed to wait for units"))?;
        if r == BusWaitForUnitsState::Failure {
            return Ok(libc::EXIT_FAILURE);
        }
    }
    ret.map(|()| 0)
}
