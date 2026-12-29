//! `src/systemctl/systemctl-reset-failed.c`

use sd_basic::{Result, log_error_errno, log_error_errno_field};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};

use crate::systemctl::Context;
use crate::trivial_method::verb_trivial_method;
use crate::util::{BusFocus, expand_unit_names, ret_gather};

pub fn verb_reset_failed(args: &[String], data: usize, c: &mut Context) -> Result<i32> {
    if args.len() <= 1 {
        return verb_trivial_method(args, data, c);
    }

    let bus = c.acquire_bus(BusFocus::Manager)?;
    c.polkit_agent_open_maybe();

    let (names, _) = expand_unit_names(c, &bus, &args[1..], None)
        .map_err(|e| log_error_errno!(e, "Failed to expand names"))?;
    let mut r = Ok(());
    for name in &names {
        if let Err(e) = bus_call_method(&bus, &BUS_SYSTEMD_MGR, "ResetFailedUnit", &(name,)) {
            log_error_errno_field!(e, "Failed to reset failed state of unit {name}: {e}");
            ret_gather::<()>(&mut r, Err(e.errno()));
        }
    }
    r.map(|()| 0)
}
