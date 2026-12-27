//! `src/core/swap.c`

use std::fmt::Write;
use std::io::{Read, Seek};
use std::os::fd::AsRawFd;
use std::rc::Rc;
use std::sync::OnceLock;

use nix::sys::stat::{FileStat, stat};
use sd_basic::errno::errno_of;
use sd_basic::escape::{UnescapeFlags, cunescape};
use sd_basic::exit_status::{ExitClean, is_clean_exit};
use sd_basic::fdset::FdSet;
use sd_basic::fstab_util::{fstab_find_pri, fstab_test_option};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::path_util::{is_device_path, path_equal_opt, path_simplify, path_startswith};
use sd_basic::pidref::{PidRef, pidref_is_set};
use sd_basic::process_util::pidref_is_unwaited;
use sd_basic::serialize::{deserialize_pidref, serialize_item, serialize_pidref};
use sd_basic::special::{
    SPECIAL_NETWORK_ONLINE_TARGET, SPECIAL_NETWORK_TARGET, SPECIAL_REMOTE_FS_PRE_TARGET,
    SPECIAL_REMOTE_FS_TARGET, SPECIAL_REMOUNT_FS_SERVICE, SPECIAL_SWAP_TARGET,
    SPECIAL_UMOUNT_TARGET,
};
use sd_basic::string_util::{strna, strnull, yes_no};
use sd_basic::time::{DualTimestamp, USEC_INFINITY, USEC_PER_SEC, Usec, format_timespan, usec_add};
use sd_basic::unit_def::{SwapState, UnitActiveState, UnitDependency, UnitLoadState, UnitType};
use sd_basic::unit_name::{unit_name_from_path, unit_name_to_path};
use sd_basic::virt::in_container;
use sd_basic::{
    Errno, Result, log_debug_errno, log_error_errno, log_full_errno, log_full_errno_field,
    log_warning, log_warning_errno, string_table,
};
use sd_device::devname_from_stat_rdev;
use sd_event::SourceId;

use crate::cgroup::cgroup_context_dump;
use crate::dbus_swap::{bus_swap_commit_properties, bus_swap_set_property};
use crate::dbus_unit::bus_unit_send_pending_change_signal;
use crate::device::{DeviceFound, UdevDevice, device_found_node};
use crate::execute::{
    ExecCleanMask, ExecCommand, ExecFlags, ExecParameters, ExecStatus, exec_command_append,
    exec_command_dump_list, exec_command_set, exec_context_dump,
    exec_context_get_clean_directories, exec_context_get_clean_mask, exec_runtime_destroy,
    exec_spawn, exec_status_exit, exec_status_handoff,
};
use crate::job::{JobResult, JobState, JobType, job_add_to_run_queue};
use crate::manager::{EVENT_PRIORITY_SWAP_TABLE, Manager, manager_dispatch_load_queue};
use crate::unit::{
    KillOperation, Ucred, UnitDependencyMask, UnitIdx, UnitKind, UnitMountDependencyType,
    UnitStatusMessageFormats, UnitVTable, unit_acquire_invocation_id, unit_add_blockdev_dependency,
    unit_add_dependency_by_name, unit_add_exec_dependencies, unit_add_mounts_for,
    unit_add_node_dependency, unit_add_to_dbus_queue, unit_add_to_gc_queue, unit_add_to_load_queue,
    unit_add_two_dependencies_by_name, unit_arm_timer, unit_destroy_runtime_data,
    unit_fork_and_watch_rm_rf, unit_kill_context, unit_load_fragment_and_dropin,
    unit_log_process_exit, unit_log_result, unit_new_for_name, unit_notify, unit_patch_contexts,
    unit_prepare_exec, unit_set_default_slice, unit_set_description, unit_set_exec_params,
    unit_setup_exec_runtime, unit_test_start_limit, unit_unref_uid_gid, unit_unwatch_pidref_done,
    unit_warn_leftover_processes, unit_watch_pidref,
};

string_table! {
    pub enum SwapExecCommand {
        Activate = "ExecActivate",
        Deactivate = "ExecDeactivate",
    }
}

