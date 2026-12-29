//! What happens to a running service: processes die, timers elapse, the cgroup runs empty, the bus name
//! changes its owner.

use std::rc::Rc;

use sd_basic::exit_status::{EXIT_NOPERMISSION, EXIT_NOTINSTALLED, ExitClean, is_clean_exit};
use sd_basic::log_error_errno;
use sd_basic::pidref::{PidRef, pidref_equal, pidref_is_set, pidref_set_pid};
use sd_basic::string_util::strna;
use sd_basic::time::{DualTimestamp, USEC_PER_SEC, format_timespan};
use sd_basic::unit_def::{NotifyAccess, ServiceState};
use sd_bus::Message;
use sd_bus::names::{SD_BUS_ERROR_FAILED, SD_BUS_ERROR_TIMEOUT};

use super::*;
use crate::cgroup::unit_prune_cgroup;
use crate::dbus::{bus_call_method_async, bus_slot_unref};
use crate::execute::{ExecCommandFlags, exec_status_exit, exec_status_handoff};
use crate::manager::Manager;
use crate::unit::{
    OomPolicy, Ucred, UnitIdx, unit_add_to_dbus_queue, unit_log_process_exit, unit_watch_pidref,
};

pub(super) fn service_notify_cgroup_empty_event(m: &mut Manager, u: UnitIdx) {
    use ServiceState::*;

    log_unit_debug!(m, u, "Control group is empty.");

    // SIGCHLD tells more, as it comes with the exit status. This is for when we do not know which process
    // to expect it for.
    let is_dead = |m: &Manager| main_pid_good(m, u) == Ok(false) && !control_pid_good(m, u);
    let is_not_known_to_run =
        |m: &Manager| main_pid_good(m, u) != Ok(true) && !control_pid_good(m, u);

    let state = m[u].service().state;
    match state {
        Start | StartPost => {
            let s = m[u].service();
            if state == Start {
                if matches!(
                    s.kind,
                    Some(ServiceType::Notify | ServiceType::NotifyReload)
                ) && is_dead(m)
                {
                    // Nobody is there to say that it is ready.
                    return service_enter_stop_post(m, u, ServiceResult::FailureProtocol);
                }
                if s.exit_type == ServiceExitType::Cgroup && main_pid_good(m, u) != Ok(true) {
                    return service_enter_stop_post(m, u, ServiceResult::Success);
                }
            }
            if s.pid_file_pathspec.is_some() && is_dead(m) {
                log_unit_warning!(m, u, "Daemon never wrote its PID file. Failing.");
                service_unwatch_pid_file(m, u);
                if state == Start {
                    service_enter_stop_post(m, u, ServiceResult::FailureProtocol);
                } else {
                    service_enter_stop(m, u, ServiceResult::FailureProtocol);
                }
            }
        }

        // That finds out what to do.
        Running | RunningRevalidating => service_enter_running(m, u, ServiceResult::Success),

        StopWatchdog | StopSigterm | StopSigkill => {
            if is_not_known_to_run(m) {
                service_enter_stop_post(m, u, ServiceResult::Success);
            }
        }

        StopPost | FinalWatchdog | FinalSigterm | FinalSigkill => {
            if is_not_known_to_run(m) {
                service_enter_dead(m, u, ServiceResult::Success, true);
            }
        }

        // We must have failed to remove the cgroup when the service stopped.
        AutoRestart | AutoRestartQueued => unit_prune_cgroup(m, u),

        _ => {}
    }
}

pub(super) fn service_notify_cgroup_oom_event(m: &mut Manager, u: UnitIdx, managed_oom: bool) {
    use ServiceState::*;
    const F: ServiceResult = ServiceResult::FailureOomKill;

    if managed_oom {
        log_unit_debug!(
            m,
            u,
            "Process(es) of control group were killed by systemd-oomd."
        );
    } else {
        log_unit_debug!(
            m,
            u,
            "Process of control group was killed by the OOM killer."
        );
    }

    let policy = m[u].service().oom_policy;
    if policy == Some(OomPolicy::Continue) {
        return;
    }

    match (m[u].service().state, policy) {
        (Condition | StartPre | Start | StartPost | Stop, Some(OomPolicy::Stop)) => {
            service_enter_signal(m, u, StopSigterm, F);
        }
        (Exited | Running | RunningRevalidating, Some(OomPolicy::Stop)) => {
            service_enter_stop(m, u, F)
        }
        (
            Condition | StartPre | Start | StartPost | Stop | Exited | Running
            | RunningRevalidating,
            Some(OomPolicy::Kill),
        ) => service_enter_signal(m, u, StopSigkill, F),
        (StopWatchdog | StopSigterm, _) => service_enter_signal(m, u, StopSigkill, F),
        (StopSigkill | FinalSigkill, _) => {
            let s = m[u].service_mut();
            if s.result == ServiceResult::Success {
                s.result = F;
            }
        }
        (StopPost | FinalSigterm, _) => service_enter_signal(m, u, FinalSigkill, F),
        _ => {}
    }
}

