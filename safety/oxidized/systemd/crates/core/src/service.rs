//! `src/core/service.c`: starts the processes of a service, keeps track of them, and stops them.
//!
//! The implementation is in the submodules, all of which work on the state machine that
//! [`Service::state`] is about: `enter` has the transitions, `events` what triggers them.

mod enter;
mod events;
mod fd_store;
mod load;
mod main_pid;
mod mount_image;
mod notify;
mod serialize;
mod spawn;

use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::rc::Rc;

use bitflags::bitflags;
use sd_basic::async_util::asynchronous_close;
use sd_basic::chase::{ChaseFlags, chase, chaseat};
use sd_basic::errno::{errno_is_not_supported, errno_is_privilege};
use sd_basic::exit_status::ExitStatusSet;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::open_file::OpenFile;
use sd_basic::pidref::{PidRef, pidref_is_set};
use sd_basic::process_util::pidref_is_unwaited;
use sd_basic::random_util::random_u64_range;
use sd_basic::selinux_util::{
    mac_selinux_enforcing, mac_selinux_get_create_label_from_exe, mac_selinux_use,
};
use sd_basic::socket_util::getpeername_pretty;
use sd_basic::time::{DualTimestamp, USEC_INFINITY, USEC_PER_SEC, Usec, format_timespan, usec_add};
use sd_basic::unit_def::{
    FreezerState, NotifyAccess, ServiceState, UnitActiveState, UnitDependency, UnitLoadState,
};
use sd_basic::{Errno, Result, string_table};
use sd_event::{Fired, SourceId};

use self::enter::*;
use self::events::*;
use self::fd_store::*;
pub use self::fd_store::{service_add_fd_store, service_propagate_fd_store_mapping_upstream};
use self::load::*;
use self::main_pid::*;
use self::notify::*;
use self::serialize::*;
use self::spawn::*;
use crate::cgroup::{
    FreezerAction, unit_cgroup_disable_all_controllers, unit_cgroup_freezer_action,
    unit_prune_cgroup,
};
use crate::dbus::bus_slot_unref;
use crate::dbus_service::{bus_service_commit_properties, bus_service_set_property};
use crate::dbus_unit::bus_unit_send_pending_change_signal;
use crate::execute::{
    ExecCleanMask, ExecCommand, ExecKeyringMode, ExecPreserveMode, ExecStatus,
    exec_context_get_clean_directories, exec_context_get_clean_mask,
    exec_context_may_touch_console, exec_runtime_free,
};
use crate::job::{JobResult, JobType};
use crate::manager::Manager;
use crate::path::PathSpec;
use crate::socket::{SocketPeer, socket_acquire_peer, socket_connection_unref};
use crate::unit::{
    OomPolicy, RefField, UnitDependencyMask, UnitIdx, UnitKind, UnitStatusMessageFormats,
    UnitVTable, unit_add_two_dependencies, unit_arm_timer, unit_destroy_runtime_data,
    unit_fork_and_watch_rm_rf, unit_notify, unit_ref_set, unit_ref_unset, unit_set_description,
    unit_setup_exec_runtime, unit_test_start_limit, unit_unwatch_all_pids, unit_unwatch_bus_name,
    unit_unwatch_pidref_done, unit_watch_pidref, unit_will_restart_default,
};

/// How long a service of Type=dbus may be without its name.
const SERVICE_BUS_NAME_GRACE_USEC: Usec = 2 * USEC_PER_SEC;

const AUDIT_SERVICE_START: i32 = 1130;
const AUDIT_SERVICE_STOP: i32 = 1131;

pub const SERVICE_FDSTORE_MAPPING_FDNAME: &str = "systemd-fdstore-mapping";
pub const SERVICE_FDSTORE_SUB_FDNAME_PREFIX: &str = "sub-fdstore-";

string_table! {
    pub enum ServiceRestart {
        No = "no",
        OnSuccess = "on-success",
        OnFailure = "on-failure",
        OnAbnormal = "on-abnormal",
        OnWatchdog = "on-watchdog",
        OnAbort = "on-abort",
        Always = "always",
    }
}

string_table! {
    pub enum ServiceType {
        Simple = "simple",
        Forking = "forking",
        Oneshot = "oneshot",
        Dbus = "dbus",
        Notify = "notify",
        NotifyReload = "notify-reload",
        Idle = "idle",
        Exec = "exec",
    }
}

string_table! {
    pub enum ServiceExitType {
        Main = "main",
        Cgroup = "cgroup",
    }
}

string_table! {
    pub enum ServiceExecCommand {
        Condition = "ExecCondition",
        StartPre = "ExecStartPre",
        Start = "ExecStart",
        StartPost = "ExecStartPost",
        Reload = "ExecReload",
        ReloadPost = "ExecReloadPost",
        Stop = "ExecStop",
        StopPost = "ExecStopPost",
    }
}

string_table! {
    pub enum NotifyState {
        Ready = "ready",
        Reloading = "reloading",
        ReloadReady = "reload-ready",
        Stopping = "stopping",
    }
}

string_table! {
    pub enum ServiceResult {
        Success = "success",
        FailureResources = "resources",
        FailureProtocol = "protocol",
        FailureTimeout = "timeout",
        FailureExitCode = "exit-code",
        FailureSignal = "signal",
        FailureCoreDump = "core-dump",
        FailureWatchdog = "watchdog",
        FailureStartLimitHit = "start-limit-hit",
        FailureOomKill = "oom-kill",
        SkipCondition = "exec-condition",
    }
}

string_table! {
    pub enum ServiceTimeoutFailureMode {
        Terminate = "terminate",
        Abort = "abort",
        Kill = "kill",
    }
}

string_table! {
    pub enum ServiceRestartMode {
        Normal = "normal",
        Direct = "direct",
        Debug = "debug",
    }
}

bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct ServiceRefreshOnReload: u32 {
        const EXTENSIONS = 1 << 0;
        const CREDENTIALS = 1 << 1;
    }
}

pub const SERVICE_REFRESH_ON_RELOAD_DEFAULT: ServiceRefreshOnReload =
    ServiceRefreshOnReload::EXTENSIONS;

