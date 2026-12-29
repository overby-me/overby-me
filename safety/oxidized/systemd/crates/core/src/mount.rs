//! `src/core/mount.c`

use std::collections::HashSet;
use std::fmt::Write;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::rc::Rc;

use bitflags::bitflags;
use indexmap::IndexSet;
use sd_basic::chase::{ChaseFlags, chase_and_open_parent};
use sd_basic::config::{MOUNT_PATH, UMOUNT_PATH};
use sd_basic::env_util::secure_getenv;
use sd_basic::errno::{errno_is_fs_write_refused, strerror};
use sd_basic::exit_status::{ExitClean, is_clean_exit};
use sd_basic::fdset::FdSet;
use sd_basic::fstab_util::{
    fstab_filter_options, fstab_filter_options_values, fstab_is_bind, fstab_is_extrinsic,
    fstab_test_option, fstab_test_yes_no_option,
};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::initrd_util::in_initrd;
use sd_basic::libmount_util::libmount_parse_with_utab;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_WARNING};
use sd_basic::mkdir::mkdir_p_label;
use sd_basic::mount_setup::{mount_point_ignore, mount_point_is_api};
use sd_basic::mount_util::make_mount_point_inode_from_mode;
use sd_basic::mountpoint_util::{fstype_is_network, mount_option_supported};
use sd_basic::parse_util::{parse_boolean, safe_atou};
use sd_basic::path_util::{
    is_device_path, is_path, path_equal, path_extract_directory, path_in_set, path_is_absolute,
    path_simplify, path_startswith,
};
use sd_basic::pidref::{PidRef, pidref_is_set, pidref_kill_and_sigcont};
use sd_basic::process_util::pidref_is_unwaited;
use sd_basic::sd_messages::SD_MESSAGE_MOUNT_POINT_PATH_NOT_SUITABLE;
use sd_basic::serialize::{
    deserialize_pidref, serialize_item, serialize_item_format, serialize_pidref,
};
use sd_basic::special::{
    SPECIAL_INITRD_FS_TARGET, SPECIAL_INITRD_ROOT_FS_TARGET, SPECIAL_INITRD_USR_FS_TARGET,
    SPECIAL_LOCAL_FS_PRE_TARGET, SPECIAL_LOCAL_FS_TARGET, SPECIAL_NETWORK_ONLINE_TARGET,
    SPECIAL_NETWORK_TARGET, SPECIAL_REMOTE_FS_PRE_TARGET, SPECIAL_REMOTE_FS_TARGET,
    SPECIAL_ROOT_MOUNT, SPECIAL_SWAP_TARGET, SPECIAL_UMOUNT_TARGET,
};
use sd_basic::stat_util::is_dir;
use sd_basic::string_util::{split_pair, strextend_with_separator, strna, strnull, yes_no};
use sd_basic::time::{
    DualTimestamp, USEC_INFINITY, USEC_PER_SEC, Usec, format_timespan, parse_sec, usec_add,
};
use sd_basic::unit_def::{
    ExecDirectoryType, MountState, UnitActiveState, UnitDependency, UnitLoadState, UnitType,
};
use sd_basic::unit_name::{unit_name_from_path, unit_name_to_path};
use sd_basic::utf8::utf8_escape_invalid;
use sd_basic::{
    Errno, Result, log_debug_errno, log_debug_errno_field, log_error_errno, log_struct,
    log_warning_errno, string_table,
};
use sd_event::SourceId;

use crate::cgroup::cgroup_context_dump;
use crate::dbus_mount::{bus_mount_commit_properties, bus_mount_set_property};
use crate::dbus_unit::bus_unit_send_pending_change_signal;
use crate::device::{DeviceFound, device_found_node};
use crate::exec_credential::mount_point_is_credentials;
use crate::execute::{
    ExecCleanMask, ExecCommand, ExecFlags, ExecInput, ExecOutput, ExecParameters, ExecStatus,
    exec_command_dump_list, exec_command_set, exec_context_dump,
    exec_context_get_clean_directories, exec_context_get_clean_mask, exec_runtime_destroy,
    exec_spawn, exec_status_exit, exec_status_handoff,
};
use crate::job::{JobIdx, JobResult, job_add_to_run_queue};
use crate::manager::{
    EVENT_PRIORITY_MOUNT_TABLE, Manager, manager_dispatch_load_queue,
    manager_get_units_needing_mounts_for, manager_trigger_run_queue,
};
pub use crate::mount_monitor::MountMonitor;
use crate::unit::{
    KillOperation, Ucred, UnitDependencyMask, UnitIdx, UnitKind, UnitMountDependencyType,
    UnitStatusMessageFormats, UnitVTable, unit_acquire_invocation_id, unit_add_blockdev_dependency,
    unit_add_dependency, unit_add_dependency_by_name, unit_add_exec_dependencies,
    unit_add_mounts_for, unit_add_node_dependency, unit_add_to_dbus_queue, unit_add_to_load_queue,
    unit_add_two_dependencies_by_name, unit_arm_timer, unit_destroy_runtime_data,
    unit_fork_and_watch_rm_rf, unit_kill_context, unit_load_fragment_and_dropin,
    unit_log_noncanonical_mount_path, unit_log_process_exit, unit_log_result,
    unit_mount_dependency_type_to_dependency_type, unit_new_for_name, unit_notify,
    unit_patch_contexts, unit_prepare_exec, unit_remove_dependencies, unit_set_default_slice,
    unit_set_description, unit_set_exec_params, unit_setup_exec_runtime, unit_test_start_limit,
    unit_unref_uid_gid, unit_unwatch_pidref_done, unit_warn_if_dir_nonempty,
    unit_warn_leftover_processes, unit_watch_pidref,
};

string_table! {
    pub enum MountExecCommand {
        Mount = "ExecMount",
        Unmount = "ExecUnmount",
        Remount = "ExecRemount",
    }
}