pub(super) fn service_sigchld_event(m: &mut Manager, u: UnitIdx, pid: i32, code: i32, status: i32) {
    let s = m[u].service();
    let is_control = s.control_pid.pid == pid;

    // Commands other than ExecStart=, and those of Type=oneshot, typically do not run for long.
    let clean_mode = if s.kind == Some(ServiceType::Oneshot)
        || (is_control && s.control_command_id != Some(ServiceExecCommand::Start))
    {
        ExitClean::Command
    } else {
        ExitClean::Daemon
    };

    // What our own helpers exit with is no business of SuccessExitStatus=.
    let success_status = if is_control && s.control_command_id.is_none() {
        None
    } else {
        Some(&s.success_status)
    };
    let f = if is_clean_exit(code, status, clean_mode, success_status) {
        ServiceResult::Success
    } else {
        match code {
            libc::CLD_EXITED => ServiceResult::FailureExitCode,
            libc::CLD_KILLED => ServiceResult::FailureSignal,
            libc::CLD_DUMPED => ServiceResult::FailureCoreDump,
            #[expect(
                clippy::unreachable,
                reason = "SIGCHLD is for processes that ended, C has assert_not_reached() here"
            )]
            _ => unreachable!("SIGCHLD for a process that did not die: {code}"),
        }
    };

    if s.main_pid.pid == pid {
        // Not left to service_set_state(), since service_enter_stop_post() may start a process before that.
        service_drop_source(m, u, |s| &mut s.exec_fd_event_source);

        // A daemon may go on as another process, provided that it said so before the old one exited.
        if service_load_pid_file(m, u, false) == Ok(true) {
            return;
        }
        service_main_process_exited(m, u, pid, code, status, f);
    } else if is_control {
        service_control_process_exited(m, u, pid, code, status, f);
    } else {
        return;
    }
    unit_add_to_dbus_queue(m, u);
}

fn service_main_process_exited(
    m: &mut Manager,
    u: UnitIdx,
    pid: i32,
    code: i32,
    status: i32,
    mut f: ServiceResult,
) {
    let unit = &mut m[u];
    let (UnitKind::Service(s), exec_context) = (&mut unit.kind, unit.exec_context.as_deref())
    else {
        return;
    };
    s.main_pid = PidRef::NULL;
    exec_status_exit(&mut s.main_exec_status, exec_context, pid, code, status);

    let flags = if let Some(command) = s.main_command {
        let main_exec_status = s.main_exec_status;
        let command = s.command_mut(command);
        command.exec_status = main_exec_status;
        command.flags
    } else {
        // Of a service that forked, what is configured for the first process applies.
        s.first_command(ServiceExecCommand::Start)
            .map_or(ExecCommandFlags::empty(), |c| s.command(c).flags)
    };
    if flags.contains(ExecCommandFlags::IGNORE_FAILURE) {
        f = ServiceResult::Success;
    }

    unit_log_process_exit(
        m,
        u,
        "Main process",
        ServiceExecCommand::Start.as_str(),
        f == ServiceResult::Success,
        code,
        status,
    );

    let s = m[u].service_mut();
    if s.result == ServiceResult::Success {
        s.result = f;
    }

    if let Some(next) = s.main_command.and_then(|c| s.next_command(c))
        && s.kind == Some(ServiceType::Oneshot)
        && f == ServiceResult::Success
    {
        log_unit_debug!(
            m,
            u,
            "Running next main command for state {}.",
            m[u].service().state
        );
        return service_run_next_main(m, u, next);
    }
    s.main_command = None;

    let s = m[u].service();
    if s.exit_type == ServiceExitType::Main || cgroup_good(m, u) != Ok(true) {
        service_main_process_gone(m, u, f);
    } else if s.state == ServiceState::Start
        && !matches!(
            s.kind,
            Some(ServiceType::Notify | ServiceType::NotifyReload | ServiceType::Dbus)
        )
    {
        // The rest of the cgroup keeps the service running. If this process was very quick, the event of
        // the exec_fd, which we have just turned off, has not been handled yet. The process did start.
        service_enter_start_post(m, u);
    }
}

