//! Dependencies between units, and on paths and devices.

use indexmap::map::Entry;
use sd_basic::log::LOG_NOTICE;
use sd_basic::path_util::{
    is_device_path, path_is_absolute, path_is_normalized, path_join, path_prefixes_more,
    path_simplify, path_startswith,
};
use sd_basic::special::{
    SPECIAL_JOURNALD_SOCKET, SPECIAL_REMOUNT_FS_SERVICE, SPECIAL_TMPFILES_SETUP_SERVICE,
    SPECIAL_UDEVD_SERVICE,
};
use sd_basic::unit_def::ExecDirectoryType;
use sd_basic::unit_name::{
    UnitNameFlags, unit_name_build, unit_name_build_from_type, unit_name_from_path,
    unit_name_is_valid, unit_name_path_escape, unit_name_replace_instance, unit_name_to_prefix,
};

use super::*;
use crate::device::device_shall_be_bound_by;
use crate::execute::{ExecOutput, exec_context_with_rootfs};
use crate::manager::{ManagerTestRunFlags, manager_load_unit};
use crate::namespace::PrivateTmp;

pub(super) fn unit_should_warn_about_dependency(dependency: UnitDependency) -> bool {
    use UnitDependency as D;
    matches!(
        dependency,
        D::Conflicts
            | D::ConflictedBy
            | D::Before
            | D::After
            | D::OnSuccess
            | D::OnFailure
            | D::Triggers
            | D::TriggeredBy
    )
}

/// `unit_per_dependency_type_hashmap_update()`
pub(super) fn merge_dependency_info(
    deps: &mut IndexMap<UnitIdx, UnitDependencyInfo>,
    other: UnitIdx,
    info: UnitDependencyInfo,
) {
    let entry = deps.entry(other).or_default();
    entry.origin_mask |= info.origin_mask;
    entry.destination_mask |= info.destination_mask;
}

fn inverse_dependency(d: UnitDependency) -> UnitDependency {
    use UnitDependency as D;
    match d {
        D::Requires => D::RequiredBy,
        D::Requisite => D::RequisiteOf,
        D::Wants => D::WantedBy,
        D::BindsTo => D::BoundBy,
        D::PartOf => D::ConsistsOf,
        D::Upholds => D::UpheldBy,
        D::RequiredBy => D::Requires,
        D::RequisiteOf => D::Requisite,
        D::WantedBy => D::Wants,
        D::BoundBy => D::BindsTo,
        D::ConsistsOf => D::PartOf,
        D::UpheldBy => D::Upholds,
        D::Conflicts => D::ConflictedBy,
        D::ConflictedBy => D::Conflicts,
        D::Before => D::After,
        D::After => D::Before,
        D::OnSuccess => D::OnSuccessOf,
        D::OnSuccessOf => D::OnSuccess,
        D::OnFailure => D::OnFailureOf,
        D::OnFailureOf => D::OnFailure,
        D::Triggers => D::TriggeredBy,
        D::TriggeredBy => D::Triggers,
        D::PropagatesReloadTo => D::ReloadPropagatedFrom,
        D::ReloadPropagatedFrom => D::PropagatesReloadTo,
        D::PropagatesStopTo => D::StopPropagatedFrom,
        D::StopPropagatedFrom => D::PropagatesStopTo,
        D::JoinsNamespaceOf => D::JoinsNamespaceOf,
        D::References => D::ReferencedBy,
        D::ReferencedBy => D::References,
        D::InSlice => D::SliceOf,
        D::SliceOf => D::InSlice,
    }
}

/// Returns true if the mask was not there yet.
fn add_to_mask(
    m: &mut Manager,
    u: UnitIdx,
    d: UnitDependency,
    other: UnitIdx,
    select: fn(&mut UnitDependencyInfo) -> &mut UnitDependencyMask,
    mask: UnitDependencyMask,
) -> bool {
    let current = select(
        m[u].dependencies
            .entry(d)
            .or_default()
            .entry(other)
            .or_default(),
    );
    if current.contains(mask) {
        return false;
    }
    *current |= mask;
    m[u].dependency_generation += 1;
    true
}