pub struct ServiceFdStore {
    pub fd: OwnedFd,
    pub fdname: String,
    pub event_source: Option<SourceId>,
    pub do_poll: bool,
    /// The number it was passed to the supervisor of the manager under, or 0.
    pub index: u64,
}

pub struct ServiceExtraFd {
    pub fd: OwnedFd,
    pub fdname: String,
}

/// A `*const ExecCommand` of upstream: the list and the position in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandRef {
    pub list: ServiceExecCommand,
    pub index: usize,
}

pub struct Service {
    /// `None` if there is no Type=. Loading the unit then derives one.
    pub kind: Option<ServiceType>,
    pub exit_type: ServiceExitType,
    pub restart: ServiceRestart,
    pub restart_mode: ServiceRestartMode,
    pub restart_prevent_status: ExitStatusSet,
    pub restart_force_status: ExitStatusSet,
    pub success_status: ExitStatusSet,

    pub pid_file: Option<String>,

    /// Restarts since the last explicit start.
    pub n_restarts: u32,
    pub restart_steps: u32,
    pub restart_usec: Usec,
    pub restart_max_delay_usec: Usec,
    pub restart_randomized_delay_usec: Usec,
    pub restart_randomized_delay_chosen_usec: Usec,
    pub timeout_start_usec: Usec,
    pub timeout_stop_usec: Usec,
    pub timeout_abort_usec: Usec,
    pub timeout_abort_set: bool,
    pub runtime_max_usec: Usec,
    pub runtime_rand_extra_usec: Usec,
    pub revalidate_runtime_begin_usec: Usec,
    pub timeout_start_failure_mode: ServiceTimeoutFailureMode,
    pub timeout_stop_failure_mode: ServiceTimeoutFailureMode,

    pub watchdog_timestamp: DualTimestamp,
    /// What the unit file asks for.
    pub watchdog_usec: Usec,
    /// The former at the time the service was started.
    pub watchdog_original_usec: Usec,
    /// What the service asked for with `WATCHDOG_USEC=`.
    pub watchdog_override_usec: Usec,
    pub watchdog_override_enable: bool,
    pub watchdog_event_source: Option<SourceId>,

    pub state: ServiceState,
    pub deserialized_state: ServiceState,

    /// Of the main process, also if it was not started by one of our commands.
    pub main_exec_status: ExecStatus,

    pub exec_command: [Vec<ExecCommand>; ServiceExecCommand::COUNT],

    pub main_command: Option<CommandRef>,
    pub control_command: Option<CommandRef>,
    /// Survives `control_command` during deserialization.
    pub control_command_id: Option<ServiceExecCommand>,

    pub main_pid: PidRef,
    pub control_pid: PidRef,

    /// Of the connection, for Accept=yes.
    pub socket_fd: Option<OwnedFd>,
    pub socket_peer: Option<Rc<SocketPeer>>,
    /// Tracked, see [`crate::unit::unit_ref_set`].
    pub accept_socket: Option<UnitIdx>,
    pub socket_fd_selinux_context_net: bool,

    pub permissions_start_only: bool,
    pub root_directory_start_only: bool,
    pub remain_after_exit: bool,
    pub guess_main_pid: bool,

    pub result: ServiceResult,
    pub reload_result: ServiceResult,
    pub live_mount_result: ServiceResult,
    pub clean_result: ServiceResult,

    pub main_pid_known: bool,
    /// Not our child.
    pub main_pid_alien: bool,
    pub bus_name_good: bool,
    pub forbid_restart: bool,
    /// Whether TimeoutStartSec= was used, which Type=oneshot asks for.
    pub start_timeout_defined: bool,
    pub exec_fd_hot: bool,

    pub bus_name: Option<String>,
    pub bus_name_grace_event_source: Option<SourceId>,

    pub status_text: Option<String>,
    pub status_bus_error: Option<String>,
    pub status_varlink_error: Option<String>,
    pub status_errno: i32,

    pub timer_event_source: Option<SourceId>,
    pub pid_file_pathspec: Option<PathSpec>,

    pub notify_access: NotifyAccess,
    pub notify_access_override: Option<NotifyAccess>,
    /// `None` until the service sent one.
    pub notify_state: Option<NotifyState>,

    /// The outstanding GetConnectionUnixProcessID() call.
    pub bus_name_pid_lookup_slot: Option<crate::dbus::BusSlot>,

    pub exec_fd_event_source: Option<SourceId>,

    pub fd_store: Vec<ServiceFdStore>,
    pub n_fd_store_max: u32,
    pub fd_store_preserve_mode: ExecPreserveMode,

    pub luo_sessions: Vec<String>,

    pub stdin_fd: Option<OwnedFd>,
    pub stdout_fd: Option<OwnedFd>,
    pub stderr_fd: Option<OwnedFd>,
    pub root_directory_fd: Option<OwnedFd>,

    pub extra_fds: Vec<ServiceExtraFd>,
    pub open_files: Vec<OpenFile>,

    pub reload_signal: i32,
    pub reload_begin_usec: Usec,
    pub refresh_on_reload_set: bool,
    pub refresh_on_reload_flags: ServiceRefreshOnReload,
    pub refreshed_mask: ServiceRefreshOnReload,

    pub oom_policy: Option<OomPolicy>,

    pub usb_function_descriptors: Option<String>,
    pub usb_function_strings: Option<String>,

    /// The D-Bus call that asked for a mount into the running service.
    pub mount_request: Option<sd_bus::Message>,
}

impl Service {
    pub fn timeout_abort_usec(&self) -> Usec {
        if self.timeout_abort_set {
            self.timeout_abort_usec
        } else {
            self.timeout_stop_usec
        }
    }

    /// `service_get_notify_access()`
    pub fn effective_notify_access(&self) -> NotifyAccess {
        self.notify_access_override.unwrap_or(self.notify_access)
    }

    /// `service_get_watchdog_usec()`
    pub fn effective_watchdog_usec(&self) -> Usec {
        if self.watchdog_override_enable {
            self.watchdog_override_usec
        } else {
            self.watchdog_original_usec
        }
    }

    fn has_command(&self, c: ServiceExecCommand) -> bool {
        !self.exec_command[c as usize].is_empty()
    }