/// The service is gone along with its main process.
fn service_main_process_gone(m: &mut Manager, u: UnitIdx, f: ServiceResult) {
    use ServiceState::*;

    let has_control = control_pid_good(m, u);
    let s = m[u].service();
    let state = s.state;
    match state {
        // Without a control process nothing would end these states anymore, otherwise wait for it.
        StartPost | RefreshExtensions | RefreshCredentials | Reload | ReloadSignal
        | ReloadNotify | ReloadPost | Mounting => {
            if !has_control {
                service_enter_stop(m, u, f);
            }
        }

        // Wait for ExecStop=.
        Stop => {}

        Start if s.kind == Some(ServiceType::Oneshot) => {
            if f == ServiceResult::Success {
                service_enter_start_post(m, u);
            } else {
                service_enter_signal(m, u, StopSigterm, f);
            }
        }
        // To leave this state takes a notification, else the service was never ready. It can still come
        // from another process, if these are allowed to.
        Start
            if matches!(
                s.kind,
                Some(ServiceType::Notify | ServiceType::NotifyReload)
            ) =>
        {
            if f != ServiceResult::Success {
                service_enter_signal(m, u, StopSigterm, f);
            } else if !s.remain_after_exit || s.effective_notify_access() == NotifyAccess::Main {
                service_enter_signal(m, u, StopSigterm, ServiceResult::FailureProtocol);
            }
        }
        Start | Running | RunningRevalidating => service_enter_running(m, u, f),

        StopWatchdog | StopSigterm | StopSigkill => {
            if !has_control {
                service_enter_stop_post(m, u, f);
            }
        }

        StopPost => {
            if !has_control {
                service_enter_signal(m, u, FinalSigterm, f);
            }
        }

        FinalWatchdog | FinalSigterm | FinalSigkill => {
            if !has_control {
                service_enter_dead(m, u, f, true);
            }
        }

        #[expect(
            clippy::unreachable,
            reason = "no main process runs in the other states, C has assert_not_reached() here"
        )]
        _ => unreachable!("main process in state {state}"),
    }
}