/// Returns whether this changed something in `u`, and in `other`.
fn unit_add_dependency_impl(
    m: &mut Manager,
    u: UnitIdx,
    d: UnitDependency,
    other: UnitIdx,
    mask: UnitDependencyMask,
) -> (bool, bool) {
    debug_assert!(!mask.is_empty(), "a dependency has to come from somewhere");
    (
        add_to_mask(m, u, d, other, |i| &mut i.origin_mask, mask),
        add_to_mask(
            m,
            other,
            inverse_dependency(d),
            u,
            |i| &mut i.destination_mask,
            mask,
        ),
    )
}

/// Adds the dependency and its inverse. Returns true if it is new.
pub fn unit_add_dependency(
    m: &mut Manager,
    u: UnitIdx,
    d: UnitDependency,
    other: UnitIdx,
    add_reference: bool,
    mask: UnitDependencyMask,
) -> Result<bool> {
    let u = unit_follow_merge(m, u);
    let other = unit_follow_merge(m, other);
    let a = unit_dependency_to_atom(d);

    // Not an error, but there is no such thing.
    if u == other {
        if unit_should_warn_about_dependency(d) {
            log_unit_warning!(m, u, "Dependency {d}={} is dropped.", m[u].id);
        }
        return Ok(false);
    }

    if m.test_run_flags
        .contains(ManagerTestRunFlags::IGNORE_DEPENDENCIES)
    {
        return Ok(false);
    }

    let (t, other_t) = (m[u].unit_type(), m[other].unit_type());

    // The other way round is fine: the job of the device then has its running
    // timeout started at a specific time.
    if a.contains(UnitDependencyAtom::BEFORE) && other_t == UnitType::Device {
        log_unit_warning!(
            m,
            u,
            "Dependency Before={} ignored (.device units cannot be delayed)",
            m[other].id
        );
        return Ok(false);
    }
    if a.contains(UnitDependencyAtom::ON_FAILURE) && !unit_vtable(m, u).can_fail {
        log_unit_warning!(
            m,
            u,
            "Requested dependency OnFailure={} ignored ({t} units cannot fail).",
            m[other].id
        );
        return Ok(false);
    }

    if a.contains(UnitDependencyAtom::TRIGGERS) && !unit_vtable(m, u).can_trigger {
        log_unit_error!(
            m,
            u,
            "Requested dependency Triggers={} refused ({t} units cannot trigger other units).",
            m[other].id
        );
        return Err(Errno::EINVAL);
    }
    if a.contains(UnitDependencyAtom::TRIGGERED_BY) && !unit_vtable(m, other).can_trigger {
        log_unit_error!(
            m,
            u,
            "Requested dependency TriggeredBy={} refused ({other_t} units cannot trigger other units).",
            m[other].id
        );
        return Err(Errno::EINVAL);
    }

    if a.contains(UnitDependencyAtom::IN_SLICE) && other_t != UnitType::Slice {
        let id = &m[other].id;
        log_unit_error!(
            m,
            u,
            "Requested dependency Slice={id} refused ({id} is not a slice unit)."
        );
        return Err(Errno::EINVAL);
    }
    if a.contains(UnitDependencyAtom::SLICE_OF) && t != UnitType::Slice {
        log_unit_error!(
            m,
            u,
            "Requested dependency SliceOf={} refused ({} is not a slice unit).",
            m[other].id,
            m[u].id
        );
        return Err(Errno::EINVAL);
    }

    if a.contains(UnitDependencyAtom::IN_SLICE) && m[u].cgroup_context.is_none() {
        log_unit_error!(
            m,
            u,
            "Requested dependency Slice={} refused ({} is not a cgroup unit).",
            m[other].id,
            m[u].id
        );
        return Err(Errno::EINVAL);
    }
    if a.contains(UnitDependencyAtom::SLICE_OF) && m[other].cgroup_context.is_none() {
        let id = &m[other].id;
        log_unit_error!(
            m,
            u,
            "Requested dependency SliceOf={id} refused ({id} is not a cgroup unit)."
        );
        return Err(Errno::EINVAL);
    }

    let (mut from, mut to) = unit_add_dependency_impl(m, u, d, other, mask);
    if add_reference {
        let reference = unit_add_dependency_impl(m, u, UnitDependency::References, other, mask);
        from |= reference.0;
        to |= reference.1;
    }
    if from {
        unit_add_to_dbus_queue(m, u);
    }
    if to {
        unit_add_to_dbus_queue(m, other);
    }
    Ok(from || to)
}

