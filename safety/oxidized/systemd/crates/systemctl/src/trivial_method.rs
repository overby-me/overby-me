//! `src/systemctl/systemctl-trivial-method.c`: verbs that call a method of the manager without
//! arguments, and nothing else.

use sd_basic::{Result, log_error_errno_field};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};

use crate::systemctl::{Action, Context};
use crate::util::BusFocus;

pub fn verb_trivial_method(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    if c.dry_run {
        return Ok(0);
    }

    let bus = c.acquire_bus(BusFocus::Manager)?;
    c.polkit_agent_open_maybe();

    let method = match args[0].as_str() {
        "clear-jobs" | "cancel" => "ClearJobs",
        "reset-failed" => "ResetFailed",
        "halt" => "Halt",
        "reboot" => "Reboot",
        "kexec" => "KExec",
        "soft-reboot" => "SoftReboot",
        "exit" => "Exit",
        _ => "PowerOff",
    };
    bus_call_method(&bus, &BUS_SYSTEMD_MGR, method, &()).map_err(|e| {
        // The legacy commands have another way of doing it to fall back to.
        if c.action == Action::Systemctl {
            log_error_errno_field!(e, "Failed to execute operation: {e}");
        }
        e.errno()
    })?;
    Ok(0)
}