string_table! {
    pub enum MountResult {
        Success = "success",
        FailureResources = "resources",
        FailureTimeout = "timeout",
        FailureExitCode = "exit-code",
        FailureSignal = "signal",
        FailureCoreDump = "core-dump",
        FailureStartLimitHit = "start-limit-hit",
        FailureProtocol = "protocol",
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MountParameters {
    pub what: Option<String>,
    pub options: Option<String>,
    pub fstype: Option<String>,
}

bitflags! {
    /// What the last read of /proc/self/mountinfo said.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct MountProcFlags: u32 {
        const IS_MOUNTED = 1 << 0;
        const JUST_MOUNTED = 1 << 1;
        const JUST_CHANGED = 1 << 2;
    }
}

pub struct Mount {
    pub mount_where: Option<String>,

    pub parameters_proc_self_mountinfo: MountParameters,
    pub parameters_fragment: MountParameters,
    pub from_proc_self_mountinfo: bool,
    pub from_fragment: bool,

    pub proc_flags: MountProcFlags,

    pub sloppy_options: bool,
    pub lazy_unmount: bool,
    pub force_unmount: bool,
    pub read_write_only: bool,

    pub result: MountResult,
    pub reload_result: MountResult,
    pub clean_result: MountResult,

    pub directory_mode: u32,
    pub timeout_usec: Usec,

    pub exec_command: [ExecCommand; MountExecCommand::COUNT],

    pub state: MountState,
    pub deserialized_state: MountState,

    /// The command that is running.
    pub control_command: Option<MountExecCommand>,
    /// Survives `control_command` during deserialization.
    pub control_command_id: Option<MountExecCommand>,
    pub control_pid: PidRef,

    pub timer_event_source: Option<SourceId>,

    pub n_retry_umount: u32,
}

const RETRY_UMOUNT_MAX: u32 = 32;

impl Default for Mount {
    fn default() -> Self {
        Self {
            mount_where: None,
            parameters_proc_self_mountinfo: MountParameters::default(),
            parameters_fragment: MountParameters::default(),
            from_proc_self_mountinfo: false,
            from_fragment: false,
            proc_flags: MountProcFlags::empty(),
            sloppy_options: false,
            lazy_unmount: false,
            force_unmount: false,
            read_write_only: false,
            result: MountResult::Success,
            reload_result: MountResult::Success,
            clean_result: MountResult::Success,
            directory_mode: 0o755,
            timeout_usec: 0,
            exec_command: Default::default(),
            state: MountState::Dead,
            deserialized_state: MountState::Dead,
            control_command: None,
            control_command_id: None,
            control_pid: PidRef::NULL,
            timer_event_source: None,
            n_retry_umount: 0,
        }
    }
}

fn state_translation(state: MountState) -> UnitActiveState {
    match state {
        MountState::Dead => UnitActiveState::Inactive,
        MountState::Mounting | MountState::MountingDone => UnitActiveState::Activating,
        MountState::Mounted => UnitActiveState::Active,
        MountState::Remounting | MountState::RemountingSigterm | MountState::RemountingSigkill => {
            UnitActiveState::Reloading
        }
        MountState::Unmounting | MountState::UnmountingSigterm | MountState::UnmountingSigkill => {
            UnitActiveState::Deactivating
        }
        MountState::Failed => UnitActiveState::Failed,
        MountState::Cleaning => UnitActiveState::Maintenance,
    }
}

fn state_with_process(state: MountState) -> bool {
    !matches!(
        state,
        MountState::Dead | MountState::Mounted | MountState::Failed
    )
}

impl MountParameters {
    fn is_network(&self) -> bool {
        fstab_test_option(self.options.as_deref(), &["_netdev"])
            || self.fstype.as_deref().is_some_and(fstype_is_network)
    }

    fn is_loop(&self) -> bool {
        fstab_test_option(self.options.as_deref(), &["loop"])
    }

    fn is_bind(&self) -> bool {
        fstab_is_bind(self.options.as_deref(), self.fstype.as_deref())
    }
}

impl Mount {
    /// `get_mount_parameters_fragment()`
    fn fragment_parameters(&self) -> Option<&MountParameters> {
        self.from_fragment.then_some(&self.parameters_fragment)
    }

    /// `get_mount_parameters()`: what the kernel says takes precedence.
    fn parameters(&self) -> Option<&MountParameters> {
        if self.from_proc_self_mountinfo {
            Some(&self.parameters_proc_self_mountinfo)
        } else {
            self.fragment_parameters()
        }
    }

    fn is_nofail(&self) -> bool {
        self.from_fragment
            && fstab_test_yes_no_option(
                self.parameters_fragment.options.as_deref(),
                "nofail",
                "fail",
            )
    }

    fn path(&self) -> &str {
        self.mount_where.as_deref().unwrap_or_default()
    }

    /// `mount_is_bound_to_device()`: what x-systemd.device-bound= says, or
    /// `EIDRM` if it is not there. It selects BindsTo= instead of Requires=
    /// for the device.
    fn is_bound_to_device(&self) -> Result<bool> {
        let Some(p) = self.parameters() else {
            return Ok(false);
        };
        let found = fstab_filter_options(p.options.as_deref(), &["x-systemd.device-bound"])?;
        if found.name.is_none() {
            return Err(Errno::EIDRM);
        }
        match found.value() {
            None | Some("") => Ok(true),
            Some(value) => parse_boolean(value),
        }
    }

    /// `mount_propagate_stop()`: whether to stop with the device by means of
    /// StopPropagatedFrom=. Not if the user has decided either way, and only
    /// for units that somebody configured.
    fn propagates_stop(&self) -> bool {
        match self.is_bound_to_device() {
            Ok(_) => return false,
            Err(Errno::EIDRM) => {}
            Err(e) => {
                log_debug_errno!(e, "Failed to get x-systemd.device-bound= option, ignoring");
            }
        }
        self.from_fragment
    }
}

fn mount_init(m: &mut Manager, u: UnitIdx) {
    let (timeout, std_output, std_error) = (
        m.defaults.timeout_start_usec,
        m.defaults.std_output,
        m.defaults.std_error,
    );
    let unit = &mut m[u];
    unit.mount_mut().timeout_usec = timeout;
    let context = unit.exec_mut();
    context.std_output = std_output;
    context.std_error = std_error;
    // The kernel must not send us another autofs request because of the mount
    // that fulfills the last one, for which mount has to be in our process group.
    context.same_pgrp = true;
    unit.ignore_on_isolate = true;
}

fn mount_arm_timer(m: &mut Manager, u: UnitIdx, relative: bool, usec: Usec) -> Result {
    let source = m[u].mount().timer_event_source;
    let source = unit_arm_timer(
        m,
        source,
        relative,
        usec,
        Rc::new(move |m, _, _| mount_dispatch_timer(m, u)),
    )?;
    m[u].mount_mut().timer_event_source = source;
    Ok(())
}

fn mount_drop_timer(m: &mut Manager, u: UnitIdx) {
    let mut source = m[u].mount_mut().timer_event_source.take();
    m.event.drop_source(&mut source);
}

fn mount_unwatch_control_pid(m: &mut Manager, u: UnitIdx) {
    let pid = std::mem::replace(&mut m[u].mount_mut().control_pid, PidRef::NULL);
    unit_unwatch_pidref_done(m, u, &pid);
}

fn mount_done(m: &mut Manager, u: UnitIdx) {
    mount_unwatch_control_pid(m, u);
    mount_drop_timer(m, u);
}

fn mount_add_mount_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    let path = m[u].mount().path().to_owned();
    if !path_equal(&path, "/") {
        // Mount points further up.
        let parent = path_extract_directory(&path)?;
        unit_add_mounts_for(
            m,
            u,
            &parent,
            UnitDependencyMask::IMPLICIT,
            UnitMountDependencyType::Requires,
        )?;
    }

    // Mount points the source is on.
    let source = m[u]
        .mount()
        .fragment_parameters()
        .filter(|p| p.is_bind() || p.is_loop() || !p.is_network())
        .and_then(|p| p.what.clone())
        .filter(|what| path_is_absolute(what));
    if let Some(what) = source {
        unit_add_mounts_for(
            m,
            u,
            &what,
            UnitDependencyMask::FILE,
            UnitMountDependencyType::Requires,
        )?;
    }

    // Units that use the mount point or something below.
    for t in UnitMountDependencyType::ALL.iter().copied() {
        let others: Vec<UnitIdx> = manager_get_units_needing_mounts_for(m, &path, t)
            .into_iter()
            .flatten()
            .copied()
            .collect();
        for other in others {
            if m[other].load_state != UnitLoadState::Loaded || other == u {
                continue;
            }
            unit_add_dependency(
                m,
                other,
                UnitDependency::After,
                u,
                true,
                UnitDependencyMask::PATH,
            )?;
            if m[u].fragment_path.is_some() {
                let d = unit_mount_dependency_type_to_dependency_type(t);
                unit_add_dependency(m, other, d, u, true, UnitDependencyMask::PATH)?;
            }
        }
    }
    Ok(())
}

/// Dependencies are attributed to where the parameters are from, so that they
/// can be replaced when that changes.
fn parameters_mask(mount: &Mount) -> UnitDependencyMask {
    if mount.from_proc_self_mountinfo {
        UnitDependencyMask::MOUNTINFO
    } else {
        UnitDependencyMask::MOUNT_FILE
    }
}

fn mount_add_device_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    let mount = m[u].mount();
    let Some(p) = mount.parameters().filter(|p| !p.is_bind()) else {
        return Ok(());
    };
    let Some(what) = p.what.clone().filter(|what| is_device_path(what)) else {
        return Ok(());
    };
    // The kernel makes these up for the root file system, there is no such device.
    if path_in_set(&what, &["/dev/root", "/dev/nfs"]) || path_equal(mount.path(), "/") {
        return Ok(());
    }

    // By default there is no BindsTo=, since others may mount something from
    // another device while the state we know is outdated.
    let dependency = if mount.is_bound_to_device() == Ok(true) {
        UnitDependency::BindsTo
    } else {
        UnitDependency::Requires
    };
    let mask = parameters_mask(mount);
    let propagates_stop = mount.propagates_stop();

    unit_add_node_dependency(m, u, &what, dependency, mask)?;
    if propagates_stop {
        unit_add_node_dependency(m, u, &what, UnitDependency::StopPropagatedFrom, mask)?;
    }
    let _ = unit_add_blockdev_dependency(m, u, &what, mask);
    Ok(())
}

/// Whether the mount is none of our business, unless the user operates on it
/// through us. Everything is in a user manager.
fn mount_is_extrinsic(m: &Manager, u: UnitIdx) -> bool {
    let mount = m[u].mount();
    m.is_user()
        || mount
            .parameters()
            .is_some_and(|p| fstab_is_extrinsic(mount.path(), p.options.as_deref()))
}

fn mount_add_default_ordering_dependencies(
    m: &mut Manager,
    u: UnitIdx,
    mask: UnitDependencyMask,
) -> Result {
    let mount = m[u].mount();
    let Some(p) = mount.parameters() else {
        return Ok(());
    };
    let path = mount.path();

    let (after, before) = if let Some(e) = path_startswith(path, "/sysroot").filter(|_| in_initrd())
    {
        // Not a part of the initrd itself, hence not before local-fs.target. The
        // former is the point before which e.g. the resume from hibernation happens.
        (
            SPECIAL_LOCAL_FS_PRE_TARGET,
            if e.is_empty() {
                SPECIAL_INITRD_ROOT_FS_TARGET
            } else {
                SPECIAL_INITRD_FS_TARGET
            },
        )
    } else if in_initrd() && path_startswith(path, "/sysusr/usr").is_some() {
        (SPECIAL_LOCAL_FS_PRE_TARGET, SPECIAL_INITRD_USR_FS_TARGET)
    } else if p.is_network() {
        (SPECIAL_REMOTE_FS_PRE_TARGET, SPECIAL_REMOTE_FS_TARGET)
    } else {
        (SPECIAL_LOCAL_FS_PRE_TARGET, SPECIAL_LOCAL_FS_TARGET)
    };
    let (is_nofail, is_tmpfs) = (mount.is_nofail(), p.fstype.as_deref() == Some("tmpfs"));

    if !is_nofail {
        unit_add_dependency_by_name(m, u, UnitDependency::Before, before, true, mask)?;
    }
    unit_add_dependency_by_name(m, u, UnitDependency::After, after, true, mask)?;
    unit_add_two_dependencies_by_name(
        m,
        u,
        UnitDependency::Before,
        UnitDependency::Conflicts,
        SPECIAL_UMOUNT_TARGET,
        true,
        mask,
    )?;
    // What is in there has to go before swap space does.
    if is_tmpfs {
        unit_add_dependency_by_name(m, u, UnitDependency::After, SPECIAL_SWAP_TARGET, true, mask)?;
    }
    Ok(())
}

