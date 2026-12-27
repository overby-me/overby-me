//! `src/systemctl/systemctl-whoami.c`

use sd_basic::parse_util::parse_pid;
use sd_basic::{Errno, Result};
use sd_bus_shared::bus_util::BusTransport;
use sd_shared::log_error_synthetic;

use crate::systemctl::Context;
use crate::util::{BusFocus, get_unit_by_pid, lookup_unit_by_pidref, ret_gather};

pub fn verb_whoami(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus(BusFocus::Full)?;

    if args.len() <= 1 {
        if c.transport != BusTransport::Local {
            return Err(log_error_synthetic!(
                Errno::EREMOTE,
                "Refusing to look up our local PID on remote host."
            ));
        }
        // We cannot go away while asking, hence no pidfd.
        println!("{}", get_unit_by_pid(&bus, 0)?.unit);
        return Ok(0);
    }

    let mut ret = Ok(());
    for pidstr in &args[1..] {
        let pid = parse_pid(pidstr)
            .map_err(|e| log_error_synthetic!(e, "Invalid PID specified: {pidstr}"))?;
        let r = lookup_unit_by_pidref(c, &bus, pid);
        if let Ok(u) = &r {
            println!("{}", u.unit);
        }
        ret_gather(&mut ret, r);
    }
    ret.map(|()| 0)
}