pub fn unit_add_two_dependencies(
    m: &mut Manager,
    u: UnitIdx,
    d: UnitDependency,
    e: UnitDependency,
    other: UnitIdx,
    add_reference: bool,
    mask: UnitDependencyMask,
) -> Result<bool> {
    let r = unit_add_dependency(m, u, d, other, add_reference, mask)?;
    let s = unit_add_dependency(m, u, e, other, add_reference, mask)?;
    Ok(r || s)
}

/// A template in a dependency stands for its instance with our own instance
/// name or, if we have none, with our prefix.
fn resolve_template(u: &Unit, name: &str) -> Result<String> {
    if !unit_name_is_valid(name, UnitNameFlags::TEMPLATE) {
        return Ok(name.to_owned());
    }
    match &u.instance {
        Some(instance) => unit_name_replace_instance(name, instance),
        None => unit_name_replace_instance(name, &unit_name_to_prefix(&u.id)?),
    }
}

/// `None` if dependencies are not wanted at all.
fn load_dependency(m: &mut Manager, u: UnitIdx, name: &str) -> Result<Option<UnitIdx>> {
    let name = resolve_template(&m[u], name)?;
    if m.test_run_flags
        .contains(ManagerTestRunFlags::IGNORE_DEPENDENCIES)
    {
        return Ok(None);
    }
    Ok(Some(manager_load_unit(m, Some(&name), None)?))
}

pub fn unit_add_dependency_by_name(
    m: &mut Manager,
    u: UnitIdx,
    d: UnitDependency,
    name: &str,
    add_reference: bool,
    mask: UnitDependencyMask,
) -> Result<bool> {
    match load_dependency(m, u, name)? {
        Some(other) => unit_add_dependency(m, u, d, other, add_reference, mask),
        None => Ok(false),
    }
}

pub fn unit_add_two_dependencies_by_name(
    m: &mut Manager,
    u: UnitIdx,
    d: UnitDependency,
    e: UnitDependency,
    name: &str,
    add_reference: bool,
    mask: UnitDependencyMask,
) -> Result<bool> {
    match load_dependency(m, u, name)? {
        Some(other) => unit_add_two_dependencies(m, u, d, e, other, add_reference, mask),
        None => Ok(false),
    }
}

