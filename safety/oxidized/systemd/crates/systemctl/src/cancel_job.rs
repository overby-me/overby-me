//! `src/systemctl/systemctl-cancel-job.c`

use sd_basic::parse_util::safe_atou;
use sd_basic::{Result, log_error_errno, log_warning};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};

use crate::systemctl::Context;
use crate::trivial_method::verb_trivial_method;
use crate::util::{BusFocus, ret_gather};

pub fn verb_cancel(args: &[String], data: usize, c: &mut Context) -> Result<i32> {
    if args.len() <= 1 {
        return verb_trivial_method(args, data, c);
    }

    let bus = c.acquire_bus(BusFocus::Manager)?;
    c.polkit_agent_open_maybe();

    let mut r = Ok(());
    for name in &args[1..] {
        let id = safe_atou(name)
            .map_err(|e| log_error_errno!(e, "Failed to parse job id \"{name}\""))?;
        if let Err(e) = bus_call_method(&bus, &BUS_SYSTEMD_MGR, "CancelJob", &(id,)) {
            log_warning!("Failed to cancel job {id}, ignoring: {e}");
            ret_gather::<()>(&mut r, Err(e.errno()));
        }
    }
    r.map(|()| 0)
}