    fn first_command(&self, list: ServiceExecCommand) -> Option<CommandRef> {
        self.has_command(list)
            .then_some(CommandRef { list, index: 0 })
    }

    fn next_command(&self, c: CommandRef) -> Option<CommandRef> {
        let index = c.index + 1;
        (index < self.exec_command[c.list as usize].len()).then_some(CommandRef { index, ..c })
    }

    pub fn command(&self, c: CommandRef) -> &ExecCommand {
        &self.exec_command[c.list as usize][c.index]
    }

    pub fn command_mut(&mut self, c: CommandRef) -> &mut ExecCommand {
        &mut self.exec_command[c.list as usize][c.index]
    }
}

impl Default for Service {
    fn default() -> Self {
        Self {
            kind: None,
            exit_type: ServiceExitType::Main,
            restart: ServiceRestart::No,
            restart_mode: ServiceRestartMode::Normal,
            restart_prevent_status: ExitStatusSet::default(),
            restart_force_status: ExitStatusSet::default(),
            success_status: ExitStatusSet::default(),
            pid_file: None,
            n_restarts: 0,
            restart_steps: 0,
            restart_usec: 0,
            restart_max_delay_usec: USEC_INFINITY,
            restart_randomized_delay_usec: 0,
            restart_randomized_delay_chosen_usec: 0,
            timeout_start_usec: 0,
            timeout_stop_usec: 0,
            timeout_abort_usec: 0,
            timeout_abort_set: false,
            runtime_max_usec: USEC_INFINITY,
            runtime_rand_extra_usec: 0,
            revalidate_runtime_begin_usec: USEC_INFINITY,
            timeout_start_failure_mode: ServiceTimeoutFailureMode::Terminate,
            timeout_stop_failure_mode: ServiceTimeoutFailureMode::Terminate,
            watchdog_timestamp: DualTimestamp::NULL,
            watchdog_usec: 0,
            watchdog_original_usec: USEC_INFINITY,
            watchdog_override_usec: 0,
            watchdog_override_enable: false,
            watchdog_event_source: None,
            state: ServiceState::Dead,
            deserialized_state: ServiceState::Dead,
            main_exec_status: ExecStatus::default(),
            exec_command: Default::default(),
            main_command: None,
            control_command: None,
            control_command_id: None,
            main_pid: PidRef::NULL,
            control_pid: PidRef::NULL,
            socket_fd: None,
            socket_peer: None,
            accept_socket: None,
            socket_fd_selinux_context_net: false,
            permissions_start_only: false,
            root_directory_start_only: false,
            remain_after_exit: false,
            guess_main_pid: true,
            result: ServiceResult::Success,
            reload_result: ServiceResult::Success,
            live_mount_result: ServiceResult::Success,
            clean_result: ServiceResult::Success,
            main_pid_known: false,
            main_pid_alien: false,
            bus_name_good: false,
            forbid_restart: false,
            start_timeout_defined: false,
            exec_fd_hot: false,
            bus_name: None,
            bus_name_grace_event_source: None,
            status_text: None,
            status_bus_error: None,
            status_varlink_error: None,
            status_errno: 0,
            timer_event_source: None,
            pid_file_pathspec: None,
            notify_access: NotifyAccess::None,
            notify_access_override: None,
            notify_state: None,
            bus_name_pid_lookup_slot: None,
            exec_fd_event_source: None,
            fd_store: Vec::new(),
            n_fd_store_max: 0,
            fd_store_preserve_mode: ExecPreserveMode::Restart,
            luo_sessions: Vec::new(),
            stdin_fd: None,
            stdout_fd: None,
            stderr_fd: None,
            root_directory_fd: None,
            extra_fds: Vec::new(),
            open_files: Vec::new(),
            reload_signal: libc::SIGHUP,
            reload_begin_usec: USEC_INFINITY,
            refresh_on_reload_set: false,
            refresh_on_reload_flags: ServiceRefreshOnReload::empty(),
            refreshed_mask: ServiceRefreshOnReload::empty(),
            oom_policy: None,
            usb_function_descriptors: None,
            usb_function_strings: None,
            mount_request: None,
        }
    }
}

const fn state_with_main_process(state: ServiceState) -> bool {
    use ServiceState::*;
    matches!(
        state,
        Start
            | StartPost
            | Running
            | RunningRevalidating
            | RefreshExtensions
            | RefreshCredentials
            | Reload
            | ReloadSignal
            | ReloadNotify
            | ReloadPost
            | Mounting
            | Stop
            | StopWatchdog
            | StopSigterm
            | StopSigkill
            | StopPost
            | FinalWatchdog
            | FinalSigterm
            | FinalSigkill
    )
}

const fn state_with_control_process(state: ServiceState) -> bool {
    use ServiceState::*;
    matches!(
        state,
        Condition
            | StartPre
            | Start
            | StartPost
            | RefreshExtensions
            | RefreshCredentials
            | Reload
            | ReloadPost
            | Mounting
            | Stop
            | StopWatchdog
            | StopSigterm
            | StopSigkill
            | StopPost
            | FinalWatchdog
            | FinalSigterm
            | FinalSigkill
            | Cleaning
    )
}

const fn state_with_watchdog(state: ServiceState) -> bool {
    use ServiceState::*;
    matches!(
        state,
        StartPost
            | Running
            | RunningRevalidating
            | RefreshExtensions
            | RefreshCredentials
            | Reload
            | ReloadSignal
            | ReloadNotify
            | ReloadPost
            | Mounting
    )
}

fn state_translation(kind: Option<ServiceType>, state: ServiceState) -> UnitActiveState {
    use ServiceState::*;
    match state {
        // Type=idle must not delay other jobs, so it is active as soon as we work on it.
        Condition | StartPre | Start | StartPost if kind == Some(ServiceType::Idle) => {
            UnitActiveState::Active
        }
        Condition | StartPre | Start | StartPost | AutoRestart | AutoRestartQueued => {
            UnitActiveState::Activating
        }
        Running | RunningRevalidating | Exited => UnitActiveState::Active,
        RefreshExtensions | RefreshCredentials | Mounting => UnitActiveState::Refreshing,
        Reload | ReloadSignal | ReloadNotify | ReloadPost => UnitActiveState::Reloading,
        Stop | StopWatchdog | StopSigterm | StopSigkill | StopPost | FinalWatchdog
        | FinalSigterm | FinalSigkill => UnitActiveState::Deactivating,
        Dead | DeadBeforeAutoRestart | DeadResourcesPinned => UnitActiveState::Inactive,
        Failed | FailedBeforeAutoRestart => UnitActiveState::Failed,
        Cleaning => UnitActiveState::Maintenance,
    }
}