fn mount_add_default_network_dependencies(
    m: &mut Manager,
    u: UnitIdx,
    mask: UnitDependencyMask,
) -> Result {
    if !m[u]
        .mount()
        .parameters()
        .is_some_and(MountParameters::is_network)
    {
        return Ok(());
    }
    // For the shutdown, when the network is to go last.
    unit_add_dependency_by_name(
        m,
        u,
        UnitDependency::After,
        SPECIAL_NETWORK_TARGET,
        true,
        mask,
    )?;
    // For the start, when the network has to be up.
    unit_add_two_dependencies_by_name(
        m,
        u,
        UnitDependency::Wants,
        UnitDependency::After,
        SPECIAL_NETWORK_ONLINE_TARGET,
        true,
        mask,
    )?;
    Ok(())
}

fn mount_add_default_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    if !m[u].default_dependencies || mount_is_extrinsic(m, u) || m[u].mount().parameters().is_none()
    {
        return Ok(());
    }
    let mask = parameters_mask(m[u].mount());
    mount_add_default_ordering_dependencies(m, u, mask)?;
    mount_add_default_network_dependencies(m, u, mask)
}

fn mount_verify(m: &Manager, u: UnitIdx) -> Result {
    let unit = &m[u];
    let mount = unit.mount();
    debug_assert_eq!(
        unit.load_state,
        UnitLoadState::Loaded,
        "verification of a mount that is not loaded"
    );

    if !mount.from_fragment && !mount.from_proc_self_mountinfo && !unit.perpetual {
        return Err(Errno::ENOENT);
    }
    let path = mount.path();
    let e = unit_name_from_path(path, ".mount").map_err(|e| {
        log_unit_error_errno!(m, u, e, "Failed to generate unit name from mount path")
    })?;
    if !unit.has_name(&e) {
        log_unit_error!(m, u, "Where= setting doesn't match unit name. Refusing.");
        return Err(Errno::ENOEXEC);
    }
    if mount_point_is_api(path) || mount_point_ignore(path) {
        log_unit_error!(
            m,
            u,
            "Cannot create mount unit for API file system '{path}'. Refusing."
        );
        return Err(Errno::ENOEXEC);
    }
    if is_credentials_mount(m, path) {
        log_unit_error!(
            m,
            u,
            "Cannot create mount unit for credential mount '{path}'. Refusing."
        );
        return Err(Errno::ENOEXEC);
    }
    if mount
        .fragment_parameters()
        .is_some_and(|p| p.what.is_none())
        && !unit.perpetual
    {
        log_unit_error!(m, u, "What= setting is missing. Refusing.");
        return Err(Errno::ENOEXEC);
    }
    Ok(())
}

fn is_credentials_mount(m: &Manager, path: &str) -> bool {
    m.prefix[ExecDirectoryType::Runtime as usize]
        .as_deref()
        .is_some_and(|p| mount_point_is_credentials(p, path))
}

/// All dependencies that say when to mount, as opposed to those from the
/// execution environment. Replaces the ones from an earlier time, when the
/// kernel had something else to say.
fn mount_add_non_exec_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    unit_remove_dependencies(
        m,
        u,
        UnitDependencyMask::MOUNTINFO | UnitDependencyMask::MOUNT_FILE,
    );
    if m[u].mount().mount_where.is_none() {
        return Ok(());
    }
    mount_add_device_dependencies(m, u)?;
    mount_add_mount_dependencies(m, u)?;
    mount_add_default_dependencies(m, u)
}

/// May be called for a unit that is loaded, or even active, already.
fn mount_add_extras(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].fragment_path.is_some() {
        m[u].mount_mut().from_fragment = true;
    }
    let path = match m[u].mount().mount_where.clone() {
        Some(path) => path,
        None => unit_name_to_path(&m[u].id).inspect_err(|e| {
            if *e == Errno::ENAMETOOLONG {
                log_unit_full_errno_field!(
                    m,
                    u,
                    LOG_ERR,
                    *e,
                    "Failed to derive mount point path from unit name, because unit name is hashed. \
                     Set \"Where=\" in the unit file explicitly."
                );
            }
        })?,
    };
    m[u].mount_mut().mount_where = Some(path_simplify(&path));

    if m[u].description.is_none() {
        let description = mount_get_where_escaped(m[u].mount());
        unit_set_description(m, u, &description);
    }
    unit_patch_contexts(m, u)?;
    unit_add_exec_dependencies(m, u)?;
    unit_set_default_slice(m, u)?;
    mount_add_non_exec_dependencies(m, u)
}

fn mount_load_root_mount(m: &mut Manager, u: UnitIdx) {
    let unit = &mut m[u];
    if !unit.has_name(SPECIAL_ROOT_MOUNT) {
        return;
    }
    unit.perpetual = true;
    unit.default_dependencies = false;
    // The socket of the journal is on /, which would make a dependency loop.
    unit.exec_mut().std_output = ExecOutput::Null;
    unit.exec_mut().std_input = ExecInput::Null;
    unit.description
        .get_or_insert_with(|| "Root Mount".to_owned());
}

fn mount_load(m: &mut Manager, u: UnitIdx) -> Result {
    debug_assert_eq!(
        m[u].load_state,
        UnitLoadState::Stub,
        "the mount is loaded already"
    );
    mount_load_root_mount(m, u);

    let from_kernel = m[u].mount().from_proc_self_mountinfo || m[u].perpetual;
    let mut r = unit_load_fragment_and_dropin(m, u, !from_kernel);
    // What is mounted has to be tracked even if the unit file is bad. Some
    // settings, e.g. the slice, cannot be changed once the unit is active.
    if m[u].load_state == UnitLoadState::Loaded || from_kernel {
        let q = mount_add_extras(m, u);
        r = r.and(q);
    }
    r?;
    if m[u].load_state != UnitLoadState::Loaded {
        return Ok(());
    }
    mount_verify(m, u)
}

fn mount_set_state(m: &mut Manager, u: UnitIdx, state: MountState) {
    let old_state = m[u].mount().state;
    if old_state != state {
        bus_unit_send_pending_change_signal(m, u, false);
    }
    m[u].mount_mut().state = state;

    if !state_with_process(state) {
        mount_drop_timer(m, u);
        mount_unwatch_control_pid(m, u);
        let mount = m[u].mount_mut();
        mount.control_command = None;
        mount.control_command_id = None;
    }
    if old_state != state {
        log_unit_debug!(m, u, "Changed {old_state} -> {state}");
    }
    let reload_success = m[u].mount().reload_result == MountResult::Success;
    unit_notify(
        m,
        u,
        state_translation(old_state),
        state_translation(state),
        reload_success,
    );
}

fn mount_coldplug(m: &mut Manager, u: UnitIdx) -> Result {
    let mount = m[u].mount();
    debug_assert_eq!(
        mount.state,
        MountState::Dead,
        "coldplug of a mount that has a state already"
    );
    let state = mount.deserialized_state;
    if state == mount.state {
        return Ok(());
    }

    if pidref_is_set(&mount.control_pid)
        && pidref_is_unwaited(&mount.control_pid) == Ok(true)
        && state_with_process(state)
    {
        let timeout = usec_add(m[u].state_change_timestamp.monotonic, mount.timeout_usec);
        watch_control_pid(m, u, false)?;
        mount_arm_timer(m, u, false, timeout)?;
    }
    if !matches!(state, MountState::Dead | MountState::Failed) {
        let _ = unit_setup_exec_runtime(m, u);
    }
    mount_set_state(m, u, state);
    Ok(())
}

fn watch_control_pid(m: &mut Manager, u: UnitIdx, exclusive: bool) -> Result {
    let pid = std::mem::replace(&mut m[u].mount_mut().control_pid, PidRef::NULL);
    let r = unit_watch_pidref(m, u, &pid, exclusive);
    m[u].mount_mut().control_pid = pid;
    r
}

/// As [`mount_process_proc_self_mountinfo`], for the deserialized state.
fn mount_catchup(m: &mut Manager, u: UnitIdx) {
    let mount = m[u].mount();
    match (mount.from_proc_self_mountinfo, mount.state) {
        (true, MountState::Dead | MountState::Failed) => {
            debug_assert!(
                !pidref_is_set(&mount.control_pid),
                "an inactive mount has a control process"
            );
            let _ = unit_acquire_invocation_id(m, u);
            mount_cycle_clear(m, u);
            mount_enter_mounted(m, u, MountResult::Success);
        }
        (true, MountState::Mounting) => mount_set_state(m, u, MountState::MountingDone),
        (false, MountState::MountingDone) => mount_set_state(m, u, MountState::Mounting),
        (false, MountState::Mounted) => mount_enter_dead(m, u, MountResult::Success, false),
        _ => {}
    }
}

