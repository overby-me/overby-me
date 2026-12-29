//! `src/systemctl/systemctl-daemon-reload.c`

use sd_basic::constants::DAEMON_RELOAD_TIMEOUT_SEC;
use sd_basic::{Errno, Result, log_debug_errno_field, log_error_errno_field};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_message_new_method_call};
use sd_bus_shared::bus_util::bus_log_create_error;

use crate::systemctl::Context;
use crate::util::BusFocus;

/// Calls "Reload" or "Reexecute". With `graceful` a failure is fine, and false is returned.
pub fn daemon_reload(c: &mut Context, method: &str, graceful: bool) -> Result<bool> {
    let bus = c.acquire_bus(BusFocus::Manager)?;
    c.polkit_agent_open_maybe();

    let m = bus_message_new_method_call(&bus, &BUS_SYSTEMD_MGR, method)
        .map_err(bus_log_create_error)?;
    // Reloading may take long.
    match bus.call(m, DAEMON_RELOAD_TIMEOUT_SEC) {
        Ok(_) => Ok(true),
        // A manager that reexecutes itself hangs up instead of replying.
        Err(e)
            if method == "Reexecute"
                && matches!(e.errno(), Errno::ETIMEDOUT | Errno::ECONNRESET) =>
        {
            Ok(true)
        }
        Err(e) if graceful => {
            log_debug_errno_field!(e, "{method} daemon failed via the bus, ignoring: {e}");
            Ok(false)
        }
        Err(e) => Err(log_error_errno_field!(
            e.errno(),
            "{method} daemon failed: {e}"
        )),
    }
}

pub fn verb_daemon_reload(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    daemon_reload(
        c,
        if args[0] == "daemon-reexec" {
            "Reexecute"
        } else {
            "Reload"
        },
        false,
    )?;
    Ok(0)
}