fn service_init(m: &mut Manager, u: UnitIdx) {
    let d = &m.defaults;
    let (start, stop, abort, abort_set, restart) = (
        d.timeout_start_usec,
        d.timeout_stop_usec,
        d.timeout_abort_usec,
        d.timeout_abort_set,
        d.restart_usec,
    );
    let keyring_mode = if m.is_system() {
        ExecKeyringMode::Private
    } else {
        ExecKeyringMode::Inherit
    };

    let s = m[u].service_mut();
    s.timeout_start_usec = start;
    s.timeout_stop_usec = stop;
    s.timeout_abort_usec = abort;
    s.timeout_abort_set = abort_set;
    s.restart_usec = restart;
    m[u].exec_mut().keyring_mode = keyring_mode;
}

fn close_asynchronously(fd: Option<OwnedFd>) {
    if let Some(fd) = fd {
        asynchronous_close(fd);
    }
}

/// Turns off the event source in the field.
fn service_drop_source(
    m: &mut Manager,
    u: UnitIdx,
    field: fn(&mut Service) -> &mut Option<SourceId>,
) {
    let mut source = field(m[u].service_mut()).take();
    m.event.drop_source(&mut source);
}

fn service_unwatch_control_pid(m: &mut Manager, u: UnitIdx) {
    let pid = m[u].service_mut().control_pid.take();
    unit_unwatch_pidref_done(m, u, &pid);
}

fn service_unwatch_main_pid(m: &mut Manager, u: UnitIdx) {
    let pid = m[u].service_mut().main_pid.take();
    unit_unwatch_pidref_done(m, u, &pid);
}

/// Undoes [`service_set_socket_fd`].
pub fn service_release_socket_fd(m: &mut Manager, u: UnitIdx) {
    let s = m[u].service();
    if s.socket_fd.is_none() && s.accept_socket.is_none() && s.socket_peer.is_none() {
        return;
    }
    log_unit_debug!(m, u, "Closing connection socket.");

    close_asynchronously(m[u].service_mut().socket_fd.take());
    if let Some(socket) = m[u].service().accept_socket {
        socket_connection_unref(m, socket);
        unit_ref_unset(m, u, RefField::ServiceAcceptSocket);
    }
    m[u].service_mut().socket_peer = None;
}

#[expect(
    clippy::cast_precision_loss,
    reason = "C uses long double, but f64 has every microsecond up to 285 years as well"
)]
pub fn service_restart_usec_next(s: &Service) -> Usec {
    // `n_restarts` only counts the coming restart once its job is enqueued.
    let n_restarts_next = s.n_restarts + u32::from(s.state != ServiceState::AutoRestartQueued);

    if n_restarts_next <= 1
        || s.restart_steps == 0
        || s.restart_usec == 0
        || s.restart_max_delay_usec == USEC_INFINITY
        || s.restart_usec >= s.restart_max_delay_usec
    {
        return s.restart_usec;
    }
    if n_restarts_next > s.restart_steps {
        return s.restart_max_delay_usec;
    }

    // r_i / r_0 = (r_n / r_0) ^ (i / n), with r_0 the first delay, r_n the maximum, n the number of
    // steps and i the index of this one.
    let ratio = s.restart_max_delay_usec as f64 / s.restart_usec as f64;
    let usec = s.restart_usec as f64
        * ratio.powf(f64::from(n_restarts_next - 1) / f64::from(s.restart_steps));
    // Upstream truncates a long double. Do not lose one if only the precision of ours is to blame.
    let nearest = usec.round();
    (if (usec - nearest).abs() < usec * 1e-14 {
        nearest
    } else {
        usec
    }) as Usec
}

/// Both for the timer and to find out when it would have elapsed after a reload.
fn service_restart_usec_next_jittered(s: &Service) -> Usec {
    usec_add(
        service_restart_usec_next(s),
        s.restart_randomized_delay_chosen_usec,
    )
}

fn service_release_extra_fds(m: &mut Manager, u: UnitIdx) {
    if m[u].service().extra_fds.is_empty() {
        return;
    }
    log_unit_debug!(m, u, "Releasing extra file descriptors.");
    for extra in std::mem::take(&mut m[u].service_mut().extra_fds) {
        asynchronous_close(extra.fd);
    }
}

fn service_release_stdio_fd(m: &mut Manager, u: UnitIdx) {
    let s = m[u].service();
    if s.stdin_fd.is_none() && s.stdout_fd.is_none() && s.stderr_fd.is_none() {
        return;
    }
    log_unit_debug!(m, u, "Releasing stdin/stdout/stderr file descriptors.");
    let s = m[u].service_mut();
    close_asynchronously(s.stdin_fd.take());
    close_asynchronously(s.stdout_fd.take());
    close_asynchronously(s.stderr_fd.take());
}

/// Lets go of everything that others know of. The memory goes with the unit.
fn service_done(m: &mut Manager, u: UnitIdx) {
    let runtime = m[u].exec_runtime.take();
    exec_runtime_free(runtime);

    service_unwatch_main_pid(m, u);
    service_unwatch_control_pid(m, u);
    service_unwatch_pid_file(m, u);

    if let Some(name) = m[u].service_mut().bus_name.take() {
        unit_unwatch_bus_name(m, u, &name);
    }

    service_stop_watchdog(m, u);

    service_drop_source(m, u, |s| &mut s.timer_event_source);
    service_drop_source(m, u, |s| &mut s.bus_name_grace_event_source);
    service_drop_source(m, u, |s| &mut s.exec_fd_event_source);

    let mut slot = m[u].service_mut().bus_name_pid_lookup_slot.take();
    bus_slot_unref(m, &mut slot);

    service_release_socket_fd(m, u);
    service_release_stdio_fd(m, u);
    service_release_fd_store(m, u);
    service_release_extra_fds(m, u);
    close_asynchronously(m[u].service_mut().root_directory_fd.take());

    m[u].service_mut().mount_request = None;
}

