//! Finding and loading units.

use std::os::fd::OwnedFd;

use indexmap::IndexSet;
use sd_basic::escape::cescape;
use sd_basic::id128::sd_id128_from_string;
use sd_basic::path_util::{path_equal, path_extract_filename_full, path_is_absolute};
use sd_basic::pidref::PidRef;
use sd_basic::unit_def::{UnitLoadState, unit_name_from_dbus_path};
use sd_basic::unit_file::lookup_paths_timestamp_hash_same;
use sd_basic::unit_name::{UnitNameFlags, unit_name_is_valid, unit_name_to_type};
use sd_basic::{Errno, Result, log_full_errno_field, log_warning, log_warning_errno};
use sd_bus::Error;
use sd_bus::names::{BUS_ERROR_NO_UNIT_FOR_INVOCATION_ID, SD_BUS_ERROR_INVALID_ARGS};

use super::queues::manager_dispatch_load_queue;
use super::{BusResult, Manager};
use crate::cgroup::manager_get_unit_by_pidref_watching;
use crate::dbus_unit::bus_unit_validate_load_state;
use crate::unit::{
    UnitIdx, UnitMountDependencyType, unit_add_to_dbus_queue, unit_add_to_gc_queue,
    unit_add_to_load_queue, unit_follow_merge, unit_inactive_or_pending, unit_new_for_name,
    unit_reset_failed, unit_unwatch_pidref, unit_vtable,
};

/// Only a unit that was not found is loaded again without a daemon-reload,
/// since it may be kept as a stub by its dependencies.
pub fn manager_unit_cache_should_retry_load(m: &mut Manager, u: UnitIdx) -> bool {
    if m[u].load_state != UnitLoadState::NotFound {
        return false;
    }
    // Either the cache was updated since the last attempt to load the unit, or
    // it has to be since something changed on disk.
    m.unit_cache_timestamp_hash != m[u].fragment_not_found_timestamp_hash
        || !lookup_paths_timestamp_hash_same(&m.lookup_paths, m.unit_cache_timestamp_hash).0
}

/// Creates the unit without reading anything from disk. Returns true if it was
/// loaded before, otherwise it is in the load queue now.
pub fn manager_load_unit_prepare(
    m: &mut Manager,
    name: Option<&str>,
    path: Option<&str>,
) -> BusResult<(UnitIdx, bool)> {
    let invalid = |message: String| Err(Error::new(SD_BUS_ERROR_INVALID_ARGS, message));

    if let Some(path) = path
        && !path_is_absolute(path)
    {
        return invalid(format!("Path {path} is not absolute."));
    }
    let name = match (name, path) {
        (Some(name), _) => name.to_owned(),
        (None, Some(path)) => match path_extract_filename_full(path)? {
            (_, true) => return invalid(format!("Path '{path}' refers to directory, refusing.")),
            (name, false) => name,
        },
        (None, None) => return Err(Errno::EINVAL.into()),
    };

    if unit_name_to_type(&name).is_none()
        || !unit_name_is_valid(&name, UnitNameFlags::PLAIN | UnitNameFlags::INSTANCE)
    {
        return invalid(if unit_name_is_valid(&name, UnitNameFlags::TEMPLATE) {
            format!("Unit name {name} is missing the instance name.")
        } else {
            format!("Unit name {name} is not valid.")
        });
    }

    let u = match m.unit(&name) {
        Some(u) if !manager_unit_cache_should_retry_load(m, u) => return Ok((u, true)),
        Some(u) => {
            m[u].load_state = UnitLoadState::Stub;
            u
        }
        None => unit_new_for_name(m, &name)?,
    };
    if let Some(path) = path {
        m[u].fragment_path = Some(path.to_owned());
    }

    unit_add_to_load_queue(m, u);
    unit_add_to_dbus_queue(m, u);
    unit_add_to_gc_queue(m, u);
    Ok((u, false))
}

/// Reads the configuration, but does not start anything.
pub fn manager_load_unit(
    m: &mut Manager,
    name: Option<&str>,
    path: Option<&str>,
) -> BusResult<UnitIdx> {
    let (u, loaded) = manager_load_unit_prepare(m, name, path)?;
    if loaded {
        return Ok(u);
    }
    manager_dispatch_load_queue(m);
    Ok(unit_follow_merge(m, u))
}