string_table! {
    pub enum SwapResult {
        Success = "success",
        FailureResources = "resources",
        FailureTimeout = "timeout",
        FailureExitCode = "exit-code",
        FailureSignal = "signal",
        FailureCoreDump = "core-dump",
        FailureStartLimitHit = "start-limit-hit",
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SwapParameters {
    pub what: Option<String>,
    pub options: Option<String>,
    pub priority: i32,
    pub priority_set: bool,
}

pub struct Swap {
    pub what: Option<String>,

    /// The canonical device node, under which units of the same device find
    /// each other in [`crate::manager::Manager::swaps_by_devnode`].
    pub devnode: Option<String>,

    pub parameters_proc_swaps: SwapParameters,
    pub parameters_fragment: SwapParameters,
    pub from_proc_swaps: bool,
    pub from_fragment: bool,

    /// What the last read of /proc/swaps said.
    pub is_active: bool,
    pub just_activated: bool,

    pub result: SwapResult,
    pub clean_result: SwapResult,

    pub timeout_usec: Usec,

    pub exec_command: [ExecCommand; SwapExecCommand::COUNT],

    pub state: SwapState,
    pub deserialized_state: SwapState,

    /// The command that is running.
    pub control_command: Option<SwapExecCommand>,
    /// Survives `control_command` during deserialization.
    pub control_command_id: Option<SwapExecCommand>,
    pub control_pid: PidRef,

    pub timer_event_source: Option<SourceId>,
}

const SWAPON: &str = "/usr/bin/swapon";
const SWAPOFF: &str = "/usr/bin/swapoff";

impl Default for Swap {
    fn default() -> Self {
        Self {
            what: None,
            devnode: None,
            parameters_proc_swaps: SwapParameters::default(),
            parameters_fragment: SwapParameters::default(),
            from_proc_swaps: false,
            from_fragment: false,
            is_active: false,
            just_activated: false,
            result: SwapResult::Success,
            clean_result: SwapResult::Success,
            timeout_usec: 0,
            exec_command: Default::default(),
            state: SwapState::Dead,
            deserialized_state: SwapState::Dead,
            control_command: None,
            control_command_id: None,
            control_pid: PidRef::NULL,
            timer_event_source: None,
        }
    }
}

impl Swap {
    /// `swap_get_parameters()`: what the kernel says takes precedence.
    fn parameters(&self) -> Option<&SwapParameters> {
        if self.from_proc_swaps {
            Some(&self.parameters_proc_swaps)
        } else {
            self.from_fragment.then_some(&self.parameters_fragment)
        }
    }

    /// Whether the unit is named after the device node itself.
    fn is_main(&self) -> bool {
        self.what == self.devnode
    }
}

fn state_translation(state: SwapState) -> UnitActiveState {
    match state {
        SwapState::Dead => UnitActiveState::Inactive,
        SwapState::Activating => UnitActiveState::Activating,
        SwapState::ActivatingDone | SwapState::Active => UnitActiveState::Active,
        SwapState::Deactivating
        | SwapState::DeactivatingSigterm
        | SwapState::DeactivatingSigkill => UnitActiveState::Deactivating,
        SwapState::Failed => UnitActiveState::Failed,
        SwapState::Cleaning => UnitActiveState::Maintenance,
    }
}

fn state_with_process(state: SwapState) -> bool {
    !matches!(
        state,
        SwapState::Dead | SwapState::Active | SwapState::Failed
    )
}

fn swap_may_gc(m: &mut Manager, u: UnitIdx) -> bool {
    !m[u].swap().from_proc_swaps
}

fn swap_is_extrinsic(m: &Manager, _u: UnitIdx) -> bool {
    m.is_user()
}

fn swap_unset_proc_swaps(s: &mut Swap) {
    if s.from_proc_swaps {
        s.parameters_proc_swaps.what = None;
        s.from_proc_swaps = false;
    }
}

fn swap_set_devnode(m: &mut Manager, u: UnitIdx, devnode: Option<&str>) {
    if let Some(old) = m[u].swap_mut().devnode.take() {
        let key = path_simplify(&old);
        if let Some(units) = m.swaps_by_devnode.get_mut(&key) {
            units.retain(|other| *other != u);
            if units.is_empty() {
                m.swaps_by_devnode.remove(&key);
            }
        }
    }
    if let Some(devnode) = devnode {
        m.swaps_by_devnode
            .entry(path_simplify(devnode))
            .or_default()
            .insert(0, u);
        m[u].swap_mut().devnode = Some(devnode.to_owned());
    }
}

/// `LIST_FOREACH_OTHERS()`: the other units for the same device node.
fn same_devnode_others(m: &Manager, u: UnitIdx) -> Vec<UnitIdx> {
    let units = m[u]
        .swap()
        .devnode
        .as_ref()
        .and_then(|d| m.swaps_by_devnode.get(&path_simplify(d)));
    units
        .into_iter()
        .flatten()
        .copied()
        .filter(|other| *other != u)
        .collect()
}

fn swap_init(m: &mut Manager, u: UnitIdx) {
    let (timeout, std_output, std_error) = (
        m.defaults.timeout_start_usec,
        m.defaults.std_output,
        m.defaults.std_error,
    );
    let unit = &mut m[u];
    unit.swap_mut().timeout_usec = timeout;
    unit.exec_mut().std_output = std_output;
    unit.exec_mut().std_error = std_error;
    unit.ignore_on_isolate = true;
}

fn swap_unwatch_control_pid(m: &mut Manager, u: UnitIdx) {
    let pid = std::mem::replace(&mut m[u].swap_mut().control_pid, PidRef::NULL);
    unit_unwatch_pidref_done(m, u, &pid);
}

fn swap_done(m: &mut Manager, u: UnitIdx) {
    swap_unset_proc_swaps(m[u].swap_mut());
    swap_set_devnode(m, u, None);
    swap_unwatch_control_pid(m, u);
    swap_drop_timer(m, u);
}

fn swap_arm_timer(m: &mut Manager, u: UnitIdx, relative: bool, usec: Usec) -> Result {
    let source = m[u].swap().timer_event_source;
    let source = unit_arm_timer(
        m,
        source,
        relative,
        usec,
        Rc::new(move |m, _, _| swap_dispatch_timer(m, u)),
    )?;
    m[u].swap_mut().timer_event_source = source;
    Ok(())
}

fn swap_drop_timer(m: &mut Manager, u: UnitIdx) {
    let mut source = m[u].swap_mut().timer_event_source.take();
    m.event.drop_source(&mut source);
}

fn swap_add_device_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    let s = m[u].swap();
    if s.what.is_none() {
        return Ok(());
    }
    let Some(what) = s.parameters().and_then(|p| p.what.clone()) else {
        return Ok(());
    };
    let mask = if s.from_proc_swaps {
        UnitDependencyMask::PROC_SWAP
    } else {
        UnitDependencyMask::FILE
    };

    if is_device_path(&what) {
        unit_add_node_dependency(m, u, &what, UnitDependency::Requires, mask)?;
        return unit_add_blockdev_dependency(m, u, &what, mask);
    }
    // A file may need its file system to be writable.
    unit_add_dependency_by_name(
        m,
        u,
        UnitDependency::After,
        SPECIAL_REMOUNT_FS_SERVICE,
        true,
        mask,
    )?;
    Ok(())
}

fn swap_add_default_dependencies(m: &mut Manager, u: UnitIdx) -> Result {
    if !m[u].default_dependencies || !m.is_system() || in_container() {
        return Ok(());
    }
    let mask = UnitDependencyMask::DEFAULT;
    let is_network = m[u]
        .swap()
        .parameters()
        .is_some_and(|p| fstab_test_option(p.options.as_deref(), &["_netdev"]));

    if is_network {
        // Before swap.target there cannot be any network, as that comes before sysinit.target.
        unit_add_dependency_by_name(
            m,
            u,
            UnitDependency::After,
            SPECIAL_REMOTE_FS_PRE_TARGET,
            true,
            mask,
        )?;
        unit_add_dependency_by_name(
            m,
            u,
            UnitDependency::Before,
            SPECIAL_REMOTE_FS_TARGET,
            true,
            mask,
        )?;
        unit_add_dependency_by_name(
            m,
            u,
            UnitDependency::After,
            SPECIAL_NETWORK_TARGET,
            true,
            mask,
        )?;
        unit_add_two_dependencies_by_name(
            m,
            u,
            UnitDependency::Wants,
            UnitDependency::After,
            SPECIAL_NETWORK_ONLINE_TARGET,
            true,
            mask,
        )?;
    } else {
        // The generator does not do this for the units of symlinks.
        unit_add_dependency_by_name(
            m,
            u,
            UnitDependency::Before,
            SPECIAL_SWAP_TARGET,
            true,
            mask,
        )?;
    }
    unit_add_two_dependencies_by_name(
        m,
        u,
        UnitDependency::Before,
        UnitDependency::Conflicts,
        SPECIAL_UMOUNT_TARGET,
        true,
        mask,
    )?;
    Ok(())
}

fn swap_verify(m: &Manager, u: UnitIdx) -> Result {
    debug_assert_eq!(
        m[u].load_state,
        UnitLoadState::Loaded,
        "verification of a swap that is not loaded"
    );
    let e = unit_name_from_path(m[u].swap().what.as_deref().unwrap_or_default(), ".swap")
        .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to generate unit name from path"))?;
    if !m[u].has_name(&e) {
        log_unit_error!(
            m,
            u,
            "Value of What= and unit name do not match, not loading."
        );
        return Err(Errno::ENOEXEC);
    }
    Ok(())
}

fn stat_block_device(path: &str) -> Option<FileStat> {
    stat(path)
        .ok()
        .filter(|st| st.st_mode & libc::S_IFMT == libc::S_IFBLK)
}

fn swap_load_devnode(m: &mut Manager, u: UnitIdx) {
    let what = m[u].swap().what.clone().unwrap_or_default();
    let Some(st) = stat_block_device(&what) else {
        return;
    };
    match devname_from_stat_rdev(&st) {
        Ok(p) => swap_set_devnode(m, u, Some(&p)),
        Err(e) => {
            let level = if e == Errno::ENOENT {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_unit_full_errno!(m, u, level, e, "Failed to get device node for swap {what}");
        }
    }
}

fn swap_add_extras(m: &mut Manager, u: UnitIdx) -> Result {
    if m[u].fragment_path.is_some() {
        m[u].swap_mut().from_fragment = true;
    }
    let s = m[u].swap();
    let what = [
        &s.what,
        &s.parameters_fragment.what,
        &s.parameters_proc_swaps.what,
    ]
    .into_iter()
    .flatten()
    .next();
    let what = match what {
        Some(what) => what.clone(),
        None => unit_name_to_path(&m[u].id)?,
    };
    let what = path_simplify(&what);
    m[u].swap_mut().what = Some(what.clone());

    if m[u].description.is_none() {
        unit_set_description(m, u, &what);
    }
    unit_add_mounts_for(
        m,
        u,
        &what,
        UnitDependencyMask::IMPLICIT,
        UnitMountDependencyType::Requires,
    )?;
    swap_add_device_dependencies(m, u)?;
    swap_load_devnode(m, u);
    unit_patch_contexts(m, u)?;
    unit_add_exec_dependencies(m, u)?;
    unit_set_default_slice(m, u)?;
    swap_add_default_dependencies(m, u)
}

fn swap_load(m: &mut Manager, u: UnitIdx) -> Result {
    debug_assert_eq!(
        m[u].load_state,
        UnitLoadState::Stub,
        "the swap is loaded already"
    );
    let from_proc_swaps = m[u].swap().from_proc_swaps;
    let mut r = unit_load_fragment_and_dropin(m, u, !from_proc_swaps);
    // What is in use has to be tracked even if the unit file is bad.
    if m[u].load_state == UnitLoadState::Loaded || from_proc_swaps {
        let q = swap_add_extras(m, u);
        r = r.and(q);
    }
    r?;
    if m[u].load_state != UnitLoadState::Loaded {
        return Ok(());
    }
    swap_verify(m, u)
}

/// `what` is one of the names of the device, `what_proc_swaps` the one the
/// kernel uses.
fn swap_setup_unit(
    m: &mut Manager,
    what: &str,
    what_proc_swaps: &str,
    priority: i32,
    set_flags: bool,
) -> Result {
    let e = unit_name_from_path(what, ".swap")
        .map_err(|e| log_error_errno!(e, "Failed to generate unit name from path"))?;

    let u = match m.unit(&e) {
        Some(u) => {
            let s = m[u].swap();
            let old = s.parameters_proc_swaps.what.as_deref();
            if s.from_proc_swaps && !path_equal_opt(old, Some(what_proc_swaps)) {
                log_unit_error!(
                    m,
                    u,
                    "Swap appeared twice with different device paths {} and {what_proc_swaps}, refusing.",
                    strnull(old)
                );
                return Err(Errno::EEXIST);
            }
            u
        }
        None => {
            let u = unit_new_for_name(m, &e)
                .map_err(|error| log_warning_errno!(error, "Failed to load swap unit '{e}'"))?;
            m[u].swap_mut().what = Some(what.to_owned());
            u
        }
    };

    // Whatever was wrong with the unit file, the unit is around now.
    if m[u].load_state.is_error() {
        m[u].load_state = UnitLoadState::Stub;
        m[u].load_error = None;
    }
    unit_add_to_load_queue(m, u);

    let s = m[u].swap_mut();
    s.parameters_proc_swaps
        .what
        .get_or_insert_with(|| what_proc_swaps.to_owned());
    if set_flags {
        s.is_active = true;
        s.just_activated = !s.from_proc_swaps;
    }
    s.from_proc_swaps = true;
    s.parameters_proc_swaps.priority = priority;
    s.parameters_proc_swaps.priority_set = true;

    unit_add_to_dbus_queue(m, u);
    Ok(())
}

/// Sets up units for all names of the device.
fn swap_process_new(m: &mut Manager, device: &str, prio: i32, set_flags: bool) {
    if swap_setup_unit(m, device, device, prio, set_flags).is_err() {
        return;
    }
    let Some(st) = stat_block_device(device) else {
        return;
    };
    let d = match UdevDevice::new_from_stat_rdev(&st) {
        Ok(d) => d,
        Err(e) => {
            let level = if e == Errno::ENOENT {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_full_errno!(level, e, "Failed to allocate device for swap {device}");
            return;
        }
    };

    if let Ok(dn) = d.devname()
        && dn != device
    {
        let _ = swap_setup_unit(m, &dn, device, prio, set_flags);
    }
    for devlink in d.devlinks() {
        // The udev database may be outdated.
        let is_other = stat(devlink.as_str())
            .is_ok_and(|l| l.st_mode & libc::S_IFMT != libc::S_IFBLK || l.st_rdev != st.st_rdev);
        if devlink != device && path_startswith(&devlink, "/dev/block/").is_none() && !is_other {
            let _ = swap_setup_unit(m, &devlink, device, prio, set_flags);
        }
    }
}

fn swap_set_state(m: &mut Manager, u: UnitIdx, state: SwapState) {
    let old_state = m[u].swap().state;
    if old_state != state {
        bus_unit_send_pending_change_signal(m, u, false);
    }
    m[u].swap_mut().state = state;

    if !state_with_process(state) {
        swap_drop_timer(m, u);
        swap_unwatch_control_pid(m, u);
        let s = m[u].swap_mut();
        s.control_command = None;
        s.control_command_id = None;
    }
    if old_state != state {
        log_unit_debug!(m, u, "Changed {old_state} -> {state}");
    }
    unit_notify(
        m,
        u,
        state_translation(old_state),
        state_translation(state),
        true,
    );

    // Jobs for other names of the device wait for ours, see swap_start().
    for other in same_devnode_others(m, u) {
        if let Some(j) = m[other].job {
            job_add_to_run_queue(m, j);
        }
    }
}

fn swap_coldplug(m: &mut Manager, u: UnitIdx) -> Result {
    let s = m[u].swap();
    debug_assert_eq!(
        s.state,
        SwapState::Dead,
        "coldplug of a swap that has a state already"
    );
    let state = if s.deserialized_state != s.state {
        s.deserialized_state
    } else if s.from_proc_swaps {
        SwapState::Active
    } else {
        SwapState::Dead
    };

    // A unit that is neither in /proc/swaps nor in a file is only left from
    // before, typically named after a symlink that has moved on to another
    // device. It has no device to turn off, and would stay forever if it was
    // active. One with a process still is waited for, and ends up dead then.
    if !s.from_proc_swaps && m[u].load_state != UnitLoadState::Loaded && !state_with_process(state)
    {
        log_unit_debug!(
            m,
            u,
            "Not backed by /proc/swaps and has no fragment, ignoring."
        );
        unit_add_to_gc_queue(m, u);
        return Ok(());
    }
    if state == s.state {
        return Ok(());
    }

    if pidref_is_set(&s.control_pid)
        && pidref_is_unwaited(&s.control_pid) == Ok(true)
        && state_with_process(state)
    {
        let timeout = usec_add(m[u].state_change_timestamp.monotonic, s.timeout_usec);
        let pid = std::mem::replace(&mut m[u].swap_mut().control_pid, PidRef::NULL);
        let r = unit_watch_pidref(m, u, &pid, false);
        m[u].swap_mut().control_pid = pid;
        r?;
        swap_arm_timer(m, u, false, timeout)?;
    }
    if !matches!(state, SwapState::Dead | SwapState::Failed) {
        let _ = unit_setup_exec_runtime(m, u);
    }
    swap_set_state(m, u, state);
    Ok(())
}

fn swap_dump(m: &mut Manager, u: UnitIdx, f: &mut String, prefix: &str) {
    let s = m[u].swap();
    let _ = write!(
        f,
        "{prefix}Swap State: {}\n\
         {prefix}Result: {}\n\
         {prefix}Clean Result: {}\n\
         {prefix}What: {}\n\
         {prefix}From /proc/swaps: {}\n\
         {prefix}From fragment: {}\n\
         {prefix}Extrinsic: {}\n",
        s.state,
        s.result,
        s.clean_result,
        strnull(s.what.as_deref()),
        yes_no(s.from_proc_swaps),
        yes_no(s.from_fragment),
        yes_no(swap_is_extrinsic(m, u)),
    );
    if let Some(devnode) = &s.devnode {
        let _ = writeln!(f, "{prefix}Device Node: {devnode}");
    }
    if let Some(p) = s.parameters() {
        let options = p.options.as_deref().unwrap_or_default();
        let _ = write!(
            f,
            "{prefix}Priority: {}\n{prefix}Options: {options}\n",
            p.priority
        );
    }
    let _ = writeln!(
        f,
        "{prefix}TimeoutSec: {}",
        format_timespan(s.timeout_usec, USEC_PER_SEC)
    );
    if pidref_is_set(&s.control_pid) {
        let _ = writeln!(f, "{prefix}Control PID: {}", s.control_pid.pid);
    }

    exec_context_dump(m[u].exec(), f, prefix);
    m[u].kill().dump(f, prefix);
    cgroup_context_dump(m, u, f, prefix);

    for (id, c) in SwapExecCommand::ALL.iter().zip(&m[u].swap().exec_command) {
        if !c.argv.is_empty() {
            let _ = writeln!(f, "{prefix}{} {id}:", glyph(Glyph::ArrowRight));
            exec_command_dump_list(std::slice::from_ref(c), f, &format!("{prefix}\t"));
        }
    }
}

/// Runs one of the commands, which becomes the control process.
fn swap_spawn(m: &mut Manager, u: UnitIdx, id: SwapExecCommand) -> Result {
    unit_prepare_exec(m, u)?;
    let timeout = m[u].swap().timeout_usec;
    swap_arm_timer(m, u, true, timeout)?;

    let flags = ExecFlags::APPLY_SANDBOXING | ExecFlags::APPLY_CHROOT | ExecFlags::APPLY_TTY_STDIN;
    let mut params = ExecParameters {
        flags,
        ..Default::default()
    };
    unit_set_exec_params(m, u, &mut params)?;
    // The label inherited from us is what is wanted then.
    params.fallback_smack_process_label = None;

    let mut command = m[u].swap().exec_command[id as usize].clone();
    let pid = exec_spawn(m, u, &mut command, &params)?;
    m[u].swap_mut().exec_command[id as usize].exec_status = command.exec_status;
    unit_watch_pidref(m, u, &pid, true)?;
    m[u].swap_mut().control_pid = pid;
    Ok(())
}

fn swap_enter_dead(m: &mut Manager, u: UnitIdx, f: SwapResult) {
    let s = m[u].swap_mut();
    if s.result == SwapResult::Success || f == SwapResult::FailureStartLimitHit {
        s.result = f;
    }
    let result = s.result;

    unit_log_result(m, u, result == SwapResult::Success, result.as_str());
    let _ = unit_warn_leftover_processes(m, u, false);
    swap_set_state(
        m,
        u,
        if result == SwapResult::Success {
            SwapState::Dead
        } else {
            SwapState::Failed
        },
    );

    let runtime = m[u].exec_runtime.take();
    exec_runtime_destroy(m, runtime);
    unit_destroy_runtime_data(m, u, true);
    unit_unref_uid_gid(m, u, true);
}

fn swap_enter_active(m: &mut Manager, u: UnitIdx, f: SwapResult) {
    let s = m[u].swap_mut();
    if s.result == SwapResult::Success {
        s.result = f;
    }
    swap_set_state(m, u, SwapState::Active);
}

fn swap_enter_dead_or_active(m: &mut Manager, u: UnitIdx, f: SwapResult) {
    if !m[u].swap().from_proc_swaps {
        swap_enter_dead(m, u, f);
        return;
    }
    swap_enter_active(m, u, f);
    for other in same_devnode_others(m, u) {
        if m[other].job.is_some() {
            swap_enter_dead_or_active(m, other, f);
        }
    }
}

fn swap_enter_signal(m: &mut Manager, u: UnitIdx, state: SwapState, f: SwapResult) {
    let is_restart = m[u]
        .job
        .is_some_and(|j| m[j].job_type() == JobType::Restart);
    let s = m[u].swap_mut();
    if s.result == SwapResult::Success {
        s.result = f;
    }
    let operation = match state {
        SwapState::DeactivatingSigterm if is_restart => KillOperation::Restart,
        SwapState::DeactivatingSigterm => KillOperation::Terminate,
        _ => KillOperation::Kill,
    };

    let mut try_kill = || {
        let is_waiting = unit_kill_context(m, u, operation)
            .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to kill processes"))?;
        if is_waiting {
            let timeout = m[u].swap().timeout_usec;
            swap_arm_timer(m, u, true, timeout)
                .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to install timer"))?;
        }
        Ok::<_, Errno>(is_waiting)
    };
    match try_kill() {
        Err(_) => swap_enter_dead_or_active(m, u, SwapResult::FailureResources),
        Ok(true) => swap_set_state(m, u, state),
        Ok(false) if state == SwapState::DeactivatingSigterm && m[u].kill().send_sigkill => {
            swap_enter_signal(m, u, SwapState::DeactivatingSigkill, SwapResult::Success);
        }
        Ok(false) => swap_enter_dead_or_active(m, u, SwapResult::Success),
    }
}

fn swap_set_control_command(m: &mut Manager, u: UnitIdx, id: SwapExecCommand) {
    let s = m[u].swap_mut();
    s.control_command_id = Some(id);
    s.control_command = Some(id);
}

/// The options of the unit file, with the priority from there unless they
/// have one themselves.
fn swap_get_activation_options(m: &Manager, u: UnitIdx) -> Option<String> {
    let s = m[u].swap();
    let p = &s.parameters_fragment;
    let options = p.options.clone();
    if !s.from_fragment {
        return options;
    }
    match fstab_find_pri(options.as_deref()) {
        Err(e) => {
            log_unit_warning_errno!(
                m,
                u,
                e,
                "Failed to parse swap priority \"{}\", ignoring",
                strnull(options.as_deref())
            );
        }
        Ok(Some(_)) => {
            if p.priority_set {
                log_unit_warning!(
                    m,
                    u,
                    "Duplicate swap priority configuration by Priority= and Options= fields."
                );
            }
            return options;
        }
        Ok(None) => {}
    }
    if !p.priority_set {
        return options;
    }
    Some(match options {
        Some(options) => format!("{options},pri={}", p.priority),
        None => format!("pri={}", p.priority),
    })
}

fn swap_enter_activating(m: &mut Manager, u: UnitIdx) {
    let _ = unit_warn_leftover_processes(m, u, true);
    swap_set_control_command(m, u, SwapExecCommand::Activate);

    let opts = swap_get_activation_options(m, u);
    let s = m[u].swap_mut();
    let command = &mut s.exec_command[SwapExecCommand::Activate as usize];
    exec_command_set(command, SWAPON, &["--fixpgsz"]);
    if let Some(opts) = &opts {
        exec_command_append(command, &["-o", opts]);
    }
    if let Some(what) = &s.what {
        exec_command_append(command, &[what]);
    }
    swap_unwatch_control_pid(m, u);

    if let Err(e) = swap_spawn(m, u, SwapExecCommand::Activate) {
        log_unit_warning_errno!(m, u, e, "Failed to spawn 'swapon' task");
        swap_enter_dead_or_active(m, u, SwapResult::FailureResources);
        return;
    }
    swap_set_state(m, u, SwapState::Activating);
}

fn swap_enter_deactivating(m: &mut Manager, u: UnitIdx) {
    // An orphaned unit whose swapon was still running during a reload becomes
    // active when that is done, see swap_coldplug().
    let Some(what) = m[u].swap().what.clone().filter(|what| !what.is_empty()) else {
        log_unit_warning!(
            m,
            u,
            "Swap unit has no device, assuming it is already deactivated."
        );
        swap_enter_dead(m, u, SwapResult::Success);
        return;
    };
    swap_set_control_command(m, u, SwapExecCommand::Deactivate);
    exec_command_set(
        &mut m[u].swap_mut().exec_command[SwapExecCommand::Deactivate as usize],
        SWAPOFF,
        &[&what],
    );
    swap_unwatch_control_pid(m, u);

    if let Err(e) = swap_spawn(m, u, SwapExecCommand::Deactivate) {
        log_unit_warning_errno!(m, u, e, "Failed to spawn 'swapoff' task");
        swap_enter_dead_or_active(m, u, SwapResult::FailureResources);
        return;
    }
    swap_set_state(m, u, SwapState::Deactivating);
}

/// Forgets what belongs to the last time the unit was started.
fn swap_cycle_clear(m: &mut Manager, u: UnitIdx) {
    let s = m[u].swap_mut();
    s.result = SwapResult::Success;
    for c in &mut s.exec_command {
        c.exec_status = ExecStatus::default();
    }
    if let Some(runtime) = &mut m[u].cgroup_runtime {
        runtime.reset_accounting = true;
    }
}

fn swap_start(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    debug_assert!(
        matches!(m[u].swap().state, SwapState::Dead | SwapState::Failed),
        "start of a swap that is {}",
        m[u].swap().state
    );
    if in_container() {
        return Err(Errno::EPERM);
    }
    // One at a time for the same device, swap_set_state() lets the next one go.
    let is_running = |other: &UnitIdx| {
        m[*other]
            .job
            .is_some_and(|j| m[j].state == JobState::Running)
    };
    if same_devnode_others(m, u).iter().any(is_running) {
        return Err(Errno::EAGAIN);
    }
    unit_acquire_invocation_id(m, u)?;
    swap_cycle_clear(m, u);
    swap_enter_activating(m, u);
    Ok(true)
}

fn swap_stop(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    match m[u].swap().state {
        // Already on it.
        SwapState::Deactivating
        | SwapState::DeactivatingSigterm
        | SwapState::DeactivatingSigkill => Ok(false),
        SwapState::Activating | SwapState::ActivatingDone => {
            swap_enter_signal(m, u, SwapState::DeactivatingSigterm, SwapResult::Success);
            Ok(false)
        }
        SwapState::Active => {
            if in_container() {
                return Err(Errno::EPERM);
            }
            swap_enter_deactivating(m, u);
            Ok(true)
        }
        SwapState::Cleaning => {
            swap_enter_signal(m, u, SwapState::DeactivatingSigkill, SwapResult::Success);
            Ok(false)
        }
        #[expect(
            clippy::unreachable,
            reason = "unit_stop() leaves inactive units alone, C has assert_not_reached() here"
        )]
        state @ (SwapState::Dead | SwapState::Failed) => {
            unreachable!("stop of a swap that is {state}")
        }
    }
}

fn swap_serialize(m: &mut Manager, u: UnitIdx, f: &mut String, fds: &mut FdSet) -> Result {
    let s = m[u].swap();
    let _ = serialize_item(f, "state", s.state.as_str());
    let _ = serialize_item(f, "result", s.result.as_str());
    let _ = serialize_pidref(f, fds, "control-pid", &s.control_pid);
    let _ = serialize_item(
        f,
        "control-command",
        s.control_command_id.map(SwapExecCommand::as_str),
    );
    Ok(())
}

fn swap_deserialize_item(
    m: &mut Manager,
    u: UnitIdx,
    key: &str,
    value: &str,
    fds: &mut FdSet,
) -> Result {
    match key {
        "state" => match SwapState::from_string(value) {
            Some(state) => m[u].swap_mut().deserialized_state = state,
            None => log_unit_debug!(m, u, "Failed to parse state value: {value}"),
        },
        "result" => match SwapResult::from_string(value) {
            Some(SwapResult::Success) => {}
            Some(f) => m[u].swap_mut().result = f,
            None => log_unit_debug!(m, u, "Failed to parse result value: {value}"),
        },
        "control-pid" => {
            if !pidref_is_set(&m[u].swap().control_pid)
                && let Ok(pid) = deserialize_pidref(fds, value)
            {
                m[u].swap_mut().control_pid = pid;
            }
        }
        "control-command" => match SwapExecCommand::from_string(value) {
            Some(id) => swap_set_control_command(m, u, id),
            None => log_unit_debug!(m, u, "Failed to parse exec-command value: {value}"),
        },
        _ => log_unit_debug!(m, u, "Unknown serialization key: {key}"),
    }
    Ok(())
}

fn swap_sigchld_event(m: &mut Manager, u: UnitIdx, pid: i32, code: i32, status: i32) {
    if pid != m[u].swap().control_pid.pid {
        return;
    }
    // What the process did comes first, as in mount_sigchld_event().
    let _ = swap_process_proc_swaps(m);

    m[u].swap_mut().control_pid = PidRef::NULL;

    let f = if is_clean_exit(code, status, ExitClean::Command, None) {
        SwapResult::Success
    } else {
        match code {
            libc::CLD_EXITED => SwapResult::FailureExitCode,
            libc::CLD_KILLED => SwapResult::FailureSignal,
            libc::CLD_DUMPED => SwapResult::FailureCoreDump,
            #[expect(
                clippy::unreachable,
                reason = "SIGCHLD is for processes that ended, C has assert_not_reached() here"
            )]
            code => unreachable!("SIGCHLD with code {code}"),
        }
    };
    let s = m[u].swap_mut();
    if s.result == SwapResult::Success {
        s.result = f;
    }

    if let Some(command) = s.control_command {
        let mut exec_status = s.exec_command[command as usize].exec_status;
        exec_status_exit(&mut exec_status, Some(m[u].exec()), pid, code, status);
        let s = m[u].swap_mut();
        s.exec_command[command as usize].exec_status = exec_status;
        s.control_command = None;
        s.control_command_id = None;
    }
    // Upstream forgets the command before it logs its name.
    let command = strna(m[u].swap().control_command_id.map(SwapExecCommand::as_str));
    unit_log_process_exit(
        m,
        u,
        "Swap process",
        command,
        f == SwapResult::Success,
        code,
        status,
    );

    let s = m[u].swap();
    match s.state {
        SwapState::Activating | SwapState::ActivatingDone => {
            if f == SwapResult::Success || s.from_proc_swaps {
                swap_enter_active(m, u, f);
            } else {
                swap_enter_dead(m, u, f);
            }
        }
        SwapState::Deactivating
        | SwapState::DeactivatingSigterm
        | SwapState::DeactivatingSigkill => {
            swap_enter_dead_or_active(m, u, f);
        }
        SwapState::Cleaning => {
            let s = m[u].swap_mut();
            if s.clean_result == SwapResult::Success {
                s.clean_result = f;
            }
            swap_enter_dead(m, u, SwapResult::Success);
        }
        #[expect(
            clippy::unreachable,
            reason = "no command runs in these states, C has assert_not_reached() here"
        )]
        state @ (SwapState::Dead | SwapState::Active | SwapState::Failed) => {
            unreachable!("control process of a swap that is {state}")
        }
    }

    unit_add_to_dbus_queue(m, u);
}

