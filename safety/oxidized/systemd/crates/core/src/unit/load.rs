//! Loading units and their files, and what is derived from the settings.

use sd_basic::capability_util::{
    CAP_MKNOD, CAP_SYS_MODULE, CAP_SYS_RAWIO, CAP_SYS_TIME, CAP_SYSLOG, CAP_WAKE_ALARM,
};
use sd_basic::cgroup_util::{CGroupMask, cg_mask_supported};
use sd_basic::errno::errno_of;
use sd_basic::install::{unit_file_get_state, unit_file_query_preset};
use sd_basic::log_debug_errno;
use sd_basic::mountpoint_util::path_below_api_vfs;
use sd_basic::path_util::{path_extract_filename_full, path_prefixes_more, path_startswith_set};
use sd_basic::siphash24::siphash24;
use sd_basic::special::{
    SPECIAL_APP_SLICE, SPECIAL_INIT_SCOPE, SPECIAL_ROOT_SLICE, SPECIAL_SYSTEM_SLICE,
};
use sd_basic::stat_util::null_or_empty;
use sd_basic::time::{now, timespec_load};
use sd_basic::unit_name::{
    unit_name_change_suffix, unit_name_escape, unit_name_from_path, unit_name_to_prefix,
};
use sd_basic::user_util::{ValidUserFlags, get_home_dir, valid_user_group_name};

use super::*;
use crate::cgroup::{
    CGroupDevicePermissions, CGroupDevicePolicy, ManagedOomMode, cgroup_context_add_device_allow,
    cgroup_context_has_device_policy, unit_cgroup_catchup, unit_has_startup_cgroup_constraints,
    unit_invalidate_cgroup_members_masks,
};
use crate::dbus_unit::bus_unit_track_add_name;
use crate::execute::{
    exec_context_with_rootfs, exec_directory_sort, exec_needs_mount_namespace,
    exec_needs_pid_namespace,
};
use crate::job::job_coldplug;
use crate::kill::KillMode;
use crate::load_dropin::{unit_find_dropin_paths, unit_load_dropin};
use crate::load_fragment::unit_load_fragment;
use crate::manager::{ManagerTestRunFlags, manager_load_unit, manager_load_unit_prepare};
use crate::namespace::{PrivatePIDs, PrivateTmp, PrivateUsers, ProtectHome, ProtectSystem};
use crate::varlink::manager_varlink_send_managed_oom_update;

fn stat_mtime(st: &nix::sys::stat::FileStat) -> Usec {
    timespec_load(&libc::timespec {
        tv_sec: st.st_mtime,
        tv_nsec: st.st_mtime_nsec,
    })
}

/// What most unit types do to load themselves, except for what is specific to
/// them. The unit can be an alias of another one afterwards.
pub fn unit_load_fragment_and_dropin(
    m: &mut Manager,
    u: UnitIdx,
    fragment_required: bool,
) -> Result {
    unit_load_fragment(m, u)?;
    match m[u].load_state {
        UnitLoadState::Masked => return Ok(()),
        UnitLoadState::Stub if fragment_required => return Err(Errno::ENOENT),
        UnitLoadState::Stub => m[u].load_state = UnitLoadState::Loaded,
        _ => {}
    }

    // Drop-ins for the new names may not have been read, so read all again.
    let u = unit_follow_merge(m, u);
    unit_load_dropin(m, u)?;

    if let Some(path) = &m[u].source_path {
        m[u].source_mtime = nix::sys::stat::stat(path.as_str()).map_or(0, |st| stat_mtime(&st));
    }
    Ok(())
}

fn unit_add_slice_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].cgroup_context.is_none() {
        return Ok(());
    }
    // The parent of a slice follows from its name, not from a setting.
    let mask = if m[u].unit_type() == UnitType::Slice {
        UnitDependencyMask::IMPLICIT
    } else {
        UnitDependencyMask::FILE
    };

    if let Some(slice) = m[u].slice_idx() {
        if !matches!(
            m[slice].freezer_state,
            FreezerState::Running | FreezerState::Thawing
        ) {
            m[u].freezer_state = FreezerState::FrozenByParent;
        }
        unit_add_two_dependencies(
            m,
            u,
            UnitDependency::After,
            UnitDependency::Requires,
            slice,
            true,
            mask,
        )?;
    } else if !m[u].has_name(SPECIAL_ROOT_SLICE) {
        unit_add_two_dependencies_by_name(
            m,
            u,
            UnitDependency::After,
            UnitDependency::Requires,
            SPECIAL_ROOT_SLICE,
            true,
            mask,
        )?;
    }
    Ok(())
}