fn service_running_timeout(m: &Manager, u: UnitIdx) -> Usec {
    let s = m[u].service();
    let mut delta = 0;
    if s.runtime_rand_extra_usec != 0 {
        delta = random_u64_range(s.runtime_rand_extra_usec);
        log_unit_debug!(
            m,
            u,
            "Adding delta of {} sec to timeout",
            format_timespan(delta, USEC_PER_SEC)
        );
    }
    usec_add(
        usec_add(m[u].active_enter_timestamp.monotonic, s.runtime_max_usec),
        delta,
    )
}

fn service_arm_timer(m: &mut Manager, u: UnitIdx, relative: bool, usec: Usec) -> Result {
    let handler = Rc::new(move |m: &mut Manager, _: SourceId, _: Fired| {
        service_dispatch_timer(m, u);
        Ok(())
    });
    let source = m[u].service().timer_event_source;
    m[u].service_mut().timer_event_source = unit_arm_timer(m, source, relative, usec, handler)?;
    Ok(())
}

fn service_arm_bus_name_grace_timer(m: &mut Manager, u: UnitIdx) -> Result {
    let handler = Rc::new(move |m: &mut Manager, _: SourceId, _: Fired| {
        service_dispatch_bus_name_grace(m, u);
        Ok(())
    });
    let source = m[u].service().bus_name_grace_event_source;
    m[u].service_mut().bus_name_grace_event_source =
        unit_arm_timer(m, source, true, SERVICE_BUS_NAME_GRACE_USEC, handler)?;
    Ok(())
}

fn service_set_state(m: &mut Manager, u: UnitIdx, state: ServiceState) {
    use ServiceState::*;

    let old_state = m[u].service().state;
    if old_state != state {
        bus_unit_send_pending_change_signal(m, u, false);
    }
    m[u].service_mut().state = state;

    service_unwatch_pid_file(m, u);

    if !matches!(
        state,
        Condition
            | StartPre
            | Start
            | StartPost
            | Running
            | RefreshExtensions
            | RefreshCredentials
            | Reload
            | ReloadSignal
            | ReloadNotify
            | ReloadPost
            | Mounting
            | Stop
            | StopWatchdog
            | StopSigterm
            | StopSigkill
            | StopPost
            | FinalWatchdog
            | FinalSigterm
            | FinalSigkill
            | AutoRestart
            | Cleaning
    ) {
        service_drop_source(m, u, |s| &mut s.timer_event_source);
    }

    if state != RunningRevalidating {
        service_drop_source(m, u, |s| &mut s.bus_name_grace_event_source);
    }

    if !state_with_main_process(state) {
        service_unwatch_main_pid(m, u);
        m[u].service_mut().main_command = None;
    }

    if !state_with_control_process(state) {
        service_unwatch_control_pid(m, u);
        let s = m[u].service_mut();
        s.control_command = None;
        s.control_command_id = None;
    }

    if matches!(
        state,
        Dead | Failed
            | DeadBeforeAutoRestart
            | FailedBeforeAutoRestart
            | AutoRestart
            | AutoRestartQueued
            | DeadResourcesPinned
    ) {
        unit_unwatch_all_pids(m, u);
    }

    if state != Start {
        service_drop_source(m, u, |s| &mut s.exec_fd_event_source);
    }

    if !state_with_watchdog(state) {
        service_stop_watchdog(m, u);
    }

    if state != Mounting {
        m[u].service_mut().mount_request = None;
    }

    if state == Exited && !m.is_reloading() {
        // unit_notify() only trims the cgroup of inactive units.
        unit_prune_cgroup(m, u);

        // Without commands to come nobody needs the runtime data anymore, e.g. the mount with the
        // credentials.
        let has_later_commands = [
            ServiceExecCommand::Reload,
            ServiceExecCommand::ReloadPost,
            ServiceExecCommand::Stop,
            ServiceExecCommand::StopPost,
        ]
        .into_iter()
        .any(|c| m[u].service().has_command(c));
        if !has_later_commands {
            unit_destroy_runtime_data(m, u, false);
        }
    }

    if old_state != state {
        log_unit_debug!(m, u, "Changed {old_state} -> {state}");
    }

    let kind = m[u].service().kind;
    let reload_success = m[u].service().reload_result == ServiceResult::Success;
    unit_notify(
        m,
        u,
        state_translation(kind, old_state),
        state_translation(kind, state),
        reload_success,
    );
}

fn service_coldplug_timeout(m: &Manager, u: UnitIdx) -> Usec {
    use ServiceState::*;
    let s = m[u].service();
    let since_state_change = |usec| usec_add(m[u].state_change_timestamp.monotonic, usec);
    match s.deserialized_state {
        Condition | StartPre | Start | StartPost | RefreshExtensions | RefreshCredentials
        | Reload | ReloadSignal | ReloadNotify | ReloadPost | Mounting => {
            since_state_change(s.timeout_start_usec)
        }
        Running => service_running_timeout(m, u),
        Stop | StopSigterm | StopSigkill | StopPost | FinalSigterm | FinalSigkill => {
            since_state_change(s.timeout_stop_usec)
        }
        StopWatchdog | FinalWatchdog => since_state_change(s.timeout_abort_usec()),
        AutoRestart => usec_add(
            m[u].inactive_enter_timestamp.monotonic,
            service_restart_usec_next_jittered(s),
        ),
        Cleaning => since_state_change(m[u].exec().timeout_clean_usec),
        _ => USEC_INFINITY,
    }
}