fn swap_dispatch_timer(m: &mut Manager, u: UnitIdx) -> Result {
    match m[u].swap().state {
        SwapState::Activating | SwapState::ActivatingDone => {
            log_unit_warning!(m, u, "Activation timed out. Stopping.");
            swap_enter_signal(
                m,
                u,
                SwapState::DeactivatingSigterm,
                SwapResult::FailureTimeout,
            );
        }
        SwapState::Deactivating => {
            log_unit_warning!(m, u, "Deactivation timed out. Stopping.");
            swap_enter_signal(
                m,
                u,
                SwapState::DeactivatingSigterm,
                SwapResult::FailureTimeout,
            );
        }
        SwapState::DeactivatingSigterm if m[u].kill().send_sigkill => {
            log_unit_warning!(m, u, "Swap process timed out. Killing.");
            swap_enter_signal(
                m,
                u,
                SwapState::DeactivatingSigkill,
                SwapResult::FailureTimeout,
            );
        }
        SwapState::DeactivatingSigterm => {
            log_unit_warning!(m, u, "Swap process timed out. Skipping SIGKILL. Ignoring.");
            swap_enter_dead_or_active(m, u, SwapResult::FailureTimeout);
        }
        SwapState::DeactivatingSigkill => {
            log_unit_warning!(m, u, "Swap process still around after SIGKILL. Ignoring.");
            swap_enter_dead_or_active(m, u, SwapResult::FailureTimeout);
        }
        SwapState::Cleaning => {
            log_unit_warning!(m, u, "Cleaning timed out. killing.");
            let s = m[u].swap_mut();
            if s.clean_result == SwapResult::Success {
                s.clean_result = SwapResult::FailureTimeout;
            }
            swap_enter_signal(m, u, SwapState::DeactivatingSigkill, SwapResult::Success);
        }
        #[expect(
            clippy::unreachable,
            reason = "the timer is off in these states, C has assert_not_reached() here"
        )]
        state @ (SwapState::Dead | SwapState::Active | SwapState::Failed) => {
            unreachable!("timeout of a swap that is {state}")
        }
    }
    Ok(())
}