/// Fails unless the unit is loaded completely and not masked.
pub fn manager_load_startable_unit_or_warn(
    m: &mut Manager,
    name: Option<&str>,
    path: Option<&str>,
    log_level: i32,
) -> Result<UnitIdx> {
    let u = manager_load_unit(m, name, path).map_err(|e| {
        let (what, which) = match (name, path) {
            (Some(name), _) => ("unit", name),
            (None, path) => ("unit file", path.unwrap_or_default()),
        };
        log_full_errno_field!(log_level, e, "Failed to load {what} {which}: {e}");
        e.errno()
    })?;
    bus_unit_validate_load_state(m, u).map_err(|e| log_full_errno_field!(log_level, e, "{e}"))?;
    Ok(u)
}

/// The last component of the path can also be an invocation ID.
pub fn manager_load_unit_from_dbus_path(m: &mut Manager, path: &str) -> BusResult<UnitIdx> {
    let n = unit_name_from_dbus_path(path)?;

    if let Ok(invocation_id) = sd_id128_from_string(&n) {
        return m
            .units_by_invocation_id
            .get(&invocation_id)
            .copied()
            .ok_or_else(|| {
                Error::new(
                    BUS_ERROR_NO_UNIT_FOR_INVOCATION_ID,
                    format!("No unit with the specified invocation ID {invocation_id} known."),
                )
            });
    }
    if !unit_name_is_valid(&n, UnitNameFlags::PLAIN | UnitNameFlags::INSTANCE) {
        return Err(Error::new(
            SD_BUS_ERROR_INVALID_ARGS,
            format!(
                "Unit name {} is neither a valid invocation ID nor unit name.",
                cescape(&n)
            ),
        ));
    }
    manager_load_unit(m, Some(&n), None)
}

/// Puts a descriptor from outside into the store of a service. The unit is
/// loaded right away; if there is no unit file it keeps the descriptor anyway,
/// until it is stopped or the file appears. Consumes the descriptor in any case.
pub fn manager_dispatch_external_fd_to_unit(
    m: &mut Manager,
    unit_id: &str,
    fdname: &str,
    index: u64,
    fd: OwnedFd,
    log_context: &str,
) -> Result {
    let u = manager_load_unit(m, Some(unit_id), None).map_err(|e| {
        log_warning_errno!(
            e.errno(),
            "{log_context}: failed to load unit '{unit_id}', closing fd '{fdname}'"
        )
    })?;
    let Some(attach) = unit_vtable(m, u).attach_external_fd_to_fdstore else {
        log_warning!(
            "{log_context}: unit '{unit_id}' does not support fd restoration, closing fd '{fdname}'."
        );
        return Err(Errno::EINVAL);
    };
    attach(m, u, fd, fdname, index).map_err(|e| {
        log_unit_warning_errno!(
            m,
            u,
            e,
            "{log_context}: failed to attach fd '{fdname}' to fd store"
        )
    })
}

pub fn manager_unwatch_pidref(m: &mut Manager, pid: &PidRef) {
    while let Some(u) = manager_get_unit_by_pidref_watching(m, pid) {
        unit_unwatch_pidref(m, u, pid);
    }
}

pub fn manager_reset_failed(m: &mut Manager) {
    for u in m.all_units() {
        unit_reset_failed(m, u);
    }
    m.transactions_with_cycle.clear();
}

/// Whether the unit is not running, or not for much longer.
pub fn manager_unit_inactive_or_pending(m: &Manager, name: &str) -> bool {
    m.unit(name).is_none_or(|u| unit_inactive_or_pending(m, u))
}

pub fn manager_get_units_needing_mounts_for<'a>(
    m: &'a Manager,
    path: &str,
    t: UnitMountDependencyType,
) -> Option<&'a IndexSet<UnitIdx>> {
    // The root directory is stored as the empty prefix.
    let path = if path_equal(path, "/") { "" } else { path };
    m.units_needing_mounts_for[t as usize].get(path)
}