fn service_coldplug(m: &mut Manager, u: UnitIdx) -> Result {
    use ServiceState::*;

    let s = m[u].service();
    // The latter if descriptors were added to the store before.
    debug_assert!(
        matches!(s.state, Dead | DeadResourcesPinned),
        "coldplug of a service that is {}",
        s.state
    );
    let state = s.deserialized_state;
    if state == s.state {
        return Ok(());
    }

    let timeout = service_coldplug_timeout(m, u);
    service_arm_timer(m, u, false, timeout)?;
    if state == RunningRevalidating {
        service_arm_bus_name_grace_timer(m, u)?;
    }

    for (pid, has_process) in [
        (
            m[u].service().main_pid.clone(),
            state_with_main_process(state),
        ),
        (
            m[u].service().control_pid.clone(),
            state_with_control_process(state),
        ),
    ] {
        if pidref_is_set(&pid) && pidref_is_unwaited(&pid) == Ok(true) && has_process {
            unit_watch_pidref(m, u, &pid, false)?;
        }
    }

    if !matches!(
        state,
        Dead | Failed
            | DeadBeforeAutoRestart
            | FailedBeforeAutoRestart
            | AutoRestart
            | AutoRestartQueued
            | Cleaning
            | DeadResourcesPinned
    ) {
        let _ = unit_setup_exec_runtime(m, u);
    }

    if state_with_watchdog(state) && m[u].freezer_state.objective() == FreezerState::Running {
        service_start_watchdog(m, u);
    }

    let s = m[u].service();
    if let Some(socket) = s.accept_socket
        && let Some(fd) = s.socket_fd.as_ref().map(|fd| fd.as_raw_fd())
        && m[socket].socket().max_connections_per_source > 0
        && let Ok(Some(peer)) = socket_acquire_peer(m, socket, fd)
    {
        m[u].service_mut().socket_peer = Some(peer);
    }

    service_set_state(m, u, state);
    Ok(())
}

fn service_will_restart(m: &Manager, u: UnitIdx) -> bool {
    use ServiceState::*;
    matches!(
        m[u].service().state,
        DeadBeforeAutoRestart | FailedBeforeAutoRestart | AutoRestart | AutoRestartQueued
    ) || unit_will_restart_default(m, u)
}

fn service_may_gc(m: &mut Manager, u: UnitIdx) -> bool {
    let m = &*m;
    // unit_may_gc() has checked the cgroup, but these can have moved out of it.
    if main_pid_good(m, u) == Ok(true) || control_pid_good(m, u) {
        return false;
    }
    // Neither with a restart ahead, nor with descriptors in store for the next start.
    matches!(
        m[u].service().state,
        ServiceState::Dead | ServiceState::Failed
    )
}

fn service_can_reload(m: &mut Manager, u: UnitIdx) -> bool {
    let m = &*m;
    let s = m[u].service();
    s.has_command(ServiceExecCommand::Reload)
        || s.kind == Some(ServiceType::NotifyReload)
        || (s.refresh_on_reload_set
            && (service_get_effective_reload_extensions(m, u)
                || service_get_effective_reload_credentials(m, u)))
}

fn service_get_timeout(m: &Manager, u: UnitIdx) -> Result<Usec> {
    m[u].service()
        .timer_event_source
        .map_or(Ok(USEC_INFINITY), |source| m.event.time(source))
}

/// Takes over the connection for an instance of an Accept=yes socket.
pub fn service_set_socket_fd(
    m: &mut Manager,
    u: UnitIdx,
    fd: OwnedFd,
    socket: UnitIdx,
    peer: Option<Rc<SocketPeer>>,
    selinux_context_net: bool,
) -> Result {
    if m[u].load_state != UnitLoadState::Loaded {
        return Err(Errno::EINVAL);
    }
    let s = m[u].service();
    if s.socket_fd.is_some() {
        return Err(Errno::EBUSY);
    }
    debug_assert!(
        s.socket_peer.is_none(),
        "a service without a connection has a peer"
    );
    if !matches!(
        s.state,
        ServiceState::Dead | ServiceState::DeadResourcesPinned
    ) {
        return Err(Errno::EAGAIN);
    }

    if let Ok(peer_text) = getpeername_pretty(fd.as_fd(), true) {
        let description = match &m[u].description {
            Some(d) => format!("{d} ({peer_text})"),
            None => peer_text,
        };
        unit_set_description(m, u, &description);
    }

    unit_add_two_dependencies(
        m,
        u,
        UnitDependency::After,
        UnitDependency::TriggeredBy,
        socket,
        false,
        UnitDependencyMask::IMPLICIT,
    )
    .map_err(|e| {
        log_unit_debug_errno!(
            m,
            u,
            e,
            "Failed to add After=/TriggeredBy= dependencies on socket unit"
        )
    })?;

    let s = m[u].service_mut();
    s.socket_fd = Some(fd);
    s.socket_peer = peer;
    s.socket_fd_selinux_context_net = selinux_context_net;
    unit_ref_set(m, u, RefField::ServiceAcceptSocket, socket);
    Ok(())
}

fn service_reset_failed(m: &mut Manager, u: UnitIdx) {
    if m[u].service().state == ServiceState::Failed {
        let state = service_determine_dead_state(m[u].service());
        service_set_state(m, u, state);
    }
    let s = m[u].service_mut();
    s.result = ServiceResult::Success;
    s.reload_result = ServiceResult::Success;
    s.live_mount_result = ServiceResult::Success;
    s.clean_result = ServiceResult::Success;
    s.n_restarts = 0;
}

fn service_main_pid(m: &Manager, u: UnitIdx) -> Option<(&PidRef, bool)> {
    let s = m[u].service();
    pidref_is_set(&s.main_pid).then_some((&s.main_pid, s.main_pid_alien))
}

fn service_control_pid(m: &Manager, u: UnitIdx) -> Option<&PidRef> {
    Some(&m[u].service().control_pid).filter(|pid| pidref_is_set(pid))
}

fn service_needs_console(m: &Manager, u: UnitIdx) -> bool {
    use ServiceState::*;
    // Unlike unit_needs_console() this is false for a service that exited, which counts as active.
    exec_context_may_touch_console(m[u].exec())
        && !matches!(
            m[u].service().state,
            Dead | Exited
                | Failed
                | DeadBeforeAutoRestart
                | FailedBeforeAutoRestart
                | DeadResourcesPinned
                | AutoRestart
                | AutoRestartQueued
                | Cleaning
        )
}

fn service_exit_status(m: &Manager, u: UnitIdx) -> Result<u8> {
    let status = &m[u].service().main_exec_status;
    if status.pid <= 0 || !status.exit_timestamp.is_set() {
        return Err(Errno::ENODATA);
    }
    if status.code != libc::CLD_EXITED {
        return Err(Errno::EBADE);
    }
    // The kernel only keeps this many bits of it.
    Ok(status.status as u8)
}

