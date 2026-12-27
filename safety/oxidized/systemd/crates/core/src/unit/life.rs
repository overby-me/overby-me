//! Creating, naming, merging and freeing units.

use sd_basic::path_util::{
    last_path_component, path_equal, path_equal_opt, path_extract_directory, path_prefixes_more,
};
use sd_basic::process_util::get_process_umask;
use sd_basic::unit_def::unit_dbus_path_from_name;
use sd_basic::unit_file::{
    unit_file_remove_from_name_map, unit_type_may_alias, unit_type_may_template,
};
use sd_basic::unit_name::{
    UnitNameFlags, unit_name_is_valid, unit_name_replace_instance, unit_name_to_instance,
    unit_name_to_type,
};

use super::*;
use crate::cgroup::{unit_add_family_to_cgroup_realize_queue, unit_release_cgroup};
use crate::dbus::bus_slot_unref;
use crate::dbus_unit::bus_unit_send_removed_signal;
use crate::execute::ExecKeyringMode;
use crate::job::{job_free, job_uninstall};
use crate::manager::{
    MANAGER_MAX_NAMES, StatusUnitFormat, manager_unref_console, manager_update_failed_units,
};

pub fn unit_new_for_name(m: &mut Manager, name: &str) -> Result<UnitIdx> {
    let t = unit_name_to_type(name).ok_or(Errno::EINVAL)?;
    let u = m.unit_arena.insert(Unit::new(
        (unit_type_vtable(t).new_kind)(),
        m.defaults.start_limit,
    ));
    if let Err(e) = unit_add_name(m, u, name) {
        m.unit_arena.remove(u);
        return Err(e);
    }
    Ok(u)
}

/// Copies the manager defaults into the contexts, before any setting is read.
fn unit_init(m: &mut Manager, u: UnitIdx) {
    let is_system = m.is_system();
    let (unit, defaults) = m.unit_and_defaults(u);
    let is_slice = unit.unit_type() == UnitType::Slice;

    if let Some(cc) = &mut unit.cgroup_context {
        cc.io_accounting = defaults.io_accounting;
        cc.memory_accounting = defaults.memory_accounting;
        cc.tasks_accounting = defaults.tasks_accounting;
        cc.ip_accounting = defaults.ip_accounting;
        if !is_slice {
            cc.tasks_max = defaults.tasks_max;
        }
        cc.memory_zswap_writeback = defaults.memory_zswap_writeback;
        cc.pressure = defaults.pressure;
    }

    if let Some(ec) = &mut unit.exec_context {
        if defaults.oom_score_adjust_set {
            ec.oom_score_adjust = defaults.oom_score_adjust;
            ec.oom_score_adjust_set = true;
        }
        ec.restrict_suid_sgid = defaults.restrict_suid_sgid;
        if is_system {
            ec.keyring_mode = ExecKeyringMode::Shared;
        } else {
            ec.keyring_mode = ExecKeyringMode::Inherit;
            // PAM or UMask= may have set another umask for the user manager,
            // which is to be the default of its units then.
            if let Ok(umask) = get_process_umask(0) {
                ec.umask = umask;
            }
        }
    }

    if let Some(init) = unit_vtable(m, u).init {
        init(m, u);
    }
}

