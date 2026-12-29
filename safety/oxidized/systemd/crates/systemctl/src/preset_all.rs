//! `src/systemctl/systemctl-preset-all.c`

use sd_basic::Result;
use sd_basic::install::{install_changes_dump, unit_file_preset_all};
use sd_basic::log_error_errno_field;
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_bus_shared::bus_unit_util::bus_deserialize_and_dump_unit_file_changes;

use sd_shared::verbs::should_bypass;

use crate::daemon_reload::daemon_reload;
use crate::systemctl::Context;
use crate::util::{BusFocus, InstallClientSide, install_client_side, unit_file_flags_from_args};

pub fn verb_preset_all(_args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    if should_bypass("SYSTEMD_PRESET") {
        return Ok(0);
    }

    if install_client_side(c) != InstallClientSide::No {
        let mut changes = vec![];
        let r = unit_file_preset_all(
            c.runtime_scope,
            unit_file_flags_from_args(c),
            c.root.as_deref(),
            c.preset_mode,
            &mut changes,
        );
        // Failures that concern only some of the units are shown, but do not count.
        let _ = install_changes_dump(r.map(drop), "preset all", &changes, c.quiet);
        return r.map(|_| 0);
    }

    let bus = c.acquire_bus(BusFocus::Manager)?;
    c.polkit_agent_open_maybe();

    let args = (c.preset_mode.as_str(), c.runtime, c.force > 0);
    let reply = bus_call_method(&bus, &BUS_SYSTEMD_MGR, "PresetAllUnitFiles", &args)
        .map_err(|e| log_error_errno_field!(e.errno(), "Failed to preset all units: {e}"))?;
    bus_deserialize_and_dump_unit_file_changes(&reply, c.quiet)?;
    if !c.no_reload {
        daemon_reload(c, "Reload", false)?;
    }
    Ok(0)
}