fn mount_dump(m: &mut Manager, u: UnitIdx, f: &mut String, prefix: &str) {
    let mount = m[u].mount();
    let p = mount.parameters();
    let field =
        |field: fn(&MountParameters) -> &Option<String>| strna(p.and_then(|p| field(p).as_deref()));
    let _ = write!(
        f,
        "{prefix}Mount State: {}\n\
         {prefix}Result: {}\n\
         {prefix}Clean Result: {}\n\
         {prefix}Where: {}\n\
         {prefix}What: {}\n\
         {prefix}File System Type: {}\n\
         {prefix}Options: {}\n\
         {prefix}From /proc/self/mountinfo: {}\n\
         {prefix}From fragment: {}\n\
         {prefix}Extrinsic: {}\n\
         {prefix}DirectoryMode: {:04o}\n\
         {prefix}SloppyOptions: {}\n\
         {prefix}LazyUnmount: {}\n\
         {prefix}ForceUnmount: {}\n\
         {prefix}ReadWriteOnly: {}\n\
         {prefix}TimeoutSec: {}\n",
        mount.state,
        mount.result,
        mount.clean_result,
        strnull(mount.mount_where.as_deref()),
        field(|p| &p.what),
        field(|p| &p.fstype),
        field(|p| &p.options),
        yes_no(mount.from_proc_self_mountinfo),
        yes_no(mount.from_fragment),
        yes_no(mount_is_extrinsic(m, u)),
        mount.directory_mode,
        yes_no(mount.sloppy_options),
        yes_no(mount.lazy_unmount),
        yes_no(mount.force_unmount),
        yes_no(mount.read_write_only),
        format_timespan(mount.timeout_usec, USEC_PER_SEC),
    );
    if pidref_is_set(&mount.control_pid) {
        let _ = writeln!(f, "{prefix}Control PID: {}", mount.control_pid.pid);
    }

    exec_context_dump(m[u].exec(), f, prefix);
    m[u].kill().dump(f, prefix);
    cgroup_context_dump(m, u, f, prefix);

    for (id, c) in MountExecCommand::ALL.iter().zip(&m[u].mount().exec_command) {
        if !c.argv.is_empty() {
            let _ = writeln!(f, "{prefix}{} {id}:", glyph(Glyph::ArrowRight));
            exec_command_dump_list(std::slice::from_ref(c), f, &format!("{prefix}\t"));
        }
    }
}

/// Runs one of the commands, which becomes the control process.
fn mount_spawn(m: &mut Manager, u: UnitIdx, id: MountExecCommand) -> Result {
    unit_prepare_exec(m, u)?;
    let timeout = m[u].mount().timeout_usec;
    mount_arm_timer(m, u, true, timeout)?;

    let mut flags =
        ExecFlags::APPLY_SANDBOXING | ExecFlags::APPLY_CHROOT | ExecFlags::APPLY_TTY_STDIN;
    flags.set(
        ExecFlags::SETUP_CREDENTIALS,
        id != MountExecCommand::Unmount,
    );
    let mut params = ExecParameters {
        flags,
        ..Default::default()
    };
    unit_set_exec_params(m, u, &mut params)?;
    // The label inherited from us is what is wanted then.
    params.fallback_smack_process_label = None;

    let mut command = m[u].mount().exec_command[id as usize].clone();
    let pid = exec_spawn(m, u, &mut command, &params)?;
    m[u].mount_mut().exec_command[id as usize].exec_status = command.exec_status;
    unit_watch_pidref(m, u, &pid, true)?;
    m[u].mount_mut().control_pid = pid;
    Ok(())
}

fn mount_enter_dead(m: &mut Manager, u: UnitIdx, f: MountResult, flush_result: bool) {
    let mount = m[u].mount_mut();
    if mount.result == MountResult::Success
        || f == MountResult::FailureStartLimitHit
        || flush_result
    {
        mount.result = f;
    }
    let result = mount.result;

    unit_log_result(m, u, result == MountResult::Success, result.as_str());
    let _ = unit_warn_leftover_processes(m, u, false);
    mount_set_state(
        m,
        u,
        if result == MountResult::Success {
            MountState::Dead
        } else {
            MountState::Failed
        },
    );

    let runtime = m[u].exec_runtime.take();
    exec_runtime_destroy(m, runtime);
    unit_destroy_runtime_data(m, u, true);
    unit_unref_uid_gid(m, u, true);

    // Back to what the unit file says.
    let _ = mount_add_non_exec_dependencies(m, u);
}

fn mount_enter_mounted(m: &mut Manager, u: UnitIdx, f: MountResult) {
    let mount = m[u].mount_mut();
    if mount.result == MountResult::Success {
        mount.result = f;
    }
    // Credentials are mounts as well, of which there would be one for each
    // mount otherwise. A remount gets new ones.
    unit_destroy_runtime_data(m, u, false);
    mount_set_state(m, u, MountState::Mounted);
}

/// Goes where the kernel says we are, after some operation. Only the dead
/// state reports the result.
fn mount_enter_dead_or_mounted(m: &mut Manager, u: UnitIdx, f: MountResult, flush_result: bool) {
    if m[u].mount().from_proc_self_mountinfo {
        mount_enter_mounted(m, u, f);
    } else {
        mount_enter_dead(m, u, f, flush_result);
    }
}

fn mount_enter_signal(m: &mut Manager, u: UnitIdx, state: MountState, f: MountResult) {
    let mount = m[u].mount_mut();
    if mount.result == MountResult::Success {
        mount.result = f;
    }
    let operation = match state {
        MountState::RemountingSigterm => KillOperation::Restart,
        MountState::UnmountingSigterm => KillOperation::Terminate,
        _ => KillOperation::Kill,
    };

    let mut try_kill = || {
        let is_waiting = unit_kill_context(m, u, operation)
            .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to kill processes"))?;
        if is_waiting {
            let timeout = m[u].mount().timeout_usec;
            mount_arm_timer(m, u, true, timeout)
                .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to install timer"))?;
        }
        Ok::<_, Errno>(is_waiting)
    };
    let is_waiting = try_kill();
    let send_sigkill = m[u].kill().send_sigkill;
    match (is_waiting, state) {
        (Err(_), _) => mount_enter_dead_or_mounted(m, u, MountResult::FailureResources, false),
        (Ok(true), _) => mount_set_state(m, u, state),
        (_, MountState::RemountingSigterm) if send_sigkill => {
            mount_enter_signal(m, u, MountState::RemountingSigkill, MountResult::Success);
        }
        (_, MountState::RemountingSigterm | MountState::RemountingSigkill) => {
            mount_enter_mounted(m, u, MountResult::Success);
        }
        (_, MountState::UnmountingSigterm) if send_sigkill => {
            mount_enter_signal(m, u, MountState::UnmountingSigkill, MountResult::Success);
        }
        _ => mount_enter_dead_or_mounted(m, u, MountResult::Success, false),
    }
}

fn mount_set_control_command(m: &mut Manager, u: UnitIdx, id: MountExecCommand) {
    let mount = m[u].mount_mut();
    mount.control_command_id = Some(id);
    mount.control_command = Some(id);
}

fn mount_set_umount_command(mount: &mut Mount) {
    let mut args = vec![mount.path().to_owned(), "-c".to_owned()];
    args.extend(mount.lazy_unmount.then(|| "-l".to_owned()));
    args.extend(mount.force_unmount.then(|| "-f".to_owned()));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    exec_command_set(
        &mut mount.exec_command[MountExecCommand::Unmount as usize],
        UMOUNT_PATH,
        &args,
    );
}

fn mount_enter_unmounting(m: &mut Manager, u: UnitIdx) {
    let mount = m[u].mount_mut();
    if !matches!(
        mount.state,
        MountState::Unmounting | MountState::UnmountingSigterm | MountState::UnmountingSigkill
    ) {
        mount.n_retry_umount = 0;
    }
    mount_unwatch_control_pid(m, u);
    mount_set_control_command(m, u, MountExecCommand::Unmount);
    mount_set_umount_command(m[u].mount_mut());

    if let Err(e) = mount_spawn(m, u, MountExecCommand::Unmount) {
        log_unit_warning_errno!(m, u, e, "Failed to spawn 'umount' task");
        mount_enter_dead_or_mounted(m, u, MountResult::FailureResources, false);
        return;
    }
    mount_set_state(m, u, MountState::Unmounting);
}

/// Replaces x-systemd.graceful-option= by the options in there that the file
/// system supports.
fn mount_apply_graceful_options(
    m: &Manager,
    u: UnitIdx,
    p: &MountParameters,
    opts: String,
) -> Result<String> {
    let graceful = fstab_filter_options_values(Some(&opts), &["x-systemd.graceful-option"])?;
    if graceful.name.is_none() {
        return Ok(opts);
    }
    let Some(fstype) = &p.fstype else {
        log_unit_warning!(
            m,
            u,
            "x-systemd.graceful-option= used but file system type not known, suppressing all graceful options."
        );
        return Ok(opts.clone());
    };

    let mut filtered = graceful.filtered;
    for o in &graceful.values {
        let (key, value) = match split_pair(o, "=") {
            // Not a pair.
            Err(Errno::EINVAL) => (o.as_str(), None),
            r => r.map(|(k, v)| (k, Some(v)))?,
        };
        match mount_option_supported(fstype, key, value) {
            Err(Errno::EAGAIN) => {
                log_unit_warning_errno_field!(
                    m,
                    u,
                    Errno::EAGAIN,
                    "x-systemd.graceful-option= used but not supported by file system {fstype}, suppressing all."
                );
                break;
            }
            Err(e) => {
                log_unit_warning_errno!(
                    m,
                    u,
                    e,
                    "x-systemd.graceful-option={o} specified, but cannot determine availability, suppressing"
                );
            }
            Ok(false) => log_unit_info!(
                m,
                u,
                "x-systemd.graceful-option={o} specified, but option is not available, suppressing."
            ),
            Ok(true) => {
                log_unit_debug!(
                    m,
                    u,
                    "x-systemd.graceful-option={o} specified and supported, appending to mount option string."
                );
                strextend_with_separator(&mut filtered, ",", o);
            }
        }
    }
    Ok(filtered)
}