/// What the settings of the exec context need to be there.
///
/// # Panics
///
/// Without `unit_patch_contexts()` before, or a unit type that has no exec context.
pub fn unit_add_exec_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    use UnitDependencyMask as Mask;
    use UnitMountDependencyType::{Requires, Wants};

    let c = m[u].exec();
    let mut paths: Vec<(String, UnitMountDependencyType)> = Vec::new();
    if let Some(p) = &c.working_directory {
        paths.push((
            p.clone(),
            if c.working_directory_missing_ok {
                Wants
            } else {
                Requires
            },
        ));
    }
    for p in [&c.root_directory, &c.root_image, &c.root_mstack]
        .into_iter()
        .flatten()
    {
        paths.push((p.clone(), Wants));
    }
    for (directory, prefix) in c.directories.iter().zip(&m.prefix) {
        let Some(prefix) = prefix else { continue };
        paths.extend(
            directory
                .items
                .iter()
                .map(|i| (path_join(&[prefix, &i.path]), Requires)),
        );
    }
    for (path, t) in paths {
        unit_add_mounts_for(m, u, &path, Mask::FILE, t)?;
    }

    if !m.is_system() {
        return Ok(());
    }

    let c = m[u].exec();
    // /var/ may be on the root file system, so have that writable first.
    let needs_writable_var = [
        ExecDirectoryType::State,
        ExecDirectoryType::Cache,
        ExecDirectoryType::Logs,
    ]
    .into_iter()
    .any(|t| !c.directories[t as usize].items.is_empty());
    let private_tmp = c.private_tmp;
    #[expect(clippy::expect_used, reason = "C asserts this as well")]
    let private_var_tmp = c.private_var_tmp.expect("set by unit_patch_contexts()");
    let with_rootfs = exec_context_with_rootfs(c);
    // The image may need loop devices.
    let needs_udev = c.root_image.is_some() || c.root_mstack.is_some();
    let log_namespace = c.log_namespace.clone();
    let logs = [c.std_output, c.std_error].into_iter().any(|o| {
        matches!(
            o,
            ExecOutput::Journal
                | ExecOutput::JournalAndConsole
                | ExecOutput::Kmsg
                | ExecOutput::KmsgAndConsole
        )
    });

    if needs_writable_var {
        unit_add_dependency_by_name(
            m,
            u,
            UnitDependency::After,
            SPECIAL_REMOUNT_FS_SERVICE,
            true,
            Mask::FILE,
        )?;
    }

    if private_tmp == PrivateTmp::Connected {
        unit_add_mounts_for(m, u, "/tmp/", Mask::FILE, Wants)?;
    }
    if private_var_tmp == PrivateTmp::Connected {
        unit_add_mounts_for(m, u, "/var/tmp/", Mask::FILE, Wants)?;
    } else if private_var_tmp == PrivateTmp::Disconnected && !with_rootfs {
        // The mount point /var/tmp/ still has to exist.
        unit_add_mounts_for(m, u, "/var/", Mask::FILE, Wants)?;
    }
    if private_tmp == PrivateTmp::Connected || private_var_tmp == PrivateTmp::Connected {
        unit_add_dependency_by_name(
            m,
            u,
            UnitDependency::After,
            SPECIAL_TMPFILES_SETUP_SERVICE,
            true,
            Mask::FILE,
        )?;
    }

    if needs_udev {
        unit_add_dependency_by_name(
            m,
            u,
            UnitDependency::After,
            SPECIAL_UDEVD_SERVICE,
            true,
            Mask::FILE,
        )?;
    }

    if let Some(namespace) = log_namespace {
        for (template, t) in [
            ("systemd-journald", UnitType::Socket),
            ("systemd-journald-varlink", UnitType::Socket),
            ("systemd-journald-sync", UnitType::Service),
        ] {
            let unit = unit_name_build_from_type(template, Some(&namespace), t)?;
            unit_add_two_dependencies_by_name(
                m,
                u,
                UnitDependency::After,
                UnitDependency::Requires,
                &unit,
                true,
                Mask::FILE,
            )?;
        }
    } else if logs {
        unit_add_dependency_by_name(
            m,
            u,
            UnitDependency::After,
            SPECIAL_JOURNALD_SOCKET,
            true,
            Mask::FILE,
        )?;
    }
    Ok(())
}

pub fn unit_add_node_dependency(
    m: &mut Manager,
    u: UnitIdx,
    what: &str,
    d: UnitDependency,
    mask: UnitDependencyMask,
) -> Result {
    // There are no device units in containers, for example.
    if what.is_empty() || !is_device_path(what) || !unit_type_supported(UnitType::Device) {
        return Ok(());
    }

    let device = manager_load_unit(m, Some(&unit_name_from_path(what, ".device")?), None)?;
    let d = if !m.is_system() {
        UnitDependency::Wants
    } else if d == UnitDependency::Requires && device_shall_be_bound_by(m, device, u) {
        UnitDependency::BindsTo
    } else {
        d
    };
    unit_add_two_dependencies(m, u, UnitDependency::After, d, device, true, mask)?;
    Ok(())
}

pub fn unit_add_blockdev_dependency(
    m: &mut Manager,
    u: UnitIdx,
    what: &str,
    mask: UnitDependencyMask,
) -> Result {
    if path_startswith(what, "/dev/").is_none() || !unit_type_supported(UnitType::Device) {
        return Ok(());
    }
    let target = unit_name_build("blockdev", Some(&unit_name_path_escape(what)?), ".target")?;
    unit_add_dependency_by_name(m, u, UnitDependency::After, &target, true, mask)?;
    Ok(())
}

/// Whether *MountsFor= has this very path.
pub(super) fn has_mounts_for(u: &Unit, path: &str) -> bool {
    let path = path_simplify(path);
    u.mounts_for.iter().any(|paths| paths.contains_key(&path))
}