fn service_control_process_exited(
    m: &mut Manager,
    u: UnitIdx,
    pid: i32,
    code: i32,
    status: i32,
    mut f: ServiceResult,
) {
    use ServiceState::*;

    let unit = &mut m[u];
    let (UnitKind::Service(s), exec_context) = (&mut unit.kind, unit.exec_context.as_deref())
    else {
        return;
    };
    s.control_pid = PidRef::NULL;
    if let Some(command) = s.control_command {
        let command = s.command_mut(command);
        exec_status_exit(&mut command.exec_status, exec_context, pid, code, status);
        if command.flags.contains(ExecCommandFlags::IGNORE_FAILURE) {
            f = ServiceResult::Success;
        }
    }

    let state = s.state;
    let control_command_id = s.control_command_id;
    let (kind, success) = if state == Condition {
        // Up to 254 the service is skipped, as for the other kinds of conditions.
        if f == ServiceResult::FailureExitCode && status < 255 {
            unit.condition_result = false;
            f = ServiceResult::SkipCondition;
        } else if f == ServiceResult::Success {
            unit.condition_result = true;
        }
        (
            "Condition check process",
            matches!(f, ServiceResult::Success | ServiceResult::SkipCondition),
        )
    } else {
        ("Control process", f == ServiceResult::Success)
    };

    let command = strna(control_command_id.map(ServiceExecCommand::as_str));
    unit_log_process_exit(m, u, kind, command, success, code, status);

    let s = m[u].service_mut();
    if !matches!(
        state,
        RefreshExtensions | RefreshCredentials | Reload | ReloadPost | Mounting
    ) && s.result == ServiceResult::Success
    {
        s.result = f;
    }

    if let Some(next) = s.control_command.and_then(|c| s.next_command(c))
        && f == ServiceResult::Success
    {
        log_unit_debug!(m, u, "Running next control command for state {state}.");
        return service_run_next_control(m, u, next);
    }
    s.control_command = None;
    s.control_command_id = None;
    log_unit_debug!(m, u, "Got final SIGCHLD for state {state}.");

    let is_success = f == ServiceResult::Success;
    match state {
        Condition if is_success => service_enter_start_pre(m, u),
        StartPre if is_success => service_enter_start(m, u),
        Condition | StartPre => service_enter_signal(m, u, StopSigterm, f),

        Start => service_forking_parent_exited(m, u, f),

        StartPost => {
            if !is_success {
                return service_enter_signal(m, u, StopSigterm, f);
            }
            if m[u].service().pid_file.is_some() {
                if service_load_pid_file(m, u, true).is_err() {
                    if service_demand_pid_file(m, u).is_err() || cgroup_good(m, u) == Ok(false) {
                        service_enter_stop(m, u, ServiceResult::FailureProtocol);
                    }
                    return;
                }
            } else {
                service_search_main_pid(m, u);
            }
            service_enter_running(m, u, ServiceResult::Success);
        }

        RefreshExtensions if is_success => {
            m[u].service_mut().refreshed_mask |= ServiceRefreshOnReload::EXTENSIONS;
            service_enter_refresh_credentials(m, u);
        }
        RefreshCredentials
            if is_success
                || (f == ServiceResult::FailureExitCode
                    && matches!(status, EXIT_NOTINSTALLED | EXIT_NOPERMISSION)) =>
        {
            if is_success {
                m[u].service_mut().refreshed_mask |= ServiceRefreshOnReload::CREDENTIALS;
            }
            service_enter_reload(m, u);
        }
        Reload if is_success => {
            if service_load_pid_file(m, u, true).is_err() {
                service_search_main_pid(m, u);
            }
            service_enter_reload_signal(m, u);
        }
        RefreshExtensions | RefreshCredentials | Reload | ReloadPost => {
            service_reload_finish(m, u, f)
        }

        Mounting => {
            service_live_mount_finish(m, u, f, SD_BUS_ERROR_FAILED);
            service_enter_running(m, u, ServiceResult::Success);
        }

        Stop => service_enter_signal(m, u, StopSigterm, f),

        // For these wait for the main process, too.
        StopWatchdog | StopSigterm | StopSigkill => {
            if main_pid_good(m, u) != Ok(true) {
                service_enter_stop_post(m, u, f);
            }
        }
        StopPost => {
            if main_pid_good(m, u) != Ok(true) {
                service_enter_signal(m, u, FinalSigterm, f);
            }
        }
        FinalWatchdog | FinalSigterm | FinalSigkill => {
            if main_pid_good(m, u) != Ok(true) {
                service_enter_dead(m, u, f, true);
            }
        }

        Cleaning => {
            let s = m[u].service_mut();
            if s.clean_result == ServiceResult::Success {
                s.clean_result = f;
            }
            service_enter_dead(m, u, ServiceResult::Success, false);
        }

        #[expect(
            clippy::unreachable,
            reason = "no command runs in the other states, C has assert_not_reached() here"
        )]
        _ => unreachable!("control process in state {state}"),
    }
}

/// For Type=forking the end of the first process means that the service has started.
fn service_forking_parent_exited(m: &mut Manager, u: UnitIdx, f: ServiceResult) {
    let s = m[u].service();
    if s.kind != Some(ServiceType::Forking) {
        // A reload can have changed the type.
        return;
    }
    if f != ServiceResult::Success {
        return service_enter_signal(m, u, ServiceState::StopSigterm, f);
    }
    if s.pid_file.is_some() {
        // ExecStartPost= may be what creates it.
        let has_start_post = s.has_command(ServiceExecCommand::StartPost);
        if service_load_pid_file(m, u, !has_start_post).is_err() && !has_start_post {
            if service_demand_pid_file(m, u).is_err() || cgroup_good(m, u) == Ok(false) {
                service_enter_signal(
                    m,
                    u,
                    ServiceState::StopSigterm,
                    ServiceResult::FailureProtocol,
                );
            }
            return;
        }
    } else {
        service_search_main_pid(m, u);
    }
    service_enter_start_post(m, u);
}