pub fn unit_add_name(m: &mut Manager, u: UnitIdx, text: &str) -> Result {
    let name = if unit_name_is_valid(text, UnitNameFlags::TEMPLATE) {
        let Some(instance) = &m[u].instance else {
            log_unit_debug!(m, u, "Instance is not set when adding name '{text}'.");
            return Err(Errno::EINVAL);
        };
        unit_name_replace_instance(text, instance).map_err(|e| {
            log_unit_debug_errno!(m, u, e, "Failed to build instance name from '{text}'")
        })?
    } else {
        text.to_owned()
    };

    if m[u].has_name(&name) {
        return Ok(());
    }
    if m.units.contains_key(&name) {
        log_unit_debug!(m, u, "Unit already exist when adding name '{name}'.");
        return Err(Errno::EEXIST);
    }
    if !unit_name_is_valid(&name, UnitNameFlags::PLAIN | UnitNameFlags::INSTANCE) {
        log_unit_debug!(m, u, "Name '{name}' is invalid.");
        return Err(Errno::EINVAL);
    }
    let Some(t) = unit_name_to_type(&name) else {
        log_unit_debug!(m, u, "failed to derive unit type from name '{name}'.");
        return Err(Errno::EINVAL);
    };
    if t != m[u].unit_type() {
        log_unit_debug!(
            m,
            u,
            "Unit type is illegal: u->type({}) and t({}) for name '{name}'.",
            m[u].unit_type() as i32,
            t as i32
        );
        return Err(Errno::EINVAL);
    }
    let (_, instance) = unit_name_to_instance(&name).map_err(|e| {
        log_unit_debug_errno!(m, u, e, "Failed to extract instance from name '{name}'")
    })?;
    if instance.is_some() && !unit_type_may_template(t) {
        log_unit_debug!(m, u, "Templates are not allowed for name '{name}'.");
        return Err(Errno::EINVAL);
    }

    let is_new = m[u].id.is_empty();
    if !is_new && m[u].instance != instance {
        log_unit_debug!(
            m,
            u,
            "Cannot add name {name}, the instances don't match (\"{}\" != \"{}\").",
            instance.as_deref().unwrap_or("(null)"),
            m[u].instance.as_deref().unwrap_or("(null)")
        );
        return Err(Errno::EINVAL);
    }
    if !is_new && !unit_type_may_alias(t) {
        log_unit_debug!(
            m,
            u,
            "Cannot add name {name}, aliases are not allowed for {t} units."
        );
        return Err(Errno::EEXIST);
    }
    if m.units.len() >= MANAGER_MAX_NAMES {
        log_unit_warning!(m, u, "Cannot add name, manager has too many units.");
        return Err(Errno::E2BIG);
    }

    m.units.insert(name.clone(), u);
    if is_new {
        m[u].id = name;
        m[u].instance = instance;
        m.units_by_type[t as usize].insert(u);
        unit_init(m, u);
    } else {
        m[u].aliases.insert(name);
    }

    unit_add_to_dbus_queue(m, u);
    Ok(())
}

/// Makes one of the aliases the name that identifies the unit.
pub fn unit_choose_id(m: &mut Manager, u: UnitIdx, name: &str) -> Result {
    let name = resolve_instance(&m[u], name)?;
    if m[u].id == name {
        return Ok(());
    }
    if !m[u].aliases.shift_remove(&name) {
        return Err(Errno::ENOENT);
    }
    let old = std::mem::replace(&mut m[u].id, name);
    if !old.is_empty() {
        m[u].aliases.insert(old);
    }
    unit_add_to_dbus_queue(m, u);
    Ok(())
}

/// Puts the instance of the unit into a template name.
fn resolve_instance(u: &Unit, name: &str) -> Result<String> {
    if unit_name_is_valid(name, UnitNameFlags::TEMPLATE) {
        unit_name_replace_instance(name, u.instance.as_deref().ok_or(Errno::EINVAL)?)
    } else {
        Ok(name.to_owned())
    }
}

pub fn unit_set_description(m: &mut Manager, u: UnitIdx, description: &str) {
    let description = (!description.is_empty()).then(|| description.to_owned());
    if m[u].description != description {
        m[u].description = description;
        unit_add_to_dbus_queue(m, u);
    }
}

pub fn unit_description(m: &Manager, u: UnitIdx) -> &str {
    m[u].description.as_deref().unwrap_or(&m[u].id)
}