/// Registers the unit for the path and all its prefixes, so that a mount unit
/// that appears later finds out who depends on it.
pub fn unit_add_mounts_for(
    m: &mut Manager,
    u: UnitIdx,
    path: &str,
    mask: UnitDependencyMask,
    kind: UnitMountDependencyType,
) -> Result {
    if !path_is_absolute(path) {
        return Err(Errno::EINVAL);
    }
    // Normalized only afterwards, since "." is refused then.
    let path = path_simplify(path);
    if m[u].mounts_for[kind as usize].contains_key(&path) {
        return Ok(());
    }

    if !unit_type_supported(UnitType::Mount) {
        static LOGGED: std::sync::Once = std::sync::Once::new();
        let mut level = sd_basic::log::LOG_DEBUG;
        LOGGED.call_once(|| level = LOG_NOTICE);
        sd_basic::log_full!(
            level,
            "Mount unit not supported, skipping *MountsFor= dependencies."
        );
        return Ok(());
    }

    if !path_is_normalized(&path) {
        return Err(Errno::EPERM);
    }

    let prefixes = path_prefixes_more(&path);
    let Entry::Vacant(entry) = m[u].mounts_for[kind as usize].entry(path) else {
        return Ok(());
    };
    entry.insert(UnitDependencyInfo {
        origin_mask: mask,
        destination_mask: UnitDependencyMask::empty(),
    });
    for prefix in prefixes {
        m.units_needing_mounts_for[kind as usize]
            .entry(prefix)
            .or_default()
            .insert(u);
    }
    Ok(())
}

/// Orders the target after the unit, unless that contradicts another ordering.
pub fn unit_add_default_target_dependency(m: &mut Manager, u: UnitIdx, target: UnitIdx) -> Result {
    if m[target].unit_type() != UnitType::Target {
        return Ok(());
    }
    // The check for loops needs both to be loaded.
    if [u, target]
        .into_iter()
        .any(|x| m[x].load_state != UnitLoadState::Loaded || !m[x].default_dependencies)
    {
        return Ok(());
    }
    if m[target].has_dependency(UnitDependencyAtom::BEFORE, u) {
        return Ok(());
    }
    unit_add_dependency(
        m,
        target,
        UnitDependency::After,
        u,
        true,
        UnitDependencyMask::DEFAULT,
    )?;
    Ok(())
}

/// Drops what `mask` made the unit depend on, together with the inverses.
pub fn unit_remove_dependencies(m: &mut Manager, u: UnitIdx, mask: UnitDependencyMask) {
    if mask.is_empty() {
        return;
    }
    for d in m[u].dependencies.keys().copied().collect::<Vec<_>>() {
        for other in m[u].dependencies[&d].keys().copied().collect::<Vec<_>>() {
            let Some(deps) = m[u].dependencies.get_mut(&d) else {
                continue;
            };
            let Some(info) = deps
                .get_mut(&other)
                .filter(|i| i.origin_mask.intersects(mask))
            else {
                continue;
            };
            info.origin_mask -= mask;
            if info.origin_mask.is_empty() && info.destination_mask.is_empty() {
                deps.shift_remove(&other);
            }

            // Whatever points back to us because of the same settings.
            for other_deps in m[other].dependencies.values_mut() {
                let Some(info) = other_deps
                    .get_mut(&u)
                    .filter(|i| i.destination_mask.intersects(mask))
                else {
                    continue;
                };
                info.destination_mask -= mask;
                if info.origin_mask.is_empty() && info.destination_mask.is_empty() {
                    other_deps.shift_remove(&u);
                }
            }

            unit_add_to_gc_queue(m, other);
            unit_submit_to_stop_when_unneeded_queue(m, other);

            m[u].dependency_generation += 1;
            m[other].dependency_generation += 1;
        }
    }
}

/// Includes the dependencies of dependencies.
pub fn unit_get_transitive_dependency_set(
    m: &Manager,
    u: UnitIdx,
    atom: UnitDependencyAtom,
) -> IndexSet<UnitIdx> {
    let mut units: IndexSet<UnitIdx> = m.unit_dependencies(u, atom).into_iter().collect();
    let mut i = 0;
    while let Some(other) = units.get_index(i).copied() {
        units.extend(m.unit_dependencies(other, atom));
        i += 1;
    }
    units
}

pub fn unit_mount_dependency_type_to_dependency_type(t: UnitMountDependencyType) -> UnitDependency {
    match t {
        UnitMountDependencyType::Wants => UnitDependency::Wants,
        UnitMountDependencyType::Requires => UnitDependency::Requires,
    }
}