fn unit_add_mount_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    for t in UnitMountDependencyType::ALL {
        let paths: Vec<_> = m[u].mounts_for[*t as usize]
            .iter()
            .map(|(p, i)| (p.clone(), i.origin_mask))
            .collect();
        for (path, mask) in paths {
            for prefix in path_prefixes_more(&path) {
                let name = match unit_name_from_path(&prefix, ".mount") {
                    // There cannot be a mount unit for such a path.
                    Err(Errno::EINVAL) => continue,
                    r => r?,
                };
                let Some(mount) = m.unit(&name) else {
                    // If there is one, it adds the dependencies once it is loaded.
                    let _ = manager_load_unit_prepare(m, Some(&name), None);
                    continue;
                };
                if mount == u || m[mount].load_state != UnitLoadState::Loaded {
                    continue;
                }
                unit_add_dependency(m, u, UnitDependency::After, mount, true, mask)?;
                if m[mount].fragment_path.is_some() {
                    let d = unit_mount_dependency_type_to_dependency_type(*t);
                    unit_add_dependency(m, u, d, mount, true, mask)?;
                }
            }
        }
    }
    Ok(())
}

fn unit_add_oomd_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    let Some(c) = &m[u].cgroup_context else {
        return Ok(());
    };
    let wants_oomd = c.moom_swap == ManagedOomMode::Kill
        || c.moom_mem_pressure == ManagedOomMode::Kill
        || !c.moom_rules.is_empty();
    if !m[u].default_dependencies || !wants_oomd {
        return Ok(());
    }

    let mask = cg_mask_supported()
        .map_err(|e| log_debug_errno!(e, "Failed to determine supported controllers"))?;
    if mask.contains(CGroupMask::MEMORY) {
        unit_add_two_dependencies_by_name(
            m,
            u,
            UnitDependency::After,
            UnitDependency::Wants,
            "systemd-oomd.service",
            true,
            UnitDependencyMask::FILE,
        )?;
    }
    Ok(())
}

/// With `isolate` there can only be one unit to start.
fn unit_validate_on_termination_job_modes(m: &Manager, u: UnitIdx) -> Result {
    for (atom, job_mode, name) in [
        (
            UnitDependencyAtom::ON_SUCCESS,
            m[u].on_success_job_mode,
            "OnSuccess",
        ),
        (
            UnitDependencyAtom::ON_FAILURE,
            m[u].on_failure_job_mode,
            "OnFailure",
        ),
    ] {
        let others: IndexSet<UnitIdx> = m.unit_dependencies(u, atom).into_iter().collect();
        if job_mode == JobMode::Isolate && others.len() > 1 {
            log_unit_error!(
                m,
                u,
                "More than one {name}= dependencies specified but {name}JobMode=isolate set. Refusing."
            );
            return Err(Errno::ENOEXEC);
        }
    }
    Ok(())
}

fn unit_load_internal(m: &mut Manager, u: UnitIdx) -> Result {
    // All settings of a transient unit have been written by now.
    if let Some(transient) = m[u].transient_file.take() {
        transient
            .file
            .into_inner()
            .map_err(|e| errno_of(e.error()))?;
        m[u].fragment_mtime = now(libc::CLOCK_REALTIME);
    }

    (unit_vtable(m, u).load)(m, u)?;
    debug_assert_ne!(
        m[u].load_state,
        UnitLoadState::Stub,
        "the type's load() left the load state alone"
    );

    if m[u].load_state == UnitLoadState::Loaded {
        unit_add_to_target_deps_queue(m, u);

        unit_add_slice_dependencies(m, u)?;
        unit_add_mount_dependencies(m, u)?;
        unit_add_oomd_dependencies(m, u)?;
        if unit_has_startup_cgroup_constraints(&m[u]) {
            m.startup_units.insert(u);
        }
        unit_validate_on_termination_job_modes(m, u)?;

        if m[u].job_running_timeout != USEC_INFINITY && m[u].job_running_timeout > m[u].job_timeout
        {
            log_unit_warning!(
                m,
                u,
                "JobRunningTimeoutSec= is greater than JobTimeoutSec=, it has no effect."
            );
        }
        unit_invalidate_cgroup_members_masks(m, u);
    }
    debug_assert_eq!(
        m[u].load_state == UnitLoadState::Merged,
        m[u].merged_into.is_some(),
        "load state and merged_into contradict each other"
    );
    Ok(())
}

