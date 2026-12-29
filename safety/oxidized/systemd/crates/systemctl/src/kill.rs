//! `src/systemctl/systemctl-kill.c`

use sd_basic::{Errno, Result, log_error_errno, log_error_errno_field};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_bus_shared::bus_wait_for_units::*;
use sd_shared::log_error_synthetic;

use crate::systemctl::Context;
use crate::util::{BusFocus, expand_unit_names, ret_gather};

pub fn verb_kill(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    if c.kill_subgroup.is_some() && c.kill_value.is_some() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--kill-subgroup= and --kill-value= may not be combined."
        ));
    }

    let bus = c.acquire_bus(BusFocus::Manager)?;
    let mut w = c.wait.then(|| bus_wait_for_units_new(&bus));
    c.polkit_agent_open_maybe();

    let default = if c.kill_subgroup.is_some() {
        "cgroup"
    } else {
        "all"
    };
    let mut kill_whom = c.kill_whom.clone().unwrap_or_else(|| default.into());
    if c.job_mode() == "fail" {
        kill_whom += "-fail";
    }

    let (names, _) = expand_unit_names(c, &bus, &args[1..], None)
        .map_err(|e| log_error_errno!(e, "Failed to expand names"))?;
    let mut r = Ok(());
    for name in &names {
        let q = if let Some(value) = c.kill_value {
            bus_call_method(
                &bus,
                &BUS_SYSTEMD_MGR,
                "QueueSignalUnit",
                &(name, &kill_whom, c.signal, value),
            )
        } else if let Some(subgroup) = &c.kill_subgroup {
            bus_call_method(
                &bus,
                &BUS_SYSTEMD_MGR,
                "KillUnitSubgroup",
                &(name, &kill_whom, subgroup, c.signal),
            )
        } else {
            bus_call_method(
                &bus,
                &BUS_SYSTEMD_MGR,
                "KillUnit",
                &(name, &kill_whom, c.signal),
            )
        };
        if let Err(e) = q {
            log_error_errno_field!(e, "Failed to kill unit {name}: {e}");
            ret_gather::<()>(&mut r, Err(e.errno()));
            continue;
        }

        if let Some(w) = &mut w {
            let flags = BusWaitForUnitsFlags::INACTIVE | BusWaitForUnitsFlags::NO_JOB;
            let q = bus_wait_for_units_add_unit(w, name, flags, None);
            ret_gather(
                &mut r,
                q.map_err(|e| log_error_errno!(e, "Failed to watch unit {name}")),
            );
        }
    }

    if let Some(w) = &mut w {
        let q = bus_wait_for_units_run(w)
            .map_err(|e| log_error_errno!(e, "Failed to wait for units"))?;
        if q == BusWaitForUnitsState::Failure {
            ret_gather::<()>(&mut r, Err(Errno::EIO));
        }
    }
    r.map(|()| 0)
}