/// The unit as status messages name it, depending on `StatusUnitFormat`.
pub fn unit_status_string(m: &Manager, u: UnitIdx) -> String {
    match &m[u].description {
        Some(description)
            if m.status_unit_format == StatusUnitFormat::Combined && *description != m[u].id =>
        {
            format!("{} - {description}", m[u].id)
        }
        _ => unit_status_string_short(m, u).to_owned(),
    }
}

/// The same for where there is little space: never both name and description.
pub fn unit_status_string_short(m: &Manager, u: UnitIdx) -> &str {
    match &m[u].description {
        Some(description) if m.status_unit_format == StatusUnitFormat::Description => description,
        _ => &m[u].id,
    }
}

/// Drops all dependencies of the unit, in both directions.
fn unit_clear_dependencies(m: &mut Manager, u: UnitIdx) {
    while let Some((_, deps)) = m[u].dependencies.pop_first() {
        for other in deps.into_keys() {
            for other_deps in m[other].dependencies.values_mut() {
                other_deps.shift_remove(&u);
            }
            unit_add_to_gc_queue(m, other);
            m[other].dependency_generation += 1;
        }
    }
    m[u].dependency_generation += 1;
}

fn unit_remove_transient(m: &mut Manager, u: UnitIdx) {
    if !m[u].transient {
        return;
    }
    let dropin_directory = format!("{}.d", m[u].id);

    for path in m[u].dropin_paths.clone() {
        let Ok(dir) = path_extract_directory(&path) else {
            continue;
        };
        let Ok(config_dir) = path_extract_directory(&dir) else {
            continue;
        };
        // Others stay, for the next unit of this name.
        if !path_equal_opt(m.lookup_paths.transient.as_deref(), Some(&config_dir)) {
            continue;
        }
        if path_equal(last_path_component(&dir), &dropin_directory)
            && let Some(cache) = &mut m.unit_path_cache
        {
            cache.remove(&dir);
        }
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    if let Some(path) = m[u].fragment_path.clone() {
        let _ = std::fs::remove_file(&path);
        let _ = unit_file_remove_from_name_map(
            &m.lookup_paths,
            &mut m.unit_cache_timestamp_hash,
            &mut m.unit_id_map,
            &mut m.unit_name_map,
            &mut m.unit_path_cache,
            &path,
        );
    }
}

fn unit_free_mounts_for(m: &mut Manager, u: UnitIdx) {
    for t in UnitMountDependencyType::ALL {
        for path in std::mem::take(&mut m[u].mounts_for[*t as usize]).into_keys() {
            let needing = &mut m.units_needing_mounts_for[*t as usize];
            for prefix in path_prefixes_more(&path) {
                if let Some(units) = needing.get_mut(&prefix) {
                    units.shift_remove(&u);
                    if units.is_empty() {
                        needing.remove(&prefix);
                    }
                }
            }
        }
    }
}

pub fn unit_free(m: &mut Manager, u: UnitIdx) {
    if let Some(s) = m[u].auto_start_stop_event_source.take() {
        m.event.remove(s);
    }
    m[u].transient_file = None;

    if !m.is_reloading() {
        unit_remove_transient(m, u);
    }

    bus_unit_send_removed_signal(m, u);

    if let Some(done) = unit_vtable(m, u).done {
        done(m, u);
    }

    let mut slot = m[u].match_bus_slot.take();
    bus_slot_unref(m, &mut slot);
    m[u].bus_track = None;
    m[u].varlink_unit_change = None;
    m[u].deserialized_refs.clear();
    m[u].pending_freezer_invocation = None;

    unit_free_mounts_for(m, u);

    let names: Vec<String> = m[u].aliases.iter().chain([&m[u].id]).cloned().collect();
    for name in names {
        if m.units.get(&name) == Some(&u) {
            m.units.shift_remove(&name);
        }
    }

    let id = m[u].invocation_id;
    if m.units_by_invocation_id.get(&id) == Some(&u) {
        m.units_by_invocation_id.remove(&id);
    }

    for j in [m[u].job, m[u].nop_job].into_iter().flatten() {
        job_uninstall(m, j);
        job_free(m, j);
    }

    // The family may be able to do with fewer controllers without the unit,
    // which is found out only after it was taken out of the slice tree.
    let slice = m[u].slice_idx();
    unit_clear_dependencies(m, u);
    if let Some(slice) = slice {
        unit_add_family_to_cgroup_realize_queue(m, slice);
    }

    if m[u].on_console {
        manager_unref_console(m);
    }

    unit_release_cgroup(m, u, true);

    if !m.is_reloading() {
        unit_unlink_state_files(m, u);
    }

    unit_unref_uid_gid(m, u, false);

    manager_update_failed_units(m, u, false);
    m.startup_units.shift_remove(&u);

    unit_unwatch_all_pids(m, u);

    while let Some((source, field)) = m[u].refs_by_target.last().copied() {
        unit_ref_unset(m, source, field);
    }

    let t = m[u].unit_type();
    m.units_by_type[t as usize].shift_remove(&u);

    m.load_queue.remove(u);
    m.dbus_unit_queue.remove(u);
    m.cleanup_queue.remove(u);
    m.gc_unit_queue.remove(u);
    m.cgroup_realize_queue.remove(u);
    m.cgroup_empty_queue.remove(u);
    m.cgroup_oom_queue.remove(u);
    m.target_deps_queue.remove(u);
    m.stop_when_unneeded_queue.remove(u);
    m.start_when_upheld_queue.remove(u);
    m.stop_when_bound_queue.remove(u);
    m.release_resources_queue.remove(u);
    unit_remove_from_stop_notify_queue(m, u);

    m.unit_arena.remove(u);
}

fn unit_merge_names(m: &mut Manager, u: UnitIdx, other: UnitIdx) {
    let id = std::mem::take(&mut m[other].id);
    let aliases = std::mem::take(&mut m[other].aliases);
    for name in std::iter::once(id).chain(aliases) {
        m.units.insert(name.clone(), u);
        m[u].aliases.insert(name);
    }
}

fn unit_merge_dependencies(m: &mut Manager, u: UnitIdx, other: UnitIdx) {
    for dt in m[u].dependencies.keys().copied().collect::<Vec<_>>() {
        let Some(deps) = m[u].dependencies.get_mut(&dt) else {
            continue;
        };
        let removed = deps.shift_remove(&other).is_some();
        let is_empty = deps.is_empty();
        if removed && unit_should_warn_about_dependency(dt) {
            log_unit_warning!(
                m,
                u,
                "Dependency {dt}={} is dropped, as {} is merged into {}.",
                m[other].id,
                m[other].id,
                m[u].id
            );
        }
        if is_empty {
            m[u].dependencies.remove(&dt);
        }
    }

    while let Some((dt, other_deps)) = m[other].dependencies.pop_first() {
        for (back, di_back) in other_deps {
            if back == u {
                if unit_should_warn_about_dependency(dt) {
                    log_unit_warning!(
                        m,
                        u,
                        "Dependency {dt}={} in {} is dropped, as {} is merged into {}.",
                        m[u].id,
                        m[other].id,
                        m[other].id,
                        m[u].id
                    );
                }
                continue;
            }

            // Whatever pointed to `other` points to `u` from now on.
            for back_deps in m[back].dependencies.values_mut() {
                if let Some(di_move) = back_deps.shift_remove(&other) {
                    merge_dependency_info(back_deps, u, di_move);
                }
            }
            merge_dependency_info(m[u].dependencies.entry(dt).or_default(), back, di_back);
        }
    }

    m[u].dependency_generation += 1;
    m[other].dependency_generation += 1;
}

/// Makes `other` an alias of `u`: names, dependencies and references move.
pub fn unit_merge(m: &mut Manager, u: UnitIdx, other: UnitIdx) -> Result {
    let other = unit_follow_merge(m, other);
    if other == u {
        return Ok(());
    }
    if m[u].unit_type() != m[other].unit_type() {
        return Err(Errno::EINVAL);
    }
    if !unit_type_may_alias(m[u].unit_type())
        || !matches!(
            m[other].load_state,
            UnitLoadState::Stub | UnitLoadState::NotFound
        )
    {
        return Err(Errno::EEXIST);
    }
    if m[u].instance != m[other].instance {
        return Err(Errno::EINVAL);
    }
    if m[other].job.is_some()
        || m[other].nop_job.is_some()
        || !unit_active_state(m, other).is_inactive_or_failed()
    {
        return Err(Errno::EEXIST);
    }

    while let Some((source, field)) = m[other].refs_by_target.last().copied() {
        unit_ref_set(m, source, field, u);
    }

    // Before the names, or the messages could not name the unit anymore.
    unit_merge_dependencies(m, u, other);
    unit_merge_names(m, u, other);

    let saved_load_state = std::mem::replace(&mut m[other].load_state, UnitLoadState::Merged);
    m[other].merged_into = Some(u);

    if m[u].activation_details.is_none() {
        m[u].activation_details = m[other].activation_details.clone();
    }

    if saved_load_state != UnitLoadState::Stub
        && let Some(done) = unit_vtable(m, other).done
    {
        done(m, other);
    }

    unit_add_to_dbus_queue(m, u);
    unit_add_to_cleanup_queue(m, other);
    Ok(())
}

/// Adds the name to the unit, or merges the unit that has it already. For a
/// template the same is done with the instance of the unit.
pub fn unit_merge_by_name(m: &mut Manager, u: UnitIdx, name: &str) -> Result {
    let name = resolve_instance(&m[u], name)?;
    match m.unit(&name) {
        Some(other) => unit_merge(m, u, other),
        None => unit_add_name(m, u, &name),
    }
}

/// # Panics
///
/// If the unit is merged, but into nothing.
pub fn unit_follow_merge(m: &Manager, mut u: UnitIdx) -> UnitIdx {
    while m[u].load_state == UnitLoadState::Merged {
        #[expect(clippy::expect_used, reason = "C asserts this as well")]
        let into = m[u].merged_into.expect("merged into nothing");
        u = into;
    }
    u
}

pub fn unit_dbus_path(m: &Manager, u: UnitIdx) -> String {
    unit_dbus_path_from_name(&m[u].id)
}

pub fn unit_dbus_path_invocation_id(m: &Manager, u: UnitIdx) -> Option<String> {
    let id = m[u].invocation_id;
    (!id.is_null()).then(|| unit_dbus_path_from_name(&id.to_string()))
}

pub fn unit_slice_name(m: &Manager, u: UnitIdx) -> Option<&str> {
    m[u].slice_idx().map(|slice| m[slice].id.as_str())
}

fn ref_field(m: &mut Manager, source: UnitIdx, field: RefField) -> &mut Option<UnitIdx> {
    match field {
        RefField::SocketService => &mut m[source].socket_mut().service,
        RefField::ServiceAcceptSocket => &mut m[source].service_mut().accept_socket,
    }
}

/// Makes `field` of `source` refer to `target`, and keeps track of that.
pub fn unit_ref_set(m: &mut Manager, source: UnitIdx, field: RefField, target: UnitIdx) {
    unit_ref_unset(m, source, field);
    *ref_field(m, source, field) = Some(target);
    m[target].refs_by_target.push((source, field));
}

pub fn unit_ref_unset(m: &mut Manager, source: UnitIdx, field: RefField) {
    let Some(target) = ref_field(m, source, field).take() else {
        return;
    };
    // Nothing may keep the unit loaded now.
    unit_add_to_gc_queue(m, target);
    m[target].refs_by_target.retain(|r| *r != (source, field));
}