fn service_clean(m: &mut Manager, u: UnitIdx, mask: ExecCleanMask) -> Result {
    debug_assert!(!mask.is_empty(), "asked to clean nothing");
    let s = m[u].service();
    if !matches!(
        s.state,
        ServiceState::Dead | ServiceState::DeadResourcesPinned
    ) {
        return Err(Errno::EBUSY);
    }

    let paths = exec_context_get_clean_directories(m[u].exec(), &m.prefix, mask);
    let may_clean_fdstore =
        mask.contains(ExecCleanMask::FDSTORE) && (!s.fd_store.is_empty() || s.n_fd_store_max > 0);
    if paths.is_empty() && !may_clean_fdstore {
        return Err(Errno::EUNATCH);
    }

    if may_clean_fdstore {
        service_release_fd_store(m, u);
    }
    if paths.is_empty() {
        let s = m[u].service();
        if s.state == ServiceState::DeadResourcesPinned && s.fd_store.is_empty() {
            service_set_state(m, u, ServiceState::Dead);
        }
        return Ok(());
    }

    // Deleting files is slow, so a child process does it.
    service_unwatch_control_pid(m, u);
    let s = m[u].service_mut();
    s.clean_result = ServiceResult::Success;
    s.control_command = None;
    s.control_command_id = None;

    let r = service_fork_clean(m, u, paths);
    match r {
        Ok(()) => service_set_state(m, u, ServiceState::Cleaning),
        Err(_) => {
            m[u].service_mut().clean_result = ServiceResult::FailureResources;
            service_drop_source(m, u, |s| &mut s.timer_event_source);
        }
    }
    r
}

fn service_fork_clean(m: &mut Manager, u: UnitIdx, paths: Vec<String>) -> Result {
    let timeout = m[u].exec().timeout_clean_usec;
    service_arm_timer(m, u, true, timeout)
        .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to install timer"))?;

    unit_cgroup_disable_all_controllers(m, u);
    let pid = unit_fork_and_watch_rm_rf(m, u, paths)
        .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to spawn cleaning task"))?;
    m[u].service_mut().control_pid = pid;
    Ok(())
}

fn service_can_clean(m: &mut Manager, u: UnitIdx) -> Result<ExecCleanMask> {
    let mut mask = exec_context_get_clean_mask(m[u].exec());
    if m[u].service().n_fd_store_max > 0 {
        mask |= ExecCleanMask::FDSTORE;
    }
    Ok(mask)
}

fn service_finished_job(
    m: &Manager,
    u: UnitIdx,
    t: JobType,
    result: JobResult,
) -> Option<&'static str> {
    (t == JobType::Start
        && result == JobResult::Done
        && m[u].service().kind == Some(ServiceType::Oneshot))
    .then_some("Finished {}.")
}

fn service_test_startable(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    use ServiceState::*;
    // A start that is under way does not count. unit_start() has sorted out all other states.
    if matches!(
        m[u].service().state,
        Condition | StartPre | Start | StartPost
    ) {
        return Ok(false);
    }
    unit_test_start_limit(m, u)
        .inspect_err(|_| service_enter_dead(m, u, ServiceResult::FailureStartLimitHit, false))?;
    Ok(true)
}

/// The unit is dead and has no job.
fn service_release_resources(m: &mut Manager, u: UnitIdx) {
    // Not in the states on the way to a restart.
    if !matches!(
        m[u].service().state,
        ServiceState::Dead | ServiceState::Failed | ServiceState::DeadResourcesPinned
    ) {
        return;
    }
    log_unit_debug!(m, u, "Releasing resources...");

    service_release_socket_fd(m, u);
    service_release_stdio_fd(m, u);
    service_release_extra_fds(m, u);
    close_asynchronously(m[u].service_mut().root_directory_fd.take());

    let s = m[u].service();
    if matches!(
        s.fd_store_preserve_mode,
        ExecPreserveMode::No | ExecPreserveMode::Restart
    ) || (s.fd_store_preserve_mode == ExecPreserveMode::OnSuccess
        && s.state == ServiceState::Failed)
    {
        service_release_fd_store(m, u);
    }

    let s = m[u].service();
    if s.state == ServiceState::DeadResourcesPinned && s.fd_store.is_empty() {
        service_set_state(m, u, ServiceState::Dead);
    }
}

/// The label that the main program is executed with. `ENODATA` if there is none to be known.
pub fn service_determine_exec_selinux_label(m: &Manager, u: UnitIdx) -> Result<String> {
    if !mac_selinux_use() {
        return Err(Errno::ENODATA);
    }
    let c = m[u].exec();
    if let Some(label) = &c.selinux_context {
        return Ok(label.clone());
    }
    if c.root_image.is_some()
        || !c.extension_images.is_empty()
        || !c.extension_directories.is_empty()
        || c.root_mstack.is_some()
    {
        log_unit_debug!(
            m,
            u,
            "Service with RootImage=, ExtensionImages=, ExtensionDirectories= or RootMStack= set cannot determine socket SELinux label before activation, ignoring."
        );
        return Err(Errno::ENODATA);
    }

    let s = m[u].service();
    let command = s.exec_command[ServiceExecCommand::Start as usize]
        .first()
        .ok_or(Errno::ENODATA)?;
    let chased = if c.root_directory_as_fd {
        let root = s
            .root_directory_fd
            .as_ref()
            .ok_or(Errno::EBADF)
            .map(AsFd::as_fd);
        root.and_then(|fd| chaseat(fd, fd, &command.path, ChaseFlags::TRIGGER_AUTOFS))
    } else {
        chase(
            &command.path,
            c.root_directory.as_deref(),
            ChaseFlags::PREFIX_ROOT | ChaseFlags::TRIGGER_AUTOFS,
        )
    };
    let path = match chased {
        Ok(c) => c.path,
        Err(e) => {
            log_unit_debug_errno!(
                m,
                u,
                e,
                "Failed to resolve service binary '{}', ignoring",
                command.path
            );
            return Err(Errno::ENODATA);
        }
    };

    mac_selinux_get_create_label_from_exe(&path).map_err(|e| {
        if errno_is_not_supported(e) {
            log_unit_debug_errno!(
                m,
                u,
                e,
                "Reading SELinux label off binary '{path}' is not supported, ignoring"
            );
        } else if errno_is_privilege(e) {
            log_unit_debug_errno!(
                m,
                u,
                e,
                "Can't read SELinux label off binary '{path}', due to privileges, ignoring"
            );
        } else if mac_selinux_enforcing() {
            return log_unit_debug_errno!(
                m,
                u,
                e,
                "Failed to read SELinux label off binary '{path}'"
            );
        } else {
            log_unit_debug_errno!(
                m,
                u,
                e,
                "Failed to read SELinux label off binary '{path}', SELinux in permissive mode, ignoring"
            );
        }
        Errno::ENODATA
    })
}