pub fn unit_load(m: &mut Manager, u: UnitIdx) -> Result {
    m.load_queue.remove(u);
    if m[u].load_state != UnitLoadState::Stub {
        return Ok(());
    }

    if let Err(e) = unit_load_internal(m, u) {
        m[u].load_state = match (m[u].load_state, e) {
            (UnitLoadState::Stub, _) => UnitLoadState::NotFound,
            (_, Errno::ENOEXEC) => UnitLoadState::BadSetting,
            _ => UnitLoadState::Error,
        };
        m[u].load_error = Some(e);
        if m[u].load_state == UnitLoadState::NotFound {
            // Try again once the cache has been updated.
            m[u].fragment_not_found_timestamp_hash = m.unit_cache_timestamp_hash;
        }
        unit_add_to_dbus_queue(m, u);
        unit_add_to_gc_queue(m, u);
        return Err(log_unit_debug_errno!(
            m,
            u,
            e,
            "Failed to load configuration"
        ));
    }

    let merged = unit_follow_merge(m, u);
    unit_add_to_dbus_queue(m, merged);
    unit_add_to_gc_queue(m, u);
    let _ = manager_varlink_send_managed_oom_update(m, u);
    Ok(())
}

/// Loads the unit of the same name with another type.
pub fn unit_load_related_unit(m: &mut Manager, u: UnitIdx, suffix: &str) -> Result<UnitIdx> {
    let name = unit_name_change_suffix(&m[u].id, suffix)?;
    if m[u].has_name(&name) {
        return Err(Errno::EINVAL);
    }
    Ok(manager_load_unit(m, Some(&name), None)?)
}

/// Returns true if the slice was not set to this one before.
pub fn unit_set_slice(m: &mut Manager, u: UnitIdx, slice: UnitIdx) -> Result<bool> {
    if m[u].cgroup_context.is_none() {
        return Err(Errno::EOPNOTSUPP);
    }
    if m[u].unit_type() == UnitType::Slice {
        return Err(Errno::EINVAL);
    }
    if unit_active_state(m, u) != UnitActiveState::Inactive {
        return Err(Errno::EBUSY);
    }
    if m[slice].unit_type() != UnitType::Slice {
        return Err(Errno::EINVAL);
    }
    if m[u].has_name(SPECIAL_INIT_SCOPE) && !m[slice].has_name(SPECIAL_ROOT_SLICE) {
        return Err(Errno::EPERM);
    }

    if let Some(old) = m[u].slice_idx() {
        if old == slice {
            return Ok(false);
        }
        if m[u]
            .cgroup_runtime
            .as_ref()
            .is_some_and(|rt| rt.cgroup_path.is_some())
        {
            return Err(Errno::EBUSY);
        }
        unit_remove_dependencies(m, u, UnitDependencyMask::SLICE_PROPERTY);
    }

    unit_add_dependency(
        m,
        u,
        UnitDependency::InSlice,
        slice,
        true,
        UnitDependencyMask::SLICE_PROPERTY,
    )?;
    Ok(true)
}

pub fn unit_set_default_slice(m: &mut Manager, u: UnitIdx) -> Result {
    if m.test_run_flags
        .contains(ManagerTestRunFlags::IGNORE_DEPENDENCIES)
        || m[u].slice_idx().is_some()
    {
        return Ok(());
    }

    let slice_name = if m[u].instance.is_some() {
        // One slice per template. The prefix is escaped once more, since a
        // dash in it has a meaning in slice names.
        let escaped = unit_name_escape(&unit_name_to_prefix(&m[u].id)?);
        format!(
            "{}-{escaped}.slice",
            if m.is_system() { "system" } else { "app" }
        )
    } else if unit_is_extrinsic(m, u) {
        // Perpetual units, for example, and mounts in a user manager.
        SPECIAL_ROOT_SLICE.to_owned()
    } else if m.is_system() {
        SPECIAL_SYSTEM_SLICE.to_owned()
    } else {
        SPECIAL_APP_SLICE.to_owned()
    };

    let slice = manager_load_unit(m, Some(&slice_name), None)?;
    unit_set_slice(m, u, slice)?;
    Ok(())
}