/// The path and priority of each entry, `None` for one that makes no sense.
fn parse_proc_swaps(text: &str) -> Vec<Option<(&str, i32)>> {
    // Path, type, size, used, priority. The kernel escapes whitespace in the path.
    let words: Vec<&str> = text.split_ascii_whitespace().skip(5).collect();
    words
        .chunks(5)
        .map(|entry| match entry {
            [path, _, _, _, priority] => Some((*path, priority.parse().ok()?)),
            _ => None,
        })
        .collect()
}

fn swap_load_proc_swaps(m: &mut Manager, set_flags: bool) -> Result {
    let Some(f) = &mut m.proc_swaps else {
        return Ok(());
    };
    let mut data = Vec::new();
    #[expect(
        clippy::verbose_file_reads,
        reason = "the file stays open, changes are announced on its descriptor"
    )]
    f.rewind()
        .and_then(|()| f.read_to_end(&mut data))
        .map_err(|e| log_error_errno!(errno_of(&e), "Failed to read /proc/swaps"))?;

    for (i, entry) in (1..).zip(parse_proc_swaps(&String::from_utf8_lossy(&data))) {
        let Some((dev, prio)) = entry else {
            log_warning!("Failed to parse /proc/swaps:{i}, skipping.");
            continue;
        };
        let d = cunescape(dev, UnescapeFlags::RELAX)
            .map_err(|e| log_error_errno!(e, "Failed to unescape device path"))?;
        device_found_node(m, &d, DeviceFound::SWAP, DeviceFound::SWAP);
        swap_process_new(m, &d, prio, set_flags);
    }
    Ok(())
}