#[expect(
    clippy::too_many_lines,
    reason = "mirrors service_dispatch_timer(), a case per state"
)]
pub(super) fn service_dispatch_timer(m: &mut Manager, u: UnitIdx) {
    use ServiceState::*;
    use ServiceTimeoutFailureMode as Mode;
    const F: ServiceResult = ServiceResult::FailureTimeout;

    let s = m[u].service();
    let state = s.state;
    let (start_mode, stop_mode) = (s.timeout_start_failure_mode, s.timeout_stop_failure_mode);
    let send_sigkill = m[u].kill().send_sigkill;

    match state {
        Condition | StartPre | Start | StartPost => match start_mode {
            Mode::Terminate => {
                log_unit_warning!(m, u, "{state} operation timed out. Terminating.");
                service_enter_signal(m, u, StopSigterm, F);
            }
            Mode::Abort => {
                log_unit_warning!(m, u, "{state} operation timed out. Aborting.");
                service_enter_signal(m, u, StopWatchdog, F);
            }
            Mode::Kill if send_sigkill => {
                log_unit_warning!(m, u, "{state} operation timed out. Killing.");
                service_enter_signal(m, u, StopSigkill, F);
            }
            Mode::Kill => {
                log_unit_warning!(m, u, "{state} operation timed out. Skipping SIGKILL.");
                service_enter_stop_post(m, u, F);
            }
        },

        Running => {
            log_unit_warning!(m, u, "Service reached runtime time limit. Stopping.");
            service_enter_stop(m, u, F);
        }

        RefreshExtensions | RefreshCredentials | Reload | ReloadSignal | ReloadNotify
        | ReloadPost => {
            log_unit_warning!(m, u, "Reload operation timed out. Killing reload process.");
            service_kill_control_process(m, u);
            service_reload_finish(m, u, F);
        }

        Mounting => {
            log_unit_warning!(m, u, "Mount operation timed out. Killing mount process.");
            service_kill_control_process(m, u);
            service_live_mount_finish(m, u, F, SD_BUS_ERROR_TIMEOUT);
            service_enter_running(m, u, ServiceResult::Success);
        }

        Stop => match stop_mode {
            Mode::Terminate => {
                log_unit_warning!(m, u, "Stopping timed out. Terminating.");
                service_enter_signal(m, u, StopSigterm, F);
            }
            Mode::Abort => {
                log_unit_warning!(m, u, "Stopping timed out. Aborting.");
                service_enter_signal(m, u, StopWatchdog, F);
            }
            Mode::Kill if send_sigkill => {
                log_unit_warning!(m, u, "Stopping timed out. Killing.");
                service_enter_signal(m, u, StopSigkill, F);
            }
            Mode::Kill => {
                log_unit_warning!(m, u, "Stopping timed out. Skipping SIGKILL.");
                service_enter_stop_post(m, u, F);
            }
        },

        StopSigterm if stop_mode == Mode::Abort => {
            log_unit_warning!(m, u, "State 'stop-sigterm' timed out. Aborting.");
            service_enter_signal(m, u, StopWatchdog, F);
        }
        StopWatchdog | StopSigterm if send_sigkill => {
            log_unit_warning!(m, u, "State '{state}' timed out. Killing.");
            service_enter_signal(m, u, StopSigkill, F);
        }
        StopWatchdog | StopSigterm => {
            log_unit_warning!(m, u, "State '{state}' timed out. Skipping SIGKILL.");
            service_enter_stop_post(m, u, F);
        }

        StopSigkill => {
            // Must be something that cannot be killed.
            log_unit_warning!(m, u, "Processes still around after SIGKILL. Ignoring.");
            service_enter_stop_post(m, u, F);
        }

        StopPost => match stop_mode {
            Mode::Terminate => {
                log_unit_warning!(m, u, "State 'stop-post' timed out. Terminating.");
                service_enter_signal(m, u, FinalSigterm, F);
            }
            Mode::Abort => {
                log_unit_warning!(m, u, "State 'stop-post' timed out. Aborting.");
                service_enter_signal(m, u, FinalWatchdog, F);
            }
            Mode::Kill if send_sigkill => {
                log_unit_warning!(m, u, "State 'stop-post' timed out. Killing.");
                service_enter_signal(m, u, FinalSigkill, F);
            }
            Mode::Kill => {
                log_unit_warning!(
                    m,
                    u,
                    "State 'stop-post' timed out. Skipping SIGKILL. Entering failed mode."
                );
                service_enter_dead(m, u, F, false);
            }
        },

        FinalSigterm if stop_mode == Mode::Abort => {
            log_unit_warning!(m, u, "State 'final-sigterm' timed out. Aborting.");
            service_enter_signal(m, u, FinalWatchdog, F);
        }
        FinalWatchdog | FinalSigterm if send_sigkill => {
            log_unit_warning!(m, u, "State '{state}' timed out. Killing.");
            service_enter_signal(m, u, FinalSigkill, F);
        }
        FinalWatchdog | FinalSigterm => {
            log_unit_warning!(
                m,
                u,
                "State '{state}' timed out. Skipping SIGKILL. Entering failed mode."
            );
            service_enter_dead(m, u, F, false);
        }

        FinalSigkill => {
            log_unit_warning!(
                m,
                u,
                "Processes still around after final SIGKILL. Entering failed mode."
            );
            service_enter_dead(m, u, F, true);
        }

        AutoRestart => {
            let s = m[u].service();
            if s.restart_usec > 0 {
                log_unit_debug!(
                    m,
                    u,
                    "Service restart interval {} expired, scheduling restart.",
                    format_timespan(service_restart_usec_next(s), USEC_PER_SEC)
                );
            } else {
                log_unit_debug!(
                    m,
                    u,
                    "Service has no hold-off time (RestartSec=0), scheduling restart."
                );
            }
            service_enter_restart(m, u, false);
        }

        Cleaning => {
            log_unit_warning!(m, u, "Cleaning timed out. killing.");
            let s = m[u].service_mut();
            if s.clean_result == ServiceResult::Success {
                s.clean_result = F;
            }
            service_enter_signal(m, u, FinalSigkill, ServiceResult::Success);
        }

        #[expect(
            clippy::unreachable,
            reason = "the timer is off in these states, C has assert_not_reached() here"
        )]
        Dead
        | RunningRevalidating
        | Exited
        | Failed
        | DeadBeforeAutoRestart
        | FailedBeforeAutoRestart
        | DeadResourcesPinned
        | AutoRestartQueued => unreachable!("timer in state {state}"),
    }
}