fn mount_set_mount_command(
    m: &mut Manager,
    u: UnitIdx,
    id: MountExecCommand,
    p: &MountParameters,
) -> Result {
    // Those are for systemd-fstab-generator.
    let opts =
        fstab_filter_options(p.options.as_deref(), &["nofail", "fail", "noauto", "auto"])?.filtered;
    let mut opts = mount_apply_graceful_options(m, u, p, opts)?;
    if id == MountExecCommand::Remount {
        opts = if opts.is_empty() {
            "remount".to_owned()
        } else {
            format!("remount,{opts}")
        };
    }

    let mount = m[u].mount_mut();
    let path = mount.path().to_owned();
    // The list ends early if there is no source, as an argument list of C does.
    let mut args: Vec<&str> = match &p.what {
        Some(what) => vec![what, &path],
        None => vec![],
    };
    if mount.sloppy_options {
        args.push("-s");
    }
    if mount.read_write_only {
        args.push("-w");
    }
    if let Some(fstype) = &p.fstype {
        args.extend(["-t", fstype]);
    }
    if !opts.is_empty() {
        args.extend(["-o", &opts]);
    }
    exec_command_set(&mut mount.exec_command[id as usize], MOUNT_PATH, &args);
    Ok(())
}

/// Name and directory of the mount point. The latter is created if necessary.
fn mount_open_parent(m: &Manager, u: UnitIdx) -> Result<(String, OwnedFd)> {
    // With symlinks in the path, we would not recognize the mount in /proc/self/mountinfo.
    let path = m[u].mount().path();
    let flags = ChaseFlags::PROHIBIT_SYMLINKS | ChaseFlags::MKDIR_0755 | ChaseFlags::TRIGGER_AUTOFS;
    match chase_and_open_parent(path, None, flags) {
        Err(Errno::ELOOP) => Err(unit_log_noncanonical_mount_path(m, u, path)),
        r => r.map_err(|e| {
            log_unit_error_errno!(m, u, e, "Failed to resolve parent of mount point '{path}'")
        }),
    }
}

/// Creates what else is needed for the mount, as far as possible.
fn mount_prepare_directories(
    m: &Manager,
    u: UnitIdx,
    p: &MountParameters,
    name: &str,
    parent: BorrowedFd,
) {
    let mount = m[u].mount();
    let (path, mode) = (mount.path(), mount.directory_mode);

    let what = p.what.as_deref().unwrap_or_default();
    let mut source_is_dir = true;
    if p.is_bind() {
        match is_dir(what, true) {
            Ok(b) => source_is_dir = b,
            Err(Errno::ENOENT) => {}
            Err(e) => {
                log_unit_info_errno!(
                    m,
                    u,
                    e,
                    "Failed to determine type of bind mount source '{what}', ignoring"
                );
            }
        }
    }
    let source_mode = if source_is_dir {
        libc::S_IFDIR
    } else {
        libc::S_IFREG
    };
    match make_mount_point_inode_from_mode(parent, name, source_mode, mode) {
        Ok(_) | Err(Errno::EEXIST) => {}
        Err(e) => {
            log_unit_warning_errno!(m, u, e, "Failed to create mount point '{path}', ignoring");
        }
    }

    if p.fstype.as_deref() == Some("overlay") {
        match fstab_filter_options_values(p.options.as_deref(), &["upperdir", "workdir"]) {
            Err(e) => {
                log_unit_warning_errno!(
                    m,
                    u,
                    e,
                    "Failed to determine upper directory for OverlayFS, ignoring"
                );
            }
            Ok(dirs) => {
                for d in dirs.values {
                    match mkdir_p_label(&d, mode) {
                        Ok(()) | Err(Errno::EEXIST) => {}
                        Err(e) => {
                            log_unit_warning_errno!(
                                m,
                                u,
                                e,
                                "Failed to create overlay directory '{d}', ignoring"
                            );
                        }
                    }
                }
            }
        }
    }

    if source_is_dir {
        unit_warn_if_dir_nonempty(m, u, path);
    }

    if p.is_bind() {
        match mkdir_p_label(what, mode) {
            // Something that is not a directory can be bind mounted as well.
            Ok(()) | Err(Errno::EEXIST) => {}
            // As on read-only file systems and NFS.
            Err(e) => {
                let level = if errno_is_fs_write_refused(e) {
                    LOG_DEBUG
                } else {
                    LOG_WARNING
                };
                log_unit_full_errno!(
                    m,
                    u,
                    level,
                    e,
                    "Failed to make bind mount source '{what}', ignoring"
                );
            }
        }
    }
}

fn mount_enter_mounting(m: &mut Manager, u: UnitIdx) {
    if mount_try_mounting(m, u).is_err() {
        mount_enter_dead_or_mounted(m, u, MountResult::FailureResources, false);
    } else {
        mount_set_state(m, u, MountState::Mounting);
    }
}

fn mount_try_mounting(m: &mut Manager, u: UnitIdx) -> Result {
    let (name, parent) = mount_open_parent(m, u)?;
    let p = fragment_parameters_or_warn(m, u)?;
    mount_prepare_directories(m, u, &p, &name, parent.as_fd());

    mount_unwatch_control_pid(m, u);
    let _ = unit_warn_leftover_processes(m, u, true);

    mount_set_control_command(m, u, MountExecCommand::Mount);
    mount_set_mount_command(m, u, MountExecCommand::Mount, &p)
        .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to prepare mount command line"))?;
    mount_spawn(m, u, MountExecCommand::Mount)
        .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to spawn 'mount' task"))
}

fn fragment_parameters_or_warn(m: &Manager, u: UnitIdx) -> Result<MountParameters> {
    m[u].mount().fragment_parameters().cloned().ok_or_else(|| {
        log_unit_warning!(m, u, "No mount parameters to operate on.");
        Errno::ENOENT
    })
}

fn mount_set_reload_result(m: &mut Manager, u: UnitIdx, result: MountResult) {
    let mount = m[u].mount_mut();
    if mount.reload_result == MountResult::Success {
        mount.reload_result = result;
    }
}

fn mount_try_remounting(m: &mut Manager, u: UnitIdx) -> Result {
    let p = fragment_parameters_or_warn(m, u)?;
    mount_unwatch_control_pid(m, u);
    m[u].mount_mut().reload_result = MountResult::Success;

    mount_set_control_command(m, u, MountExecCommand::Remount);
    mount_set_mount_command(m, u, MountExecCommand::Remount, &p)
        .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to prepare remount command line"))?;
    mount_spawn(m, u, MountExecCommand::Remount)
        .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to spawn 'remount' task"))
}

fn mount_enter_remounting(m: &mut Manager, u: UnitIdx) {
    if mount_try_remounting(m, u).is_err() {
        mount_set_reload_result(m, u, MountResult::FailureResources);
        mount_enter_dead_or_mounted(m, u, MountResult::Success, false);
    } else {
        mount_set_state(m, u, MountState::Remounting);
    }
}

/// Forgets what belongs to the last time the unit was started.
fn mount_cycle_clear(m: &mut Manager, u: UnitIdx) {
    let mount = m[u].mount_mut();
    mount.result = MountResult::Success;
    mount.reload_result = MountResult::Success;
    for c in &mut mount.exec_command {
        c.exec_status = ExecStatus::default();
    }
    if let Some(runtime) = &mut m[u].cgroup_runtime {
        runtime.reset_accounting = true;
    }
}

fn mount_start(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    debug_assert!(
        matches!(m[u].mount().state, MountState::Dead | MountState::Failed),
        "start of a mount that is {}",
        m[u].mount().state
    );
    unit_acquire_invocation_id(m, u)?;
    mount_cycle_clear(m, u);
    mount_enter_mounting(m, u);
    Ok(true)
}

fn mount_stop(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    match m[u].mount().state {
        // Already on it.
        MountState::Unmounting | MountState::UnmountingSigterm | MountState::UnmountingSigkill => {
            Ok(false)
        }
        MountState::Mounting | MountState::MountingDone => {
            mount_enter_signal(m, u, MountState::UnmountingSigterm, MountResult::Success);
            Ok(false)
        }
        state @ (MountState::Remounting
        | MountState::RemountingSigterm
        | MountState::RemountingSigkill
        | MountState::Mounted) => {
            if matches!(
                state,
                MountState::Remounting | MountState::RemountingSigterm
            ) {
                let pid = &m[u].mount().control_pid;
                if let Err(e) = pidref_kill_and_sigcont(pid, libc::SIGKILL) {
                    log_unit_debug_errno!(
                        m,
                        u,
                        e,
                        "Failed to kill remount process {}, ignoring",
                        pid.pid
                    );
                }
            }
            mount_enter_unmounting(m, u);
            Ok(true)
        }
        MountState::Cleaning => {
            mount_enter_signal(m, u, MountState::UnmountingSigkill, MountResult::Success);
            Ok(false)
        }
        #[expect(
            clippy::unreachable,
            reason = "unit_stop() leaves inactive units alone, C has assert_not_reached() here"
        )]
        state @ (MountState::Dead | MountState::Failed) => {
            unreachable!("stop of a mount that is {state}")
        }
    }
}

fn mount_reload(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    debug_assert_eq!(
        m[u].mount().state,
        MountState::Mounted,
        "reload of what is not mounted"
    );
    mount_enter_remounting(m, u);
    Ok(true)
}

fn mount_can_reload(m: &mut Manager, u: UnitIdx) -> bool {
    m[u].mount().fragment_parameters().is_some()
}