fn swap_process_proc_swaps(m: &mut Manager) -> Result {
    if swap_load_proc_swaps(m, true).is_err() {
        for u in m.units_by_type[UnitType::Swap as usize].clone() {
            let s = m[u].swap_mut();
            s.is_active = false;
            s.just_activated = false;
        }
        return Ok(());
    }
    manager_dispatch_load_queue(m);

    // Newest first, as upstream's list.
    let units: Vec<UnitIdx> = m.units_by_type[UnitType::Swap as usize]
        .iter()
        .rev()
        .copied()
        .collect();
    for u in units {
        let s = m[u].swap_mut();
        let state = s.state;
        if !s.is_active {
            swap_unset_proc_swaps(s);
            // For all others the state is only announced again.
            if state == SwapState::Active {
                swap_enter_dead(m, u, SwapResult::Success);
            } else {
                swap_set_state(m, u, state);
            }
            if let Some(what) = m[u].swap().what.clone() {
                device_found_node(m, &what, DeviceFound::empty(), DeviceFound::SWAP);
            }
        } else if s.just_activated {
            match state {
                // By somebody else.
                SwapState::Dead | SwapState::Failed => {
                    let _ = unit_acquire_invocation_id(m, u);
                    swap_cycle_clear(m, u);
                    swap_enter_active(m, u, SwapResult::Success);
                }
                SwapState::Activating => swap_set_state(m, u, SwapState::ActivatingDone),
                _ => swap_set_state(m, u, state),
            }
        }
        let s = m[u].swap_mut();
        s.is_active = false;
        s.just_activated = false;
    }
    Ok(())
}