fn service_freezer_action(m: &mut Manager, u: UnitIdx, action: FreezerAction) -> Result<bool> {
    let old_objective = m[u].freezer_state.objective();
    let r = unit_cgroup_freezer_action(m, u, action)?;
    let new_objective = m[u].freezer_state.objective();

    // Not decided by `r`, which is about whether the kernel still has something to do: if freezing is
    // aborted it does not, yet the watchdog has to start again.
    if old_objective != new_objective {
        if new_objective == FreezerState::Frozen {
            service_stop_watchdog(m, u);
        } else {
            service_reset_watchdog(m, u);
        }
    }
    Ok(r)
}

/// The name of the property with the flags, e.g. `ExecStartEx`.
pub fn service_exec_ex_command_to_string(c: ServiceExecCommand) -> &'static str {
    match c {
        ServiceExecCommand::Condition => "ExecConditionEx",
        ServiceExecCommand::StartPre => "ExecStartPreEx",
        ServiceExecCommand::Start => "ExecStartEx",
        ServiceExecCommand::StartPost => "ExecStartPostEx",
        ServiceExecCommand::Reload => "ExecReloadEx",
        ServiceExecCommand::ReloadPost => "ExecReloadPostEx",
        ServiceExecCommand::Stop => "ExecStopEx",
        ServiceExecCommand::StopPost => "ExecStopPostEx",
    }
}

const REFRESH_ON_RELOAD_NAMES: [(ServiceRefreshOnReload, &str); 2] = [
    (ServiceRefreshOnReload::EXTENSIONS, "extensions"),
    (ServiceRefreshOnReload::CREDENTIALS, "credentials"),
];

pub fn service_refresh_on_reload_flag_from_string(s: &str) -> Option<ServiceRefreshOnReload> {
    REFRESH_ON_RELOAD_NAMES
        .iter()
        .find(|(_, name)| *name == s)
        .map(|(flag, _)| *flag)
}

pub fn service_refresh_on_reload_from_string_many(s: &str) -> Result<ServiceRefreshOnReload> {
    let mut flags = ServiceRefreshOnReload::empty();
    let mut p = Some(s);
    while let Some(v) = extract_first_word(&mut p, None, ExtractFlags::empty())? {
        flags |= service_refresh_on_reload_flag_from_string(&v).ok_or(Errno::EINVAL)?;
    }
    Ok(flags)
}

pub fn service_refresh_on_reload_to_strv(flags: ServiceRefreshOnReload) -> Vec<String> {
    REFRESH_ON_RELOAD_NAMES
        .iter()
        .filter(|(f, _)| flags.contains(*f))
        .map(|(_, name)| (*name).to_owned())
        .collect()
}

pub static SERVICE_VTABLE: UnitVTable = UnitVTable {
    private_section: Some("Service"),
    can_transient: true,
    can_delegate: true,
    can_fail: true,
    can_set_managed_oom: true,
    notify_plymouth: true,
    track_orphaned: true,
    init: Some(service_init),
    done: Some(service_done),
    release_resources: Some(service_release_resources),
    coldplug: Some(service_coldplug),
    dump: Some(service_dump),
    start: Some(service_start),
    stop: Some(service_stop),
    reload: Some(service_reload),
    can_reload: Some(service_can_reload),
    clean: Some(service_clean),
    can_clean: Some(service_can_clean),
    live_mount: Some(service_live_mount),
    can_live_mount: Some(service_can_live_mount),
    freezer_action: Some(service_freezer_action),
    serialize: Some(service_serialize),
    deserialize_item: Some(service_deserialize_item),
    attach_external_fd_to_fdstore: Some(service_attach_external_fd_to_fdstore),
    will_restart: Some(service_will_restart),
    may_gc: Some(service_may_gc),
    sigchld_event: Some(service_sigchld_event),
    reset_failed: Some(service_reset_failed),
    notify_cgroup_empty: Some(service_notify_cgroup_empty_event),
    notify_cgroup_oom: Some(service_notify_cgroup_oom_event),
    notify_message: Some(service_notify_message),
    notify_handoff_timestamp: Some(service_handoff_timestamp),
    notify_pidref: Some(service_notify_pidref),
    main_pid: Some(service_main_pid),
    control_pid: Some(service_control_pid),
    bus_name_owner_change: Some(service_bus_name_owner_change),
    bus_set_property: Some(bus_service_set_property),
    bus_commit_properties: Some(bus_service_commit_properties),
    get_timeout: Some(service_get_timeout),
    get_timeout_start_usec: Some(|m, u| m[u].service().timeout_start_usec),
    needs_console: Some(service_needs_console),
    exit_status: Some(service_exit_status),
    status_text: Some(|m, u| m[u].service().status_text.as_deref()),
    status_message_formats: UnitStatusMessageFormats {
        finished_job: Some(service_finished_job),
        ..UnitStatusMessageFormats::DEFAULT
    },
    test_startable: Some(service_test_startable),
    audit_start_message_type: AUDIT_SERVICE_START,
    audit_stop_message_type: AUDIT_SERVICE_STOP,
    ..UnitVTable::base(
        &["Unit", "Service", "Install"],
        || UnitKind::Service(Box::default()),
        service_load,
        |m, u| state_translation(m[u].service().kind, m[u].service().state),
        |m, u| m[u].service().state.as_str(),
    )
};

#[cfg(test)]
mod tests;