/// The child has everything ready for execve().
pub(super) fn service_handoff_timestamp(
    m: &mut Manager,
    u: UnitIdx,
    ucred: &Ucred,
    ts: &DualTimestamp,
) {
    let s = m[u].service_mut();
    if s.main_pid.pid == ucred.pid {
        if let Some(command) = s.main_command {
            exec_status_handoff(&mut s.command_mut(command).exec_status, ucred.pid, ts);
        }
        exec_status_handoff(&mut s.main_exec_status, ucred.pid, ts);
    } else if s.control_pid.pid == ucred.pid
        && let Some(command) = s.control_command
    {
        exec_status_handoff(&mut s.command_mut(command).exec_status, ucred.pid, ts);
    } else {
        return;
    }
    unit_add_to_dbus_queue(m, u);
}

/// Our child has started the actual process in a PID namespace of its own.
pub(super) fn service_notify_pidref(m: &mut Manager, u: UnitIdx, parent: &PidRef, child: &PidRef) {
    let s = m[u].service();
    let nr = child.pid;
    // Being PID 1 of a new namespace it cannot belong to another unit, thus "exclusive".
    if pidref_equal(&s.main_pid, parent) {
        if let Err(e) = service_set_main_pidref(m, u, child.clone(), None) {
            log_unit_warning_errno!(m, u, e, "Failed to set new main pid");
            return;
        }
        if let Err(e) = service_watch_main_pid(m, u, true) {
            log_unit_warning_errno!(m, u, e, "Failed to watch new main PID {nr}");
        }
    } else if pidref_equal(&s.control_pid, parent) {
        service_unwatch_control_pid(m, u);
        m[u].service_mut().control_pid = child.clone();
        if let Err(e) = unit_watch_pidref(m, u, child, true) {
            log_unit_warning_errno!(m, u, e, "Failed to watch new control PID {nr}");
        }
    } else {
        log_unit_debug!(
            m,
            u,
            "Parent process {} does not match main or control processes, ignoring.",
            parent.pid
        );
        return;
    }
    unit_add_to_dbus_queue(m, u);
}