fn swap_following(m: &Manager, u: UnitIdx) -> Option<UnitIdx> {
    // One from fstab or another unit file goes first.
    let s = m[u].swap();
    if s.from_fragment {
        return None;
    }
    if let Some(other) = same_devnode_others(m, u)
        .into_iter()
        .find(|other| m[*other].swap().from_fragment)
    {
        return Some(other);
    }

    // Then the one named after the device node.
    if s.is_main() {
        return None;
    }
    let units = m
        .swaps_by_devnode
        .get(&path_simplify(s.devnode.as_deref()?))?;
    let at = units.iter().position(|other| *other == u)?;
    let (before, after) = (&units[..at], &units[at + 1..]);
    let main = after
        .iter()
        .chain(before.iter().rev())
        .copied()
        .find(|other| m[*other].swap().is_main());
    main.or(before.first().copied())
}

fn swap_shutdown(m: &mut Manager) {
    let mut source = m.swap_event_source.take();
    m.event.drop_source(&mut source);
    m.proc_swaps = None;
    m.swaps_by_devnode.clear();
}

fn swap_setup_event_source(m: &mut Manager, fd: i32) -> Result {
    let source = m
        .event
        .add_io(
            fd,
            libc::EPOLLPRI as u32,
            Rc::new(|m: &mut Manager, _, _| swap_process_proc_swaps(m)),
        )
        .map_err(|e| log_error_errno!(e, "Failed to watch /proc/swaps"))?;
    m.swap_event_source = Some(source);
    // Before the SIGCHLD of swapon.
    m.event
        .set_priority(source, EVENT_PRIORITY_SWAP_TABLE)
        .map_err(|e| log_error_errno!(e, "Failed to change /proc/swaps priority"))?;
    m.event.set_description(source, "swap-proc");
    Ok(())
}