/// The user name for DynamicUser= without User=.
fn user_from_unit_name(u: &Unit) -> Result<String> {
    const HASH_KEY: [u8; 16] = [
        0x58, 0x1a, 0xaf, 0xe6, 0x28, 0x58, 0x4e, 0x96, 0xb4, 0x4e, 0xf5, 0x3b, 0x8c, 0x92, 0x07,
        0xec,
    ];
    let name = unit_name_to_prefix(&u.id)?;
    Ok(if valid_user_group_name(&name, ValidUserFlags::empty()) {
        name
    } else {
        format!("_du{:016x}", siphash24(&name, &HASH_KEY))
    })
}

fn unit_verify_contexts(m: &Manager, u: UnitIdx) -> Result {
    let Some(ec) = m[u].exec_context.as_deref() else {
        return Ok(());
    };

    let problem = if m.is_user() && ec.dynamic_user {
        "DynamicUser= enabled for user unit, which is not supported."
    } else if ec.dynamic_user && ec.working_directory_home {
        "WorkingDirectory=~ is not allowed under DynamicUser=yes."
    } else if ec
        .working_directory
        .as_deref()
        .is_some_and(path_below_api_vfs)
        && exec_needs_mount_namespace(ec, None)
    {
        "WorkingDirectory= may not be below /proc/, /sys/ or /dev/ when using mount namespacing."
    } else if exec_needs_pid_namespace(ec, None) && unit_vtable(m, u).notify_pidref.is_none() {
        "PrivatePIDs= setting is only supported for service units."
    } else if (ec.user.is_some() || ec.dynamic_user || ec.group.is_some() || ec.pam_name.is_some())
        && ec.private_users == PrivateUsers::Managed
    {
        "PrivateUsers=managed may not be used in combination with User=/DynamicUser=/Group=/PAMName=."
    } else if ec.user_namespace_path.is_some() && ec.private_users != PrivateUsers::No {
        "PrivateUsers= may not be used with custom UserNamespacePath=."
    } else if ec.private_pids != PrivatePIDs::No && ec.pam_name.is_some() {
        "PAM is not supported under PrivatePIDs=."
    } else if ec.pam_name.is_some()
        && m[u]
            .kill_context
            .as_ref()
            .is_some_and(|k| !matches!(k.kill_mode, KillMode::ControlGroup | KillMode::Mixed))
    {
        "Unit has PAM enabled. Kill mode must be set to 'control-group' or 'mixed'."
    } else {
        return Ok(());
    };
    log_unit_error!(m, u, "{problem} Refusing.");
    Err(Errno::ENOEXEC)
}

/// Whether the unit runs after what is mounted at `path`, by itself.
fn waits_for_mount(m: &Manager, u: UnitIdx, path: &str, mount: &str) -> bool {
    deps::has_mounts_for(&m[u], path)
        || m.unit(mount)
            .is_some_and(|mount| m[u].has_dependency(UnitDependencyAtom::AFTER, mount))
}

/// `PrivateTmp=` for /var/tmp/. /var/ may be a partition of its own, on which
/// the directory must not be created before it is mounted.
fn unit_get_private_var_tmp(m: &Manager, u: UnitIdx) -> PrivateTmp {
    let c = m[u].exec();
    if c.private_tmp != PrivateTmp::Disconnected
        // This adds a dependency on /var/ in unit_add_exec_dependencies().
        || m[u].default_dependencies
        || exec_context_with_rootfs(c)
        || waits_for_mount(m, u, "/var/", "var.mount")
    {
        c.private_tmp
    } else {
        PrivateTmp::No
    }
}

/// `PrivateTmp=` for /tmp/, which may be a partition of its own as well. There
/// a new file system always works, since it replaces the whole directory.
fn unit_get_private_tmp(m: &Manager, u: UnitIdx) -> PrivateTmp {
    let c = m[u].exec();
    if c.private_tmp != PrivateTmp::Connected
        || m[u].default_dependencies
        || exec_context_with_rootfs(c)
        || m.unit("tmp.mount").is_none()
        || waits_for_mount(m, u, "/tmp/", "tmp.mount")
    {
        c.private_tmp
    } else {
        PrivateTmp::Disconnected
    }
}

