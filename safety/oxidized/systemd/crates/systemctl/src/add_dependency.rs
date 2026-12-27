//! `src/systemctl/systemctl-add-dependency.c`

use sd_basic::install::{install_changes_dump, unit_file_add_dependency};
use sd_basic::unit_def::UnitDependency;
use sd_basic::unit_name::unit_name_mangle_with_suffix;
use sd_basic::{Result, log_error_errno};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_bus_shared::bus_unit_util::bus_deserialize_and_dump_unit_file_changes;
use sd_shared::log_error_synthetic;

use crate::daemon_reload::daemon_reload;
use crate::systemctl::Context;
use crate::util::{
    BusFocus, InstallClientSide, install_client_side, mangle_names, unit_file_flags_from_args,
};

pub fn verb_add_dependency(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let target =
        unit_name_mangle_with_suffix(&args[1], Some("as target"), c.mangle_flags(), ".target")
            .map_err(|e| log_error_errno!(e, "Failed to mangle unit name"))?;
    let names = mangle_names(c, "as dependency", &args[2..])?;
    let dep = if args[0] == "add-wants" {
        UnitDependency::Wants
    } else {
        UnitDependency::Requires
    };

    if install_client_side(c) != InstallClientSide::No {
        let mut changes = vec![];
        let r = unit_file_add_dependency(
            c.runtime_scope,
            unit_file_flags_from_args(c),
            c.root.as_deref(),
            &names,
            &target,
            dep,
            &mut changes,
        );
        install_changes_dump(r.map(drop), "add dependency on", &changes, c.quiet)?;
        return Ok(0);
    }

    let bus = c.acquire_bus(BusFocus::Manager)?;
    c.polkit_agent_open_maybe();

    let args = (&names, &target, dep.as_str(), c.runtime, c.force > 0);
    let reply = bus_call_method(&bus, &BUS_SYSTEMD_MGR, "AddDependencyUnitFiles", &args)
        .map_err(|e| log_error_synthetic!(e.errno(), "Failed to add dependency: {e}"))?;
    bus_deserialize_and_dump_unit_file_changes(&reply, c.quiet)?;
    if !c.no_reload {
        daemon_reload(c, "Reload", false)?;
    }
    Ok(0)
}