fn swap_enumerate(m: &mut Manager) {
    let mut r = Ok(());
    if m.proc_swaps.is_none() {
        match std::fs::File::open("/proc/swaps") {
            Ok(f) => {
                let fd = f.as_raw_fd();
                m.proc_swaps = Some(f);
                r = swap_setup_event_source(m, fd);
            }
            Err(e) => {
                match errno_of(&e) {
                    Errno::ENOENT => {
                        log_full_errno_field!(
                            LOG_DEBUG,
                            Errno::ENOENT,
                            "Not swap enabled, skipping enumeration."
                        )
                    }
                    e => log_warning_errno!(e, "Failed to open /proc/swaps, ignoring"),
                };
                return;
            }
        }
    }
    if r.and_then(|()| swap_load_proc_swaps(m, false)).is_err() {
        swap_shutdown(m);
    }
}

/// A device appeared, given by its node and all its symlinks.
pub fn swap_process_device_new(m: &mut Manager, dev: &UdevDevice) -> Result {
    let Ok(dn) = dev.devname() else { return Ok(()) };
    let e = match unit_name_from_path(&dn, ".swap") {
        Ok(e) => e,
        Err(e) => {
            log_debug_errno!(
                e,
                "Cannot convert device name '{dn}' to unit name, ignoring"
            );
            return Ok(());
        }
    };
    if let Some(u) = m.unit(&e) {
        swap_set_devnode(m, u, Some(&dn));
    }
    for devlink in dev.devlinks() {
        let n = match unit_name_from_path(&devlink, ".swap") {
            // There cannot be a unit for it.
            Err(Errno::EINVAL) => continue,
            r => r?,
        };
        if let Some(u) = m.unit(&n) {
            swap_set_devnode(m, u, Some(&dn));
        }
    }
    Ok(())
}