fn unit_patch_exec_context(m: &mut Manager, u: UnitIdx) -> Result {
    let is_user = m.is_user();
    let (unit, defaults) = m.unit_and_defaults(u);
    let ec = unit.exec_mut();

    for (limit, default) in ec.rlimit.iter_mut().zip(&defaults.rlimit) {
        *limit = limit.or(*default);
    }

    if is_user && ec.working_directory.is_none() {
        ec.working_directory = Some(get_home_dir()?);
        if !ec.working_directory_home {
            // Nobody asked for it, so nobody is to miss it.
            ec.working_directory_missing_ok = true;
        }
    }

    let mut drop_caps = |caps: &[u32]| {
        caps.iter()
            .for_each(|cap| ec.capability_bounding_set &= !(1 << cap))
    };
    if ec.private_devices {
        drop_caps(&[CAP_MKNOD, CAP_SYS_RAWIO]);
    }
    if ec.protect_kernel_modules {
        drop_caps(&[CAP_SYS_MODULE]);
    }
    if ec.protect_kernel_logs {
        drop_caps(&[CAP_SYSLOG]);
    }
    if ec.protect_clock {
        drop_caps(&[CAP_SYS_TIME, CAP_WAKE_ALARM]);
    }

    if m[u].exec().dynamic_user {
        let user = match &m[u].exec().user {
            Some(user) => user.clone(),
            None => user_from_unit_name(&m[u])?,
        };
        let ec = m[u].exec_mut();
        ec.group.get_or_insert_with(|| user.clone());
        ec.user = Some(user);

        // The UID is used by others later, so nothing owned by it may be left
        // behind, neither files nor IPC objects.
        if ec.private_tmp == PrivateTmp::No {
            ec.private_tmp = PrivateTmp::Disconnected;
        }
        ec.remove_ipc = true;
        ec.protect_system = ProtectSystem::Strict;
        if ec.protect_home == ProtectHome::No {
            ec.protect_home = ProtectHome::ReadOnly;
        }
        ec.no_new_privileges = true;
        ec.restrict_suid_sgid = true;
    }

    // PrivateTmp=     /var/tmp/          /tmp/
    // no              no                 no
    // connected       connected          connected, disconnected
    // disconnected    disconnected, no   disconnected
    let private_var_tmp = unit_get_private_var_tmp(m, u);
    m[u].exec_mut().private_var_tmp = Some(private_var_tmp);
    let private_tmp = unit_get_private_tmp(m, u);
    let ec = m[u].exec_mut();
    ec.private_tmp = private_tmp;
    ec.directories.iter_mut().for_each(exec_directory_sort);
    Ok(())
}

/// Copies the rest of the manager defaults into the contexts, and makes the
/// settings consistent, after all of them were read.
pub fn unit_patch_contexts(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].exec_context.is_some() {
        unit_patch_exec_context(m, u)?;
    }

    let unit = &mut m[u];
    if let (Some(ec), Some(cc)) = (&unit.exec_context, &mut unit.cgroup_context) {
        if ec.private_devices && cc.device_policy == CGroupDevicePolicy::Auto {
            cc.device_policy = CGroupDevicePolicy::Closed;
        }
        // Any entry implies that all the rest is blocked.
        if cgroup_context_has_device_policy(cc) {
            let rw = CGroupDevicePermissions::READ | CGroupDevicePermissions::WRITE;
            let needs_images =
                ec.root_image.is_some() || !ec.mount_images.is_empty() || ec.root_mstack.is_some();
            let protect_clock = ec.protect_clock;
            if needs_images {
                for dev in ["/dev/loop-control", "/dev/mapper/control"] {
                    cgroup_context_add_device_allow(cc, dev, rw);
                }
                for dev in ["block-loop", "block-blkext", "block-device-mapper"] {
                    cgroup_context_add_device_allow(cc, dev, rw | CGroupDevicePermissions::MKNOD);
                }
                // /proc/devices only has the names of loaded modules.
                for name in [
                    "modprobe@loop.service",
                    "modprobe@dm_mod.service",
                    "modprobe@dm_verity.service",
                ] {
                    unit_add_two_dependencies_by_name(
                        m,
                        u,
                        UnitDependency::After,
                        UnitDependency::Wants,
                        name,
                        true,
                        UnitDependencyMask::FILE,
                    )?;
                }
            }
            if protect_clock {
                cgroup_context_add_device_allow(
                    m[u].cgroup_mut(),
                    "char-rtc",
                    CGroupDevicePermissions::READ,
                );
            }
        }
    }

    unit_verify_contexts(m, u)
}