fn mount_serialize(m: &mut Manager, u: UnitIdx, f: &mut String, fds: &mut FdSet) -> Result {
    let mount = m[u].mount();
    let _ = serialize_item(f, "state", mount.state.as_str());
    let _ = serialize_item(f, "result", mount.result.as_str());
    let _ = serialize_item(f, "reload-result", mount.reload_result.as_str());
    let _ = serialize_item_format(f, "n-retry-umount", mount.n_retry_umount);
    let _ = serialize_pidref(f, fds, "control-pid", &mount.control_pid);
    let _ = serialize_item(
        f,
        "control-command",
        mount.control_command_id.map(MountExecCommand::as_str),
    );
    Ok(())
}

fn mount_deserialize_item(
    m: &mut Manager,
    u: UnitIdx,
    key: &str,
    value: &str,
    fds: &mut FdSet,
) -> Result {
    let invalid = |e: Errno, what: &str| {
        log_unit_debug_errno_field!(m, u, e, "Failed to parse {what} value: {value}");
    };
    match key {
        "state" => match MountState::from_string(value) {
            Some(state) => m[u].mount_mut().deserialized_state = state,
            None => invalid(Errno::EINVAL, "state"),
        },
        "result" => match MountResult::from_string(value) {
            Some(MountResult::Success) => {}
            Some(f) => m[u].mount_mut().result = f,
            None => invalid(Errno::EINVAL, "result"),
        },
        "reload-result" => match MountResult::from_string(value) {
            Some(MountResult::Success) => {}
            Some(f) => m[u].mount_mut().reload_result = f,
            None => invalid(Errno::EINVAL, "reload result"),
        },
        "n-retry-umount" => match safe_atou(value) {
            Ok(n) => m[u].mount_mut().n_retry_umount = n,
            Err(e) => invalid(e, "n-retry-umount"),
        },
        "control-pid" => {
            if !pidref_is_set(&m[u].mount().control_pid)
                && let Ok(pid) = deserialize_pidref(fds, value)
            {
                m[u].mount_mut().control_pid = pid;
            }
        }
        "control-command" => match MountExecCommand::from_string(value) {
            Some(id) => mount_set_control_command(m, u, id),
            None => invalid(Errno::EINVAL, "exec-command"),
        },
        _ => log_unit_debug!(m, u, "Unknown serialization key: {key}"),
    }
    Ok(())
}

fn mount_may_gc(m: &mut Manager, u: UnitIdx) -> bool {
    !m[u].mount().from_proc_self_mountinfo
}

fn mount_sigchld_event(m: &mut Manager, u: UnitIdx, pid: i32, code: i32, status: i32) {
    if pid != m[u].mount().control_pid.pid {
        return;
    }

    // We have to know what the process did to the mount table before we deal
    // with its end, in particular to see whether an unmount has to be repeated.
    // The priorities of the events do not ensure that: waitid() may return a
    // process that died after the last time we polled.
    let _ = mount_process_proc_self_mountinfo(m);

    m[u].mount_mut().control_pid = PidRef::NULL;

    let mut f = if is_clean_exit(code, status, ExitClean::Command, None) {
        MountResult::Success
    } else {
        match code {
            libc::CLD_EXITED => MountResult::FailureExitCode,
            libc::CLD_KILLED => MountResult::FailureSignal,
            libc::CLD_DUMPED => MountResult::FailureCoreDump,
            #[expect(
                clippy::unreachable,
                reason = "SIGCHLD is for processes that ended, C has assert_not_reached() here"
            )]
            code => unreachable!("SIGCHLD with code {code}"),
        }
    };

    let state = m[u].mount().state;
    match state {
        MountState::Remounting | MountState::RemountingSigterm | MountState::RemountingSigkill => {
            mount_set_reload_result(m, u, f);
        }
        // May get another result below.
        MountState::Mounting | MountState::Unmounting => {}
        _ => {
            let mount = m[u].mount_mut();
            if mount.result == MountResult::Success {
                mount.result = f;
            }
        }
    }

    let command_id = m[u].mount().control_command_id;
    if let Some(command) = m[u].mount().control_command {
        let mut exec_status = m[u].mount().exec_command[command as usize].exec_status;
        exec_status_exit(&mut exec_status, Some(m[u].exec()), pid, code, status);
        m[u].mount_mut().exec_command[command as usize].exec_status = exec_status;
    }
    unit_log_process_exit(
        m,
        u,
        "Mount process",
        strna(command_id.map(MountExecCommand::as_str)),
        f == MountResult::Success,
        code,
        status,
    );
    let mount = m[u].mount_mut();
    mount.control_command = None;
    mount.control_command_id = None;
    let is_mounted = mount.from_proc_self_mountinfo;

    match state {
        MountState::Mounting => {
            if f == MountResult::Success {
                // Mount has its own idea of success, or somebody else was faster to unmount.
                log_unit_warning!(m, u, "Mount process finished, but there is no mount.");
                f = MountResult::FailureProtocol;
            }
            mount_enter_dead(m, u, f, false);
        }
        MountState::MountingDone => mount_enter_mounted(m, u, f),
        MountState::Remounting | MountState::RemountingSigterm | MountState::RemountingSigkill => {
            mount_enter_dead_or_mounted(m, u, MountResult::Success, false);
        }
        MountState::Unmounting if f == MountResult::Success && is_mounted => {
            // Most likely there was more than one mount on top of each other.
            let n = m[u].mount().n_retry_umount;
            if n < RETRY_UMOUNT_MAX {
                log_unit_debug!(m, u, "Mount still present, trying again.");
                m[u].mount_mut().n_retry_umount += 1;
                mount_enter_unmounting(m, u);
            } else {
                log_unit_warning!(
                    m,
                    u,
                    "Mount still present after {n} attempts to unmount, giving up."
                );
                mount_enter_mounted(m, u, MountResult::FailureProtocol);
            }
        }
        MountState::Unmounting if f == MountResult::FailureExitCode && !is_mounted => {
            log_unit_notice!(
                m,
                u,
                "Mount disappeared even though umount process failed, continuing."
            );
            mount_enter_dead(m, u, MountResult::Success, true);
        }
        // Of several attempts to unmount only the last one counts.
        MountState::Unmounting => mount_enter_dead_or_mounted(m, u, f, true),
        MountState::UnmountingSigterm | MountState::UnmountingSigkill => {
            mount_enter_dead_or_mounted(m, u, f, false);
        }
        MountState::Cleaning => {
            let mount = m[u].mount_mut();
            if mount.clean_result == MountResult::Success {
                mount.clean_result = f;
            }
            mount_enter_dead(m, u, MountResult::Success, false);
        }
        #[expect(
            clippy::unreachable,
            reason = "no command runs in these states, C has assert_not_reached() here"
        )]
        MountState::Dead | MountState::Mounted | MountState::Failed => {
            unreachable!("control process of a mount that is {state}")
        }
    }

    unit_add_to_dbus_queue(m, u);
}

fn mount_dispatch_timer(m: &mut Manager, u: UnitIdx) -> Result {
    let send_sigkill = m[u].kill().send_sigkill;
    match m[u].mount().state {
        MountState::Mounting | MountState::MountingDone => {
            log_unit_warning!(m, u, "Mounting timed out. Terminating.");
            mount_enter_signal(
                m,
                u,
                MountState::UnmountingSigterm,
                MountResult::FailureTimeout,
            );
        }
        MountState::Remounting => {
            log_unit_warning!(m, u, "Remounting timed out. Terminating remount process.");
            mount_set_reload_result(m, u, MountResult::FailureTimeout);
            mount_enter_signal(m, u, MountState::RemountingSigterm, MountResult::Success);
        }
        MountState::RemountingSigterm => {
            mount_set_reload_result(m, u, MountResult::FailureTimeout);
            if send_sigkill {
                log_unit_warning!(m, u, "Remounting timed out. Killing.");
                mount_enter_signal(m, u, MountState::RemountingSigkill, MountResult::Success);
            } else {
                log_unit_warning!(m, u, "Remounting timed out. Skipping SIGKILL. Ignoring.");
                mount_enter_dead_or_mounted(m, u, MountResult::Success, false);
            }
        }
        MountState::RemountingSigkill => {
            mount_set_reload_result(m, u, MountResult::FailureTimeout);
            log_unit_warning!(m, u, "Mount process still around after SIGKILL. Ignoring.");
            mount_enter_dead_or_mounted(m, u, MountResult::Success, false);
        }
        MountState::Unmounting => {
            log_unit_warning!(m, u, "Unmounting timed out. Terminating.");
            mount_enter_signal(
                m,
                u,
                MountState::UnmountingSigterm,
                MountResult::FailureTimeout,
            );
        }
        MountState::UnmountingSigterm => {
            if send_sigkill {
                log_unit_warning!(m, u, "Mount process timed out. Killing.");
                mount_enter_signal(
                    m,
                    u,
                    MountState::UnmountingSigkill,
                    MountResult::FailureTimeout,
                );
            } else {
                log_unit_warning!(m, u, "Mount process timed out. Skipping SIGKILL. Ignoring.");
                mount_enter_dead_or_mounted(m, u, MountResult::FailureTimeout, false);
            }
        }
        MountState::UnmountingSigkill => {
            log_unit_warning!(m, u, "Mount process still around after SIGKILL. Ignoring.");
            mount_enter_dead_or_mounted(m, u, MountResult::FailureTimeout, false);
        }
        MountState::Cleaning => {
            log_unit_warning!(m, u, "Cleaning timed out. killing.");
            let mount = m[u].mount_mut();
            if mount.clean_result == MountResult::Success {
                mount.clean_result = MountResult::FailureTimeout;
            }
            mount_enter_signal(m, u, MountState::UnmountingSigkill, MountResult::Success);
        }
        #[expect(
            clippy::unreachable,
            reason = "the timer is off in these states, C has assert_not_reached() here"
        )]
        state @ (MountState::Dead | MountState::Mounted | MountState::Failed) => {
            unreachable!("timeout of a mount that is {state}")
        }
    }
    Ok(())
}