pub fn swap_process_device_remove(m: &mut Manager, dev: &UdevDevice) -> Result {
    let Ok(dn) = dev.devname() else { return Ok(()) };
    for u in m
        .swaps_by_devnode
        .get(&path_simplify(&dn))
        .cloned()
        .unwrap_or_default()
    {
        swap_set_devnode(m, u, None);
    }
    Ok(())
}

fn swap_reset_failed(m: &mut Manager, u: UnitIdx) {
    if m[u].swap().state == SwapState::Failed {
        swap_set_state(m, u, SwapState::Dead);
    }
    let s = m[u].swap_mut();
    s.result = SwapResult::Success;
    s.clean_result = SwapResult::Success;
}

fn swap_handoff_timestamp(m: &mut Manager, u: UnitIdx, ucred: &Ucred, ts: &DualTimestamp) {
    let s = m[u].swap_mut();
    if s.control_pid.pid == ucred.pid
        && let Some(command) = s.control_command
    {
        exec_status_handoff(
            &mut s.exec_command[command as usize].exec_status,
            ucred.pid,
            ts,
        );
        unit_add_to_dbus_queue(m, u);
    }
}

fn swap_get_timeout(m: &Manager, u: UnitIdx) -> Result<Usec> {
    m[u].swap()
        .timer_event_source
        .map_or(Ok(USEC_INFINITY), |source| m.event.time(source))
}

fn swap_supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| std::fs::exists("/proc/swaps").unwrap_or(false) && !in_container())
}

fn swap_clean(m: &mut Manager, u: UnitIdx, mask: ExecCleanMask) -> Result {
    if m[u].swap().state != SwapState::Dead {
        return Err(Errno::EBUSY);
    }
    let l = exec_context_get_clean_directories(m[u].exec(), &m.prefix, mask);
    if l.is_empty() {
        return Err(Errno::EUNATCH);
    }

    swap_unwatch_control_pid(m, u);
    let s = m[u].swap_mut();
    s.clean_result = SwapResult::Success;
    s.control_command = None;
    s.control_command_id = None;

    let timeout = m[u].exec().timeout_clean_usec;
    let r = swap_arm_timer(m, u, true, timeout)
        .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to install timer"))
        .and_then(|()| {
            unit_fork_and_watch_rm_rf(m, u, l)
                .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to spawn cleaning task"))
        });
    match r {
        Ok(pid) => {
            m[u].swap_mut().control_pid = pid;
            swap_set_state(m, u, SwapState::Cleaning);
            Ok(())
        }
        Err(e) => {
            m[u].swap_mut().clean_result = SwapResult::FailureResources;
            swap_drop_timer(m, u);
            Err(e)
        }
    }
}

fn swap_can_clean(m: &mut Manager, u: UnitIdx) -> Result<ExecCleanMask> {
    Ok(exec_context_get_clean_mask(m[u].exec()))
}

fn swap_test_startable(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    // It is already being started.
    if m[u].swap().state == SwapState::Activating {
        return Ok(false);
    }
    unit_test_start_limit(m, u)
        .inspect_err(|_| swap_enter_dead(m, u, SwapResult::FailureStartLimitHit))?;
    Ok(true)
}

/// -1 if neither the kernel nor the unit file knows better.
pub fn swap_get_priority(s: &Swap) -> i32 {
    let from_kernel = s.from_proc_swaps.then_some(&s.parameters_proc_swaps);
    let from_fragment = s.from_fragment.then_some(&s.parameters_fragment);
    [from_kernel, from_fragment]
        .into_iter()
        .flatten()
        .find(|p| p.priority_set)
        .map_or(-1, |p| p.priority)
}

pub fn swap_get_options(s: &Swap) -> Option<&str> {
    if s.from_fragment {
        s.parameters_fragment.options.as_deref()
    } else {
        None
    }
}

pub static SWAP_VTABLE: UnitVTable = UnitVTable {
    private_section: Some("Swap"),
    can_fail: true,
    track_orphaned: true,
    init: Some(swap_init),
    done: Some(swap_done),
    coldplug: Some(swap_coldplug),
    dump: Some(swap_dump),
    start: Some(swap_start),
    stop: Some(swap_stop),
    clean: Some(swap_clean),
    can_clean: Some(swap_can_clean),
    get_timeout: Some(swap_get_timeout),
    serialize: Some(swap_serialize),
    deserialize_item: Some(swap_deserialize_item),
    may_gc: Some(swap_may_gc),
    is_extrinsic: Some(swap_is_extrinsic),
    sigchld_event: Some(swap_sigchld_event),
    reset_failed: Some(swap_reset_failed),
    notify_handoff_timestamp: Some(swap_handoff_timestamp),
    control_pid: Some(|m, u| Some(&m[u].swap().control_pid)),
    bus_set_property: Some(bus_swap_set_property),
    bus_commit_properties: Some(bus_swap_commit_properties),
    following: Some(swap_following),
    following_set: Some(same_devnode_others),
    enumerate: Some(swap_enumerate),
    shutdown: Some(swap_shutdown),
    supported: Some(swap_supported),
    test_startable: Some(swap_test_startable),
    notify_plymouth: true,
    status_message_formats: UnitStatusMessageFormats {
        starting: Some("Activating swap {}..."),
        stopping: Some("Deactivating swap {}..."),
        finished_start_job: &[
            (JobResult::Done, "Activated swap {}."),
            (JobResult::Failed, "Failed to activate swap {}."),
            (JobResult::Timeout, "Timed out activating swap {}."),
        ],
        finished_stop_job: &[
            (JobResult::Done, "Deactivated swap {}."),
            (JobResult::Failed, "Failed deactivating swap {}."),
            (JobResult::Timeout, "Timed out deactivating swap {}."),
        ],
        ..UnitStatusMessageFormats::DEFAULT
    },
    ..UnitVTable::base(
        &["Unit", "Swap", "Install"],
        || UnitKind::Swap(Box::default()),
        swap_load,
        |m, u| state_translation(m[u].swap().state),
        |m, u| m[u].swap().state.as_str(),
    )
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_swaps() {
        let header = "Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n";
        assert!(parse_proc_swaps(header).is_empty());
        let text = format!(
            "{header}/dev/zram0                              partition\t8388604\t\t0\t\t100\n\
             /swap\\040file                           file\t\t1024\t\t0\t\t-2\n"
        );
        assert_eq!(
            parse_proc_swaps(&text),
            [Some(("/dev/zram0", 100)), Some(("/swap\\040file", -2))]
        );
        assert_eq!(
            parse_proc_swaps(&format!("{header}/dev/sda partition 1 0 high\n")),
            [None]
        );
    }
}