/// Puts the deserialized state into effect. Returns the first error.
pub fn unit_coldplug(m: &mut Manager, u: UnitIdx) -> Result {
    if std::mem::replace(&mut m[u].coldplugged, true) {
        return Ok(());
    }

    let mut r = Ok(());
    for name in std::mem::take(&mut m[u].deserialized_refs) {
        r = r.and(bus_unit_track_add_name(m, u, &name));
    }
    if let Some(coldplug) = unit_vtable(m, u).coldplug {
        r = r.and(coldplug(m, u));
    }
    for j in [m[u].job, m[u].nop_job].into_iter().flatten() {
        r = r.and(job_coldplug(m, j));
    }
    r
}

pub fn unit_catchup(m: &mut Manager, u: UnitIdx) {
    if let Some(catchup) = unit_vtable(m, u).catchup {
        catchup(m, u);
    }
    unit_cgroup_catchup(m, u);
}

fn fragment_mtime_newer(path: &str, mtime: Usec, path_masked: bool) -> bool {
    // Generated from there, so somebody watches it already.
    if path_startswith_set(path, &["/proc", "/sys"]).is_some() {
        return false;
    }
    match nix::sys::stat::stat(path) {
        Err(_) => true,
        Ok(st) if path_masked => !null_or_empty(&st),
        Ok(st) => stat_mtime(&st) > mtime,
    }
}

/// Whether the files of the unit changed since they were read.
pub fn unit_need_daemon_reload(m: &mut Manager, u: UnitIdx) -> bool {
    if m.unit_file_state_outdated {
        return true;
    }

    let unit = &m[u];
    let is_newer = |path: &Option<String>, mtime, masked| {
        path.as_ref()
            .is_some_and(|path| fragment_mtime_newer(path, mtime, masked))
    };
    if is_newer(
        &unit.fragment_path,
        unit.fragment_mtime,
        unit.load_state == UnitLoadState::Masked,
    ) || is_newer(&unit.source_path, unit.source_mtime, false)
    {
        return true;
    }

    if unit.load_state != UnitLoadState::Loaded {
        return false;
    }
    let dropins = unit_find_dropin_paths(m, u, false).unwrap_or_default();
    let unit = &m[u];
    // Masked ones are not in the list.
    unit.dropin_paths != dropins
        || unit
            .dropin_paths
            .iter()
            .any(|path| fragment_mtime_newer(path, unit.dropin_mtime, false))
}

pub fn unit_get_unit_file_state(m: &mut Manager, u: UnitIdx) -> Option<UnitFileState> {
    if m[u].unit_file_state.is_none() && m[u].fragment_path.is_some() {
        m[u].unit_file_state = Some(if m[u].transient {
            UnitFileState::Transient
        } else {
            unit_file_get_state(m.runtime_scope, None, &m[u].id).unwrap_or(UnitFileState::Bad)
        });
    }
    m[u].unit_file_state
}

pub fn unit_get_unit_file_preset(m: &mut Manager, u: UnitIdx) -> Option<PresetAction> {
    // Transient and perpetual units cannot be enabled.
    if m[u].unit_file_preset.is_none() && !m[u].transient && !m[u].perpetual {
        let (name, is_directory) =
            path_extract_filename_full(m[u].fragment_path.as_deref()?).ok()?;
        if is_directory {
            return None;
        }
        m[u].unit_file_preset = unit_file_query_preset(m.runtime_scope, None, &name, None).ok();
    }
    m[u].unit_file_preset
}

/// Whether nothing was configured for the unit yet, so that it can become a
/// transient one. Drop-ins are fine, they apply to transient units as well.
pub fn unit_is_pristine(m: &Manager, u: UnitIdx) -> bool {
    let unit = &m[u];
    matches!(
        unit.load_state,
        UnitLoadState::NotFound | UnitLoadState::Loaded
    ) && unit.fragment_path.is_none()
        && unit.source_path.is_none()
        && unit.job.is_none()
        && unit.merged_into.is_none()
}