/// Returns true if anything is different from before.
fn update_parameters_proc_self_mountinfo(mount: &mut Mount, new: MountParameters) -> bool {
    let changed = mount.parameters_proc_self_mountinfo != new;
    mount.parameters_proc_self_mountinfo = new;
    changed
}

fn mount_setup_new_unit(
    m: &mut Manager,
    name: &str,
    path: &str,
    parameters: MountParameters,
) -> Result<(UnitIdx, MountProcFlags)> {
    let u = unit_new_for_name(m, name)?;
    m[u].source_path = Some("/proc/self/mountinfo".to_owned());
    let mount = m[u].mount_mut();
    mount.mount_where = Some(path.to_owned());
    mount.parameters_proc_self_mountinfo = parameters;
    // Before the unit file is loaded, so that the dependencies are attributed to the kernel.
    mount.from_proc_self_mountinfo = true;
    unit_add_to_load_queue(m, u);
    Ok((
        u,
        MountProcFlags::IS_MOUNTED | MountProcFlags::JUST_MOUNTED | MountProcFlags::JUST_CHANGED,
    ))
}

fn mount_setup_existing_unit(
    m: &mut Manager,
    u: UnitIdx,
    path: &str,
    parameters: MountParameters,
) -> Result<MountProcFlags> {
    let mount = m[u].mount_mut();
    mount.mount_where.get_or_insert_with(|| path.to_owned());

    // The flags were reset before the file is read, so what is set already is
    // from another mount at the same place.
    let mut flags = mount.proc_flags | MountProcFlags::IS_MOUNTED;
    if update_parameters_proc_self_mountinfo(mount, parameters) {
        flags |= MountProcFlags::JUST_CHANGED;
    }
    // A unit that is waiting for its mount can know of it already after a
    // reload, when this comes together with the state from before.
    if !mount.from_proc_self_mountinfo || mount.state == MountState::Mounting {
        flags |= MountProcFlags::JUST_MOUNTED;
    }
    mount.from_proc_self_mountinfo = true;

    if m[u].load_state.is_error() {
        // A unit file is not necessary anymore.
        m[u].load_state = UnitLoadState::Stub;
        m[u].load_error = None;
        unit_add_to_load_queue(m, u);
        flags |= MountProcFlags::JUST_CHANGED;
    }
    if flags.contains(MountProcFlags::JUST_CHANGED) && m[u].load_state == UnitLoadState::Loaded {
        mount_add_non_exec_dependencies(m, u)?;
    }
    Ok(flags)
}

fn mount_setup_unit(m: &mut Manager, path: &str, parameters: MountParameters, set_flags: bool) {
    // Nothing depends on API file systems. Credentials belong to the service
    // they are for. The rest are automount units, and probably some swap file.
    if mount_point_is_api(path)
        || mount_point_ignore(path)
        || is_credentials_mount(m, path)
        || parameters.fstype.as_deref() == Some("autofs")
        || !is_path(path)
    {
        return;
    }

    let name = match unit_name_from_path(path, ".mount") {
        Ok(name) => name,
        Err(e) => {
            log_struct!(
                LOG_WARNING,
                ["MESSAGE_ID" => SD_MESSAGE_MOUNT_POINT_PATH_NOT_SUITABLE, "MOUNT_POINT" => path],
                "Failed to generate valid unit name from mount point path '{path}', ignoring mount point: {}",
                strerror(e)
            );
            return;
        }
    };
    let r = match m.unit(&name) {
        Some(u) => mount_setup_existing_unit(m, u, path, parameters).map(|flags| (u, flags)),
        // Not mounted by a unit but e.g. by the administrator with mount.
        None => mount_setup_new_unit(m, &name, path, parameters),
    };
    match r {
        Err(e) => {
            log_warning_errno!(e, "Failed to set up mount unit for '{path}'");
        }
        Ok((u, flags)) => {
            if flags.intersects(MountProcFlags::JUST_CHANGED | MountProcFlags::JUST_MOUNTED) {
                unit_add_to_dbus_queue(m, u);
            }
            if set_flags {
                m[u].mount_mut().proc_flags = flags;
            }
        }
    }
}

fn mount_load_proc_self_mountinfo(m: &mut Manager, set_flags: bool) -> Result {
    let table = libmount_parse_with_utab()
        .map_err(|e| log_error_errno!(e, "Failed to parse /proc/self/mountinfo"))?;
    let mut devices = HashSet::new();
    for fs in table {
        if devices.insert(path_simplify(&fs.source)) {
            device_found_node(m, &fs.source, DeviceFound::MOUNT, DeviceFound::MOUNT);
        }
        let parameters = MountParameters {
            options: Some(fs.options()),
            what: Some(fs.source),
            fstype: Some(fs.fstype),
        };
        mount_setup_unit(m, &fs.target, parameters, set_flags);
    }
    Ok(())
}

fn mount_shutdown(m: &mut Manager) {
    let mut source = m.mount_event_source.take();
    m.event.drop_source(&mut source);
    m.mount_monitor = None;
}

fn mount_handoff_timestamp(m: &mut Manager, u: UnitIdx, ucred: &Ucred, ts: &DualTimestamp) {
    let mount = m[u].mount_mut();
    if mount.control_pid.pid == ucred.pid
        && let Some(command) = mount.control_command
    {
        exec_status_handoff(
            &mut mount.exec_command[command as usize].exec_status,
            ucred.pid,
            ts,
        );
        unit_add_to_dbus_queue(m, u);
    }
}

fn mount_get_timeout(m: &Manager, u: UnitIdx) -> Result<Usec> {
    m[u].mount()
        .timer_event_source
        .map_or(Ok(USEC_INFINITY), |source| m.event.time(source))
}

/// The root directory is always there, and cannot go away.
fn mount_enumerate_perpetual(m: &mut Manager) {
    let u = match m.unit(SPECIAL_ROOT_MOUNT) {
        Some(u) => u,
        None => match unit_new_for_name(m, SPECIAL_ROOT_MOUNT) {
            Ok(u) => u,
            Err(e) => {
                log_error_errno!(
                    e,
                    "Failed to allocate the special {SPECIAL_ROOT_MOUNT} unit"
                );
                return;
            }
        },
    };
    m[u].perpetual = true;
    m[u].mount_mut().deserialized_state = MountState::Mounted;
    unit_add_to_load_queue(m, u);
    unit_add_to_dbus_queue(m, u);
}

fn mount_is_mounted(m: &Manager, u: UnitIdx) -> bool {
    m[u].perpetual || m[u].mount().proc_flags.contains(MountProcFlags::IS_MOUNTED)
}

/// Start jobs were not runnable as long as we did not look at the mount table.
fn mount_on_ratelimit_expire(m: &mut Manager) -> Result {
    let jobs: Vec<JobIdx> = m.jobs.values().copied().collect();
    for j in jobs {
        if m[m[j].unit].unit_type() == UnitType::Mount {
            job_add_to_run_queue(m, j);
        }
    }
    manager_trigger_run_queue(m);
    Ok(())
}

fn mount_setup_monitor(m: &mut Manager) -> Result {
    let monitor = MountMonitor::new()?;
    let fd = monitor.fd().as_raw_fd();
    m.mount_monitor = Some(monitor);

    let handler = Rc::new(|m: &mut Manager, _, _| mount_process_proc_self_mountinfo(m));
    let source = m
        .event
        .add_io(fd, libc::EPOLLIN as u32, handler)
        .map_err(|e| log_error_errno!(e, "Failed to watch mount file descriptor"))?;
    m.mount_event_source = Some(source);
    m.event
        .set_priority(source, EVENT_PRIORITY_MOUNT_TABLE)
        .map_err(|e| log_error_errno!(e, "Failed to adjust mount watch priority"))?;

    // The default can slow down the boot of busy systems.
    let mut interval = USEC_PER_SEC;
    if let Some(e) = secure_getenv("SYSTEMD_DEFAULT_MOUNT_RATE_LIMIT_INTERVAL_SEC") {
        match parse_sec(&e) {
            Ok(usec) => interval = usec,
            Err(r) => {
                log_debug_errno_field!(
                    r,
                    "Invalid value in $SYSTEMD_DEFAULT_MOUNT_RATE_LIMIT_INTERVAL_SEC, ignoring: {e}"
                );
            }
        }
    }
    let mut burst = 5;
    if let Some(e) = secure_getenv("SYSTEMD_DEFAULT_MOUNT_RATE_LIMIT_BURST") {
        match safe_atou(&e) {
            Ok(n) => burst = n,
            Err(r) => {
                log_debug_errno_field!(
                    r,
                    "Invalid value in $SYSTEMD_DEFAULT_MOUNT_RATE_LIMIT_BURST, ignoring: {e}"
                );
            }
        }
    }
    m.event
        .set_ratelimit(source, interval, burst)
        .and_then(|()| {
            m.event
                .set_ratelimit_expired(source, Rc::new(|m, _, _| mount_on_ratelimit_expire(m)))
        })
        .map_err(|e| log_error_errno!(e, "Failed to enable rate limit for mount events"))?;
    m.event.set_description(source, "mount-monitor-dispatch");
    Ok(())
}