/// Whether the owner of the bus name can tell us which process is the main one.
fn pick_up_pid_from_bus_name(s: &Service) -> bool {
    use ServiceState::*;
    !pidref_is_set(&s.main_pid)
        && matches!(
            s.state,
            Start
                | StartPost
                | Running
                | RefreshExtensions
                | RefreshCredentials
                | Reload
                | ReloadSignal
                | ReloadNotify
                | ReloadPost
                | Mounting
        )
}

fn bus_name_pid_lookup_callback(m: &mut Manager, u: UnitIdx, reply: &Message) {
    m[u].service_mut().bus_name_pid_lookup_slot = None;

    let s = m[u].service();
    let Some(bus_name) = s.bus_name.clone().filter(|_| pick_up_pid_from_bus_name(s)) else {
        return;
    };

    if let Some(e) = reply.error() {
        log_unit_warning_errno_field!(
            m,
            u,
            e,
            "GetConnectionUnixProcessID() failed: {}",
            e.bus_error_message()
        );
        return;
    }
    let pid: u32 = match reply.read() {
        Ok(pid) => pid,
        Err(e) => {
            log_error_errno!(e, "Failed to parse bus message");
            return;
        }
    };
    let pidref = match pidref_set_pid(pid as i32) {
        Ok(pidref) => pidref,
        Err(e) => {
            log_unit_debug_errno!(m, u, e, "GetConnectionUnixProcessID() returned invalid PID");
            return;
        }
    };

    log_unit_debug!(m, u, "D-Bus name {bus_name} is now owned by process {pid}");
    let _ = service_set_main_pidref(m, u, pidref, None);
    let _ = service_watch_main_pid(m, u, false);
}

pub(super) fn service_dispatch_bus_name_grace(m: &mut Manager, u: UnitIdx) {
    debug_assert_eq!(
        m[u].service().state,
        ServiceState::RunningRevalidating,
        "the grace period is for services that are revalidated"
    );
    log_unit_warning!(
        m,
        u,
        "D-Bus name {} still not owned after grace period, giving up.",
        strna(m[u].service().bus_name.as_deref())
    );
    service_enter_exited_or_stop(m, u);
}

/// `from_signal` is false if we asked for the owner ourselves.
pub(super) fn service_bus_name_owner_change(
    m: &mut Manager,
    u: UnitIdx,
    new_owner: Option<&str>,
    from_signal: bool,
) {
    use ServiceState::*;

    let bus_name = m[u].service().bus_name.clone().unwrap_or_default();
    match new_owner {
        Some(owner) => log_unit_debug!(m, u, "D-Bus name {bus_name} now owned by {owner}"),
        None => log_unit_debug!(m, u, "D-Bus name {bus_name} now not owned by anyone."),
    }

    let s = m[u].service_mut();
    s.bus_name_good = new_owner.is_some();

    if s.kind == Some(ServiceType::Dbus) {
        match s.state {
            // It gave up the name. If it is merely not there the bus may have been restarted.
            Running | RunningRevalidating if new_owner.is_none() && from_signal => {
                service_enter_exited_or_stop(m, u);
            }
            Running | RunningRevalidating => service_enter_running(m, u, ServiceResult::Success),
            Start if new_owner.is_some() => service_enter_start_post(m, u),
            _ => {}
        }
    } else if new_owner.is_some() && pick_up_pid_from_bus_name(s) {
        let mut slot = s.bus_name_pid_lookup_slot.take();
        bus_slot_unref(m, &mut slot);

        let r = Message::new_method_call(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetConnectionUnixProcessID",
        )
        .and_then(|mut message| {
            message.append(bus_name.as_str())?;
            let handler = Rc::new(move |m: &mut Manager, reply: &Message| {
                bus_name_pid_lookup_callback(m, u, reply)
            });
            bus_call_method_async(m, message, handler)
        });
        match r {
            Ok(slot) => m[u].service_mut().bus_name_pid_lookup_slot = Some(slot),
            Err(e) => {
                log_unit_debug_errno!(
                    m,
                    u,
                    e,
                    "Failed to request owner PID of service name, ignoring"
                );
            }
        }
    }
}