fn mount_enumerate(m: &mut Manager) {
    let r = if m.mount_monitor.is_none() {
        mount_setup_monitor(m)
    } else {
        Ok(())
    };
    if r.and_then(|()| mount_load_proc_self_mountinfo(m, false))
        .is_err()
    {
        mount_shutdown(m);
    }
}

/// Takes all events off the monitor. False if none of them means a change of
/// the mount table.
fn drain_libmount(m: &mut Manager) -> Result<bool> {
    let Some(monitor) = &mut m.mount_monitor else {
        return Ok(false);
    };
    let mut rescan = false;
    while monitor
        .next_change()
        .map_err(|e| log_error_errno!(e, "Failed to drain libmount events"))?
    {
        rescan = true;
    }
    Ok(rescan)
}

fn mount_process_proc_self_mountinfo(m: &mut Manager) -> Result {
    if !drain_libmount(m)? {
        return Ok(());
    }
    if mount_load_proc_self_mountinfo(m, true).is_err() {
        for u in m.units_by_type[UnitType::Mount as usize].clone() {
            m[u].mount_mut().proc_flags = MountProcFlags::empty();
        }
        return Ok(());
    }
    manager_dispatch_load_queue(m);

    // Sources of mounts, to see which devices are not mounted anymore.
    let mut around = HashSet::new();
    let mut gone = IndexSet::new();

    // Newest first, as upstream's list.
    let units: Vec<UnitIdx> = m.units_by_type[UnitType::Mount as usize]
        .iter()
        .rev()
        .copied()
        .collect();
    for u in units {
        let is_mounted = mount_is_mounted(m, u);
        let mount = m[u].mount_mut();
        let state = mount.state;
        if !is_mounted {
            if mount.from_proc_self_mountinfo {
                gone.extend(
                    mount
                        .parameters_proc_self_mountinfo
                        .what
                        .as_deref()
                        .map(path_simplify),
                );
            }
            mount.from_proc_self_mountinfo = false;
            mount.parameters_proc_self_mountinfo = MountParameters::default();

            match state {
                // By somebody else, so that failures from before do not matter.
                MountState::Mounted => {
                    mount_cycle_clear(m, u);
                    mount_enter_dead(m, u, MountResult::Success, true);
                }
                // Some helpers, e.g. fuse.sshfs, mount first and unmount again
                // if there is an error. The end of the process will tell.
                MountState::MountingDone => mount_set_state(m, u, MountState::Mounting),
                _ => {}
            }
        } else if mount
            .proc_flags
            .intersects(MountProcFlags::JUST_MOUNTED | MountProcFlags::JUST_CHANGED)
        {
            match state {
                // By somebody else.
                MountState::Dead | MountState::Failed => {
                    let _ = unit_acquire_invocation_id(m, u);
                    mount_cycle_clear(m, u);
                    mount_enter_mounted(m, u, MountResult::Success);
                }
                MountState::Mounting => mount_set_state(m, u, MountState::MountingDone),
                // Not a change of the state, but somebody may be waiting, e.g. for a remount.
                _ => mount_set_state(m, u, state),
            }
        }

        let mount = m[u].mount();
        if mount_is_mounted(m, u) && mount.from_proc_self_mountinfo {
            around.extend(
                mount
                    .parameters_proc_self_mountinfo
                    .what
                    .as_deref()
                    .map(path_simplify),
            );
        }
        m[u].mount_mut().proc_flags = MountProcFlags::empty();
    }

    for what in gone.iter().filter(|what| !around.contains(*what)) {
        device_found_node(m, what, DeviceFound::empty(), DeviceFound::MOUNT);
    }
    Ok(())
}

fn mount_reset_failed(m: &mut Manager, u: UnitIdx) {
    if m[u].mount().state == MountState::Failed {
        mount_set_state(m, u, MountState::Dead);
    }
    let mount = m[u].mount_mut();
    mount.result = MountResult::Success;
    mount.reload_result = MountResult::Success;
    mount.clean_result = MountResult::Success;
}

fn mount_clean(m: &mut Manager, u: UnitIdx, mask: ExecCleanMask) -> Result {
    if m[u].mount().state != MountState::Dead {
        return Err(Errno::EBUSY);
    }
    let l = exec_context_get_clean_directories(m[u].exec(), &m.prefix, mask);
    if l.is_empty() {
        return Err(Errno::EUNATCH);
    }

    mount_unwatch_control_pid(m, u);
    let mount = m[u].mount_mut();
    mount.clean_result = MountResult::Success;
    mount.control_command = None;
    mount.control_command_id = None;

    let timeout = m[u].exec().timeout_clean_usec;
    let r = mount_arm_timer(m, u, true, timeout)
        .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to install timer"))
        .and_then(|()| {
            unit_fork_and_watch_rm_rf(m, u, l)
                .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to spawn cleaning task"))
        });
    match r {
        Ok(pid) => {
            m[u].mount_mut().control_pid = pid;
            mount_set_state(m, u, MountState::Cleaning);
            Ok(())
        }
        Err(e) => {
            m[u].mount_mut().clean_result = MountResult::FailureResources;
            mount_drop_timer(m, u);
            Err(e)
        }
    }
}

fn mount_can_clean(m: &mut Manager, u: UnitIdx) -> Result<ExecCleanMask> {
    Ok(exec_context_get_clean_mask(m[u].exec()))
}

fn mount_test_startable(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    // It is already being started.
    if matches!(
        m[u].mount().state,
        MountState::Mounting | MountState::MountingDone
    ) {
        return Ok(false);
    }
    unit_test_start_limit(m, u)
        .inspect_err(|_| mount_enter_dead(m, u, MountResult::FailureStartLimitHit, false))?;
    if m[u].mount().fragment_parameters().is_none() {
        return Err(Errno::ENOENT);
    }
    Ok(true)
}

fn mount_subsystem_ratelimited(m: &Manager) -> bool {
    m.mount_event_source
        .is_some_and(|source| m.event.is_ratelimited(source))
}

pub fn mount_get_where_escaped(mount: &Mount) -> String {
    utf8_escape_invalid(mount.path())
}

/// The first one that has the field.
fn effective_parameter(mount: &Mount, field: fn(&MountParameters) -> Option<&str>) -> Option<&str> {
    let from_kernel = mount
        .from_proc_self_mountinfo
        .then_some(&mount.parameters_proc_self_mountinfo);
    from_kernel
        .and_then(field)
        .or_else(|| mount.fragment_parameters().and_then(field))
}

pub fn mount_get_what_escaped(mount: &Mount) -> String {
    utf8_escape_invalid(effective_parameter(mount, |p| p.what.as_deref()).unwrap_or_default())
}

pub fn mount_get_options_escaped(mount: &Mount) -> String {
    utf8_escape_invalid(effective_parameter(mount, |p| p.options.as_deref()).unwrap_or_default())
}

pub fn mount_get_fstype(mount: &Mount) -> Option<&str> {
    effective_parameter(mount, |p| p.fstype.as_deref())
}

pub static MOUNT_VTABLE: UnitVTable = UnitVTable {
    private_section: Some("Mount"),
    can_transient: true,
    can_fail: true,
    exclude_from_switch_root_serialization: true,
    notify_plymouth: true,
    track_orphaned: true,
    init: Some(mount_init),
    done: Some(mount_done),
    coldplug: Some(mount_coldplug),
    catchup: Some(mount_catchup),
    dump: Some(mount_dump),
    start: Some(mount_start),
    stop: Some(mount_stop),
    reload: Some(mount_reload),
    can_reload: Some(mount_can_reload),
    clean: Some(mount_clean),
    can_clean: Some(mount_can_clean),
    serialize: Some(mount_serialize),
    deserialize_item: Some(mount_deserialize_item),
    may_gc: Some(mount_may_gc),
    is_extrinsic: Some(mount_is_extrinsic),
    sigchld_event: Some(mount_sigchld_event),
    reset_failed: Some(mount_reset_failed),
    notify_handoff_timestamp: Some(mount_handoff_timestamp),
    control_pid: Some(|m, u| Some(&m[u].mount().control_pid)),
    bus_set_property: Some(bus_mount_set_property),
    bus_commit_properties: Some(bus_mount_commit_properties),
    get_timeout: Some(mount_get_timeout),
    enumerate_perpetual: Some(mount_enumerate_perpetual),
    enumerate: Some(mount_enumerate),
    shutdown: Some(mount_shutdown),
    subsystem_ratelimited: Some(mount_subsystem_ratelimited),
    test_startable: Some(mount_test_startable),
    status_message_formats: UnitStatusMessageFormats {
        starting: Some("Mounting {}..."),
        stopping: Some("Unmounting {}..."),
        finished_start_job: &[
            (JobResult::Done, "Mounted {}."),
            (JobResult::Failed, "Failed to mount {}."),
            (JobResult::Timeout, "Timed out mounting {}."),
        ],
        finished_stop_job: &[
            (JobResult::Done, "Unmounted {}."),
            (JobResult::Failed, "Failed unmounting {}."),
            (JobResult::Timeout, "Timed out unmounting {}."),
        ],
        ..UnitStatusMessageFormats::DEFAULT
    },
    ..UnitVTable::base(
        &["Unit", "Mount", "Install"],
        || UnitKind::Mount(Box::default()),
        mount_load,
        |m, u| state_translation(m[u].mount().state),
        |m, u| m[u].mount().state.as_str(),
    )
};

#[cfg(test)]
#[path = "tests/mount.rs"]
mod tests;
