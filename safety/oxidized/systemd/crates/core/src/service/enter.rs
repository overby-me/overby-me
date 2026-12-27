//! The state machine: `service_enter_*()` start what a state is about and switch to it, or go on to the
//! next one if there is nothing to do.

use sd_basic::errno::{errno_is_privilege, strerror};
use sd_basic::exit_status::{EXIT_NOPERMISSION, EXIT_NOTINSTALLED};
use sd_basic::image_policy::IMAGE_POLICY_SERVICE;
use sd_basic::log::{LOG_INFO, log_set_max_level};
use sd_basic::mount_util::{MountInNamespaceFlags, bind_mount_in_namespace};
use sd_basic::path_util::path_startswith_set;
use sd_basic::pidref::{pidref_is_set, pidref_kill_and_sigcont};
use sd_basic::process_util::{pidref_get_comm, pidref_has_sigblk, pidref_has_sigcgt};
use sd_basic::sd_messages::SD_MESSAGE_UNIT_RESTART_SCHEDULED;
use sd_basic::signal_util::signal_to_string;
use sd_basic::string_util::strna;
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, format_timespan, now, usec_sub_unsigned};
use sd_basic::unit_def::{ExecDirectoryType, JobMode, ServiceState};
use sd_basic::{Errno, Result};
use sd_bus::Error;
use sd_bus::names::{BUS_ERROR_UNIT_INACTIVE, SD_BUS_ERROR_INVALID_ARGS};

use super::mount_image::mount_image_in_namespace;
use super::*;
use crate::cgroup::unit_cgroup_disable_all_controllers;
use crate::exec_credential::{
    exec_context_has_credentials, mount_point_is_credentials, unit_refresh_credentials,
};
use crate::execute::{
    ExecFlags, ExecPreserveMode, ExecStatus, exec_command_reset_status_list_array,
    exec_context_revert_tty, exec_needs_mount_namespace, exec_runtime_destroy,
};
use crate::job::JobType;
use crate::kill::KillMode;
use crate::log_unit::{log_context_push_unit, unit_get_log_level_max};
use crate::manager::{Manager, manager_add_job_full, manager_propagate_reload};
use crate::namespace::{RefreshExtensions, refresh_extensions_in_namespace};
use crate::transaction::TransactionAddFlags;
use crate::unit::{
    KillOperation, LiveMount, UnitIdx, unit_acquire_invocation_id, unit_add_to_dbus_queue,
    unit_destroy_runtime_data, unit_fork_helper_process, unit_kill_context, unit_log_failure,
    unit_log_skip, unit_log_success, unit_set_debug_invocation, unit_stop_pending,
    unit_unref_uid_gid, unit_warn_leftover_processes, unit_watch_pidref,
};

fn unit_has_job_type(m: &Manager, u: UnitIdx, t: JobType) -> bool {
    m[u].job.is_some_and(|j| m[j].job_type() == t)
}

/// What to do, and the reason for that.
pub(super) fn service_shall_restart(s: &Service) -> (bool, &'static str) {
    use ServiceResult::*;

    if s.forbid_restart {
        return (false, "manual stop");
    }
    let (code, status) = (s.main_exec_status.code, s.main_exec_status.status);
    if s.restart_prevent_status.test(code, status) {
        return (false, "prevented by exit status");
    }
    if s.restart_force_status.test(code, status) {
        // Type=oneshot must not restart on success, for Restart= service_verify() takes care of that.
        if s.kind == Some(ServiceType::Oneshot) && s.result == Success {
            return (false, "service type and exit status");
        }
        return (true, "forced by exit status");
    }

    let shall_restart = match s.restart {
        ServiceRestart::No => false,
        ServiceRestart::Always => s.result != SkipCondition,
        ServiceRestart::OnSuccess => s.result == Success,
        ServiceRestart::OnFailure => !matches!(s.result, Success | SkipCondition),
        ServiceRestart::OnAbnormal => {
            !matches!(s.result, Success | FailureExitCode | SkipCondition)
        }
        ServiceRestart::OnWatchdog => s.result == FailureWatchdog,
        ServiceRestart::OnAbort => matches!(s.result, FailureSignal | FailureCoreDump),
    };
    (shall_restart, "restart setting")
}

pub(super) fn service_determine_dead_state(s: &Service) -> ServiceState {
    let is_pinned = !s.fd_store.is_empty()
        && matches!(
            s.fd_store_preserve_mode,
            ExecPreserveMode::Yes | ExecPreserveMode::OnSuccess
        );
    if is_pinned {
        ServiceState::DeadResourcesPinned
    } else {
        ServiceState::Dead
    }
}

/// Keeps the first failure.
fn service_note_result(m: &mut Manager, u: UnitIdx, f: ServiceResult) {
    let s = m[u].service_mut();
    if s.result == ServiceResult::Success {
        s.result = f;
    }
}

pub(super) fn service_enter_dead(
    m: &mut Manager,
    u: UnitIdx,
    f: ServiceResult,
    mut allow_restart: bool,
) {
    // Restart= must not undo what is queued already.
    if unit_stop_pending(m, u) {
        allow_restart = false;
    }

    let s = m[u].service_mut();
    if s.result == ServiceResult::Success || f == ServiceResult::FailureStartLimitHit {
        s.result = f;
    }

    let result = s.result;
    let dead_state = service_determine_dead_state(s);
    // A service that was skipped is never restarted, hence it has no state for that.
    let (end_state, restart_state) = match result {
        ServiceResult::Success => {
            unit_log_success(m, u);
            (dead_state, Some(ServiceState::DeadBeforeAutoRestart))
        }
        ServiceResult::SkipCondition => {
            unit_log_skip(m, u, result.as_str());
            (dead_state, None)
        }
        _ => {
            unit_log_failure(m, u, result.as_str());
            (
                ServiceState::Failed,
                Some(ServiceState::FailedBeforeAutoRestart),
            )
        }
    };
    let _ = unit_warn_leftover_processes(m, u, false);

    if allow_restart {
        let (shall_restart, reason) = service_shall_restart(m[u].service());
        allow_restart = shall_restart;
        log_unit_debug!(
            m,
            u,
            "Service will {}restart ({reason})",
            if shall_restart { "" } else { "not " }
        );
    } else {
        log_unit_debug!(m, u, "Service restart not allowed.");
    }

    if allow_restart {
        // Two changes of state: to an inactive or failed state, so that everybody watching sees that
        // the service failed, and then to an activating one. The former is different from the one of a
        // service that stays dead, for those who look closely.
        if let Some(restart_state) = restart_state
            && m[u].service().restart_mode != ServiceRestartMode::Direct
        {
            service_set_state(m, u, restart_state);
        }

        // Chosen once, as it has to stay the same across a reload.
        let s = m[u].service_mut();
        s.restart_randomized_delay_chosen_usec = if s.restart_randomized_delay_usec > 0 {
            random_u64_range(s.restart_randomized_delay_usec)
        } else {
            0
        };
        let chosen_usec = s.restart_randomized_delay_chosen_usec;
        let restart_usec_next = service_restart_usec_next_jittered(s);

        if let Err(e) = service_arm_timer(m, u, true, restart_usec_next) {
            log_unit_warning_errno!(m, u, e, "Failed to install restart timer");
            return service_enter_dead(m, u, ServiceResult::FailureResources, false);
        }

        // Until the service stops restarting. The state files in /run/systemd/units/ change along with
        // it, or journald would drop the messages.
        if m[u].service().restart_mode == ServiceRestartMode::Debug {
            match unit_set_debug_invocation(m, u, true) {
                Err(e) => {
                    log_unit_warning_errno!(m, u, e, "Failed to enable debug invocation, ignoring");
                }
                Ok(true) => {
                    log_unit_notice!(
                        m,
                        u,
                        "Service dead, subsequent restarts will be executed with debug level logging."
                    );
                }
                Ok(false) => {}
            }
        }

        log_unit_debug!(
            m,
            u,
            "Next restart interval calculated as: {} (randomized delay: {})",
            format_timespan(restart_usec_next, 0),
            format_timespan(chosen_usec, 0)
        );
        service_set_state(m, u, ServiceState::AutoRestart);
    } else {
        // service_start() resets the restart counter, so that it can be looked at until then.
        service_set_state(m, u, end_state);
        let _ = unit_set_debug_invocation(m, u, false);
    }

    let s = m[u].service_mut();
    s.forbid_restart = false;
    s.notify_access_override = None;
    s.notify_state = None;

    // Temporary directories and ephemeral copies shall be new if the service is started again.
    let runtime = m[u].exec_runtime.take();
    exec_runtime_destroy(m, runtime);
    unit_destroy_runtime_data(m, u, true);

    let s = m[u].service();
    if s.fd_store_preserve_mode == ExecPreserveMode::No
        || (s.fd_store_preserve_mode == ExecPreserveMode::OnSuccess
            && s.state == ServiceState::Failed)
    {
        service_release_fd_store(m, u);
    }

    unit_unref_uid_gid(m, u, true);

    // It is outdated, which could confuse somebody.
    if let Some(pid_file) = &m[u].service().pid_file {
        let _ = nix::unistd::unlink(pid_file.as_str());
    }

    exec_context_revert_tty(m[u].exec(), m[u].invocation_id);
}

/// Makes the first command of the list the control command.
fn service_set_control_command(
    m: &mut Manager,
    u: UnitIdx,
    id: ServiceExecCommand,
) -> Option<CommandRef> {
    service_unwatch_control_pid(m, u);
    let s = m[u].service_mut();
    s.control_command = s.first_command(id);
    s.control_command
}

/// Runs it as the control process.
fn service_spawn_control(
    m: &mut Manager,
    u: UnitIdx,
    caller: &str,
    command: CommandRef,
    timeout: Usec,
) -> Result {
    m[u].service_mut().control_command_id = Some(command.list);
    let flags = service_exec_flags(m[u].service(), command.list, ExecFlags::empty());
    let pid = service_spawn(m, u, caller, command, flags, timeout)?;
    m[u].service_mut().control_pid = pid;
    Ok(())
}

pub(super) fn service_enter_stop_post(m: &mut Manager, u: UnitIdx, f: ServiceResult) {
    service_note_result(m, u, f);

    let Some(command) = service_set_control_command(m, u, ServiceExecCommand::StopPost) else {
        return service_enter_signal(m, u, ServiceState::FinalSigterm, ServiceResult::Success);
    };
    let timeout = m[u].service().timeout_stop_usec;
    if let Err(e) = service_spawn_control(m, u, "service_enter_stop_post", command, timeout) {
        log_unit_warning_errno!(m, u, e, "Failed to spawn 'stop-post' task");
        return service_enter_signal(
            m,
            u,
            ServiceState::FinalSigterm,
            ServiceResult::FailureResources,
        );
    }
    service_set_state(m, u, ServiceState::StopPost);
}

fn state_to_kill_operation(m: &Manager, u: UnitIdx, state: ServiceState) -> KillOperation {
    match state {
        ServiceState::StopWatchdog | ServiceState::FinalWatchdog => KillOperation::Watchdog,
        ServiceState::StopSigterm if unit_has_job_type(m, u, JobType::Restart) => {
            KillOperation::Restart
        }
        ServiceState::StopSigterm | ServiceState::FinalSigterm => KillOperation::Terminate,
        ServiceState::StopSigkill | ServiceState::FinalSigkill => KillOperation::Kill,
        #[expect(
            clippy::unreachable,
            reason = "C returns an invalid operation, for which unit_kill_context() has assert_not_reached()"
        )]
        _ => unreachable!("no signal is sent in state {state}"),
    }
}

/// Sends the signal of `state`. If there is no process to wait for this goes on with the next state.
pub(super) fn service_enter_signal(
    m: &mut Manager,
    u: UnitIdx,
    state: ServiceState,
    f: ServiceResult,
) {
    use ServiceState::*;

    service_note_result(m, u, f);

    let kill_operation = state_to_kill_operation(m, u, state);
    let r = unit_kill_context(m, u, kill_operation)
        .map_err(|e| {
            log_unit_warning_errno!(m, u, e, "Failed to kill processes");
        })
        .and_then(|has_processes| {
            if has_processes {
                let s = m[u].service();
                let timeout = if kill_operation == KillOperation::Watchdog {
                    s.timeout_abort_usec()
                } else {
                    s.timeout_stop_usec
                };
                service_arm_timer(m, u, true, timeout).map_err(|e| {
                    log_unit_warning_errno!(m, u, e, "Failed to install timer");
                })?;
            }
            Ok(has_processes)
        });

    let send_sigkill = m[u].kill().send_sigkill;
    match (r, state) {
        (Ok(true), _) => service_set_state(m, u, state),
        (Ok(false), StopWatchdog | StopSigterm) if send_sigkill => {
            service_enter_signal(m, u, StopSigkill, ServiceResult::Success);
        }
        (Ok(false), StopWatchdog | StopSigterm | StopSigkill) => {
            service_enter_stop_post(m, u, ServiceResult::Success);
        }
        (Ok(false), FinalWatchdog | FinalSigterm) if send_sigkill => {
            service_enter_signal(m, u, FinalSigkill, ServiceResult::Success);
        }
        (Ok(false), _) => service_enter_dead(m, u, ServiceResult::Success, true),
        (Err(()), StopWatchdog | StopSigterm | StopSigkill) => {
            service_enter_stop_post(m, u, ServiceResult::FailureResources);
        }
        (Err(()), _) => service_enter_dead(m, u, ServiceResult::FailureResources, true),
    }
}

/// The service told us that it stops, as if it did so in response to SIGTERM.
pub(super) fn service_enter_stop_by_notify(m: &mut Manager, u: UnitIdx) {
    let timeout = m[u].service().timeout_stop_usec;
    if let Err(e) = service_arm_timer(m, u, true, timeout) {
        log_unit_warning_errno!(m, u, e, "Failed to install timer");
        return service_enter_signal(
            m,
            u,
            ServiceState::StopSigterm,
            ServiceResult::FailureResources,
        );
    }
    service_set_state(m, u, ServiceState::StopSigterm);
}

pub(super) fn service_enter_stop(m: &mut Manager, u: UnitIdx, f: ServiceResult) {
    service_note_result(m, u, f);

    let Some(command) = service_set_control_command(m, u, ServiceExecCommand::Stop) else {
        return service_enter_signal(m, u, ServiceState::StopSigterm, ServiceResult::Success);
    };
    let timeout = m[u].service().timeout_stop_usec;
    if let Err(e) = service_spawn_control(m, u, "service_enter_stop", command, timeout) {
        log_unit_warning_errno!(m, u, e, "Failed to spawn 'stop' task");
        return service_enter_signal(
            m,
            u,
            ServiceState::StopSigterm,
            ServiceResult::FailureResources,
        );
    }
    service_set_state(m, u, ServiceState::Stop);
}

fn service_good_except_bus_name(m: &Manager, u: UnitIdx) -> bool {
    match main_pid_good(m, u) {
        Ok(true) => true,
        Ok(false) if m[u].service().exit_type == ServiceExitType::Main => false,
        // There may be no main process at all, so what counts is whether there is any.
        _ => cgroup_good(m, u) != Ok(false),
    }
}

fn service_good(m: &Manager, u: UnitIdx) -> bool {
    let s = m[u].service();
    (s.kind != Some(ServiceType::Dbus) || s.bus_name_good) && service_good_except_bus_name(m, u)
}

pub(super) fn service_enter_exited_or_stop(m: &mut Manager, u: UnitIdx) {
    let s = m[u].service_mut();
    s.revalidate_runtime_begin_usec = USEC_INFINITY;
    if s.remain_after_exit {
        service_set_state(m, u, ServiceState::Exited);
    } else {
        service_enter_stop(m, u, ServiceResult::Success);
    }
}

pub(super) fn service_enter_running(m: &mut Manager, u: UnitIdx, f: ServiceResult) {
    service_note_result(m, u, f);
    service_unwatch_control_pid(m, u);

    let s = m[u].service();
    if s.result != ServiceResult::Success {
        service_enter_signal(m, u, ServiceState::StopSigterm, f);
    } else if service_good(m, u) {
        // What the service told us before is due now.
        match m[u].service().notify_state {
            Some(NotifyState::Reloading) => return service_enter_reload_by_notify(m, u),
            Some(NotifyState::Stopping) => return service_enter_stop_by_notify(m, u),
            _ => {}
        }

        service_set_state(m, u, ServiceState::Running);

        // The clock of RuntimeMaxSec= was stopped while the bus name was gone.
        let begin = std::mem::replace(
            &mut m[u].service_mut().revalidate_runtime_begin_usec,
            USEC_INFINITY,
        );
        let end = service_running_timeout(m, u);
        let remaining = if begin == USEC_INFINITY {
            USEC_INFINITY
        } else {
            usec_sub_unsigned(end, begin)
        };
        let r = if remaining == USEC_INFINITY {
            service_arm_timer(m, u, false, end)
        } else {
            service_arm_timer(m, u, true, remaining)
        };
        if let Err(e) = r {
            log_unit_warning_errno!(m, u, e, "Failed to install timer");
            service_enter_running(m, u, ServiceResult::FailureResources);
        }
    } else if s.kind == Some(ServiceType::Dbus)
        && !s.bus_name_good
        && service_good_except_bus_name(m, u)
    {
        // The deadline stays the same, no matter how often the broker reconnects.
        if s.state == ServiceState::RunningRevalidating {
            return;
        }
        log_unit_warning!(
            m,
            u,
            "D-Bus name {} vanished (possibly from an unsupported broker restart), giving it {} to return.",
            strna(s.bus_name.as_deref()),
            format_timespan(SERVICE_BUS_NAME_GRACE_USEC, USEC_PER_SEC)
        );
        if let Err(e) = service_arm_bus_name_grace_timer(m, u) {
            log_unit_warning_errno!(m, u, e, "Failed to arm D-Bus name grace timer");
            return service_enter_stop(m, u, ServiceResult::FailureResources);
        }
        let s = m[u].service_mut();
        if s.state == ServiceState::Running {
            s.revalidate_runtime_begin_usec = now(libc::CLOCK_MONOTONIC);
        }
        service_set_state(m, u, ServiceState::RunningRevalidating);
    } else {
        service_enter_exited_or_stop(m, u);
    }
}

pub(super) fn service_enter_start_post(m: &mut Manager, u: UnitIdx) {
    service_unwatch_control_pid(m, u);
    service_reset_watchdog(m, u);

    let Some(command) = service_set_control_command(m, u, ServiceExecCommand::StartPost) else {
        return service_enter_running(m, u, ServiceResult::Success);
    };
    let timeout = m[u].service().timeout_start_usec;
    if let Err(e) = service_spawn_control(m, u, "service_enter_start_post", command, timeout) {
        log_unit_warning_errno!(m, u, e, "Failed to spawn 'start-post' task");
        return service_enter_stop(m, u, ServiceResult::FailureResources);
    }
    service_set_state(m, u, ServiceState::StartPost);
}

pub(super) fn service_kill_control_process(m: &mut Manager, u: UnitIdx) {
    let pid = &m[u].service().control_pid;
    if !pidref_is_set(pid) {
        return;
    }
    if let Err(e) = pidref_kill_and_sigcont(pid, libc::SIGKILL) {
        let comm = pidref_get_comm(pid).ok();
        log_unit_debug_errno!(
            m,
            u,
            e,
            "Failed to kill control process {} ({}), ignoring",
            pid.pid,
            strna(comm.as_deref())
        );
    }
}

/// With SendSIGKILL=no a clean shutdown matters more than anything else. Such services, databases mostly,
/// may not expect a second instance besides what is left of the first one.
fn service_adverse_to_leftover_processes(m: &mut Manager, u: UnitIdx) -> Result {
    if unit_warn_leftover_processes(m, u, true) == Ok(true)
        && matches!(
            m[u].kill().kill_mode,
            KillMode::Mixed | KillMode::ControlGroup
        )
        && !m[u].kill().send_sigkill
    {
        log_unit_error!(
            m,
            u,
            "Will not start SendSIGKILL=no service of type KillMode=control-group or mixed while processes exist"
        );
        return Err(Errno::EBUSY);
    }
    Ok(())
}

pub(super) fn service_enter_start(m: &mut Manager, u: UnitIdx) {
    service_unwatch_control_pid(m, u);
    service_unwatch_main_pid(m, u);

    if service_setup_luo_sessions(m, u).is_err()
        || service_adverse_to_leftover_processes(m, u).is_err()
    {
        return service_enter_signal(
            m,
            u,
            ServiceState::StopSigterm,
            ServiceResult::FailureResources,
        );
    }

    let s = m[u].service_mut();
    let kind = s.kind;
    let command = s.first_command(ServiceExecCommand::Start);
    if kind == Some(ServiceType::Forking) {
        s.control_command_id = Some(ServiceExecCommand::Start);
        s.control_command = command;
        s.main_command = None;
    } else {
        s.control_command_id = None;
        s.control_command = None;
        s.main_command = command;
    }

    let Some(command) = command else {
        if kind != Some(ServiceType::Oneshot) {
            // The configuration must have changed in the meantime.
            log_unit_error!(m, u, "There's no 'start' task anymore we could start.");
            return service_enter_signal(
                m,
                u,
                ServiceState::StopSigterm,
                ServiceResult::FailureResources,
            );
        }
        // Never going directly from dead to dead, for SuccessAction= and others who act on that.
        service_set_state(m, u, ServiceState::Start);
        return service_enter_start_post(m, u);
    };

    let is_started_at_once = matches!(kind, Some(ServiceType::Simple | ServiceType::Idle));
    let timeout = if is_started_at_once {
        USEC_INFINITY
    } else {
        m[u].service().timeout_start_usec
    };
    let flags = service_exec_flags(
        m[u].service(),
        ServiceExecCommand::Start,
        ExecFlags::SETUP_CREDENTIALS_FRESH,
    );
    let pidref = match service_spawn(m, u, "service_enter_start", command, flags, timeout) {
        Ok(pidref) => pidref,
        Err(e) => {
            log_unit_warning_errno!(m, u, e, "Failed to spawn 'start' task");
            return service_enter_signal(
                m,
                u,
                ServiceState::StopSigterm,
                ServiceResult::FailureResources,
            );
        }
    };

    if kind == Some(ServiceType::Forking) {
        m[u].service_mut().control_pid = pidref;
        return service_set_state(m, u, ServiceState::Start);
    }

    let start_timestamp = m[u].service().command(command).exec_status.start_timestamp;
    let _ = service_set_main_pidref(m, u, pidref, Some(start_timestamp));
    if is_started_at_once {
        service_enter_start_post(m, u);
    } else {
        // Until the process exits for `Oneshot`, runs the binary for `Exec`, has the bus name for `Dbus`
        // or says that it is ready for the others.
        service_set_state(m, u, ServiceState::Start);
    }
}

pub(super) fn service_enter_start_pre(m: &mut Manager, u: UnitIdx) {
    let Some(command) = service_set_control_command(m, u, ServiceExecCommand::StartPre) else {
        return service_enter_start(m, u);
    };
    let timeout = m[u].service().timeout_start_usec;
    let r = service_adverse_to_leftover_processes(m, u).and_then(|()| {
        service_spawn_control(m, u, "service_enter_start_pre", command, timeout)
            .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to spawn 'start-pre' task"))
    });
    match r {
        Ok(()) => service_set_state(m, u, ServiceState::StartPre),
        Err(_) => service_enter_dead(m, u, ServiceResult::FailureResources, true),
    }
}

fn service_enter_condition(m: &mut Manager, u: UnitIdx) {
    let Some(command) = service_set_control_command(m, u, ServiceExecCommand::Condition) else {
        return service_enter_start_pre(m, u);
    };
    let timeout = m[u].service().timeout_start_usec;
    let r = service_adverse_to_leftover_processes(m, u).and_then(|()| {
        service_spawn_control(m, u, "service_enter_condition", command, timeout)
            .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to spawn 'exec-condition' task"))
    });
    match r {
        Ok(()) => service_set_state(m, u, ServiceState::Condition),
        Err(_) => service_enter_dead(m, u, ServiceResult::FailureResources, true),
    }
}

/// With `shortcut` a client asked for a start while we were waiting for the timer.
pub(super) fn service_enter_restart(m: &mut Manager, u: UnitIdx, shortcut: bool) {
    debug_assert_eq!(
        m[u].service().state,
        ServiceState::AutoRestart,
        "the service does not wait for a restart"
    );

    if !shortcut && unit_has_job_type(m, u, JobType::Stop) {
        log_unit_info!(
            m,
            u,
            "Stop job pending for unit, skipping automatic restart."
        );
        return;
    }

    // A start job for us and restart jobs for what is bound to us. With RestartMode=direct others are not
    // affected, but then the job that started us can still be there, as we have not been inactive since.
    // It must not absorb the new one.
    let is_direct = m[u].service().restart_mode == ServiceRestartMode::Direct;
    let mode = if is_direct {
        JobMode::Replace
    } else {
        JobMode::RestartDependencies
    };
    if let Err(e) = manager_add_job_full(
        m,
        JobType::Start,
        u,
        mode,
        TransactionAddFlags::REENQUEUE_ANCHOR,
        None,
    ) {
        log_unit_warning!(
            m,
            u,
            "Failed to schedule restart job: {}",
            e.bus_error_message()
        );
        return service_enter_dead(m, u, ServiceResult::FailureResources, false);
    }

    m[u].service_mut().n_restarts += 1;
    let n_restarts = m[u].service().n_restarts;
    log_unit_struct!(
        m,
        u,
        LOG_INFO,
        ["MESSAGE_ID" => SD_MESSAGE_UNIT_RESTART_SCHEDULED, "N_RESTARTS" => n_restarts],
        "{}: Scheduled restart job{}, restart counter is at {n_restarts}.",
        m[u].id,
        if shortcut { " immediately on client request" } else { "" }
    );

    service_set_state(m, u, ServiceState::AutoRestartQueued);
    unit_add_to_dbus_queue(m, u);
}

pub(super) fn service_propagate_reload(m: &mut Manager, u: UnitIdx) {
    if let Err(e) = manager_propagate_reload(m, u, JobMode::Fail) {
        log_unit_warning!(
            m,
            u,
            "Failed to schedule propagation of reload, ignoring: {}",
            e.bus_error_message()
        );
    }
}

/// The service told us that it reloads.
pub(super) fn service_enter_reload_by_notify(m: &mut Manager, u: UnitIdx) {
    let timeout = m[u].service().timeout_start_usec;
    if let Err(e) = service_arm_timer(m, u, true, timeout) {
        log_unit_warning_errno!(m, u, e, "Failed to install timer");
        return service_reload_finish(m, u, ServiceResult::FailureResources);
    }
    service_set_state(m, u, ServiceState::ReloadNotify);
    // Not during a reload that we asked for, so there can be no loop.
    service_propagate_reload(m, u);
}

pub(super) fn service_enter_reload_post(m: &mut Manager, u: UnitIdx) {
    let Some(command) = service_set_control_command(m, u, ServiceExecCommand::ReloadPost) else {
        return service_reload_finish(m, u, ServiceResult::Success);
    };
    let timeout = m[u].service().timeout_start_usec;
    if let Err(e) = service_spawn_control(m, u, "service_enter_reload_post", command, timeout) {
        log_unit_warning_errno!(m, u, e, "Failed to spawn 'reload-post' task");
        return service_reload_finish(m, u, ServiceResult::FailureResources);
    }
    service_set_state(m, u, ServiceState::ReloadPost);
}

/// `EOPNOTSUPP`, with a warning, if ReloadSignal= would kill the main process.
pub(super) fn service_check_reload_signal_handler(
    m: &Manager,
    u: UnitIdx,
    missing_suffix: &str,
    error_suffix: &str,
) -> Result {
    let s = m[u].service();
    let (pid, signal) = (&s.main_pid, s.reload_signal);
    if !pidref_is_set(pid) || matches!(signal, libc::SIGKILL | libc::SIGSTOP) {
        return Ok(());
    }

    let failed = |e: Errno, what: &str| {
        if e != Errno::ESRCH {
            log_unit_warning_errno!(m, u, e, "Failed to check for {what}{error_suffix}");
        }
        e
    };
    if pidref_has_sigcgt(pid, signal).map_err(|e| failed(e, "reload signal handler"))?
        // Blocked, that is received with signalfd() most likely.
        || pidref_has_sigblk(pid, signal).map_err(|e| failed(e, "blocked reload signal"))?
    {
        return Ok(());
    }
    log_unit_warning!(
        m,
        u,
        "Main process {} lacks handler for reload signal {}{missing_suffix}.",
        pid.pid,
        signal_to_string(signal)
    );
    Err(Errno::EOPNOTSUPP)
}

pub(super) fn service_enter_reload_signal(m: &mut Manager, u: UnitIdx) {
    let s = m[u].service();
    if s.kind != Some(ServiceType::NotifyReload) {
        return service_enter_reload_post(m, u);
    }

    if s.state == ServiceState::Reload {
        // ExecReload= ran, and we may have heard of the outcome already.
        match s.notify_state {
            Some(NotifyState::Reloading) => {
                return service_set_state(m, u, ServiceState::ReloadNotify);
            }
            Some(NotifyState::ReloadReady) => return service_enter_reload_post(m, u),
            _ => {}
        }
    }

    if !pidref_is_set(&s.main_pid) {
        return service_enter_reload_post(m, u);
    }

    let timeout = s.timeout_start_usec;
    if let Err(e) = service_arm_timer(m, u, true, timeout) {
        log_unit_warning_errno!(m, u, e, "Failed to install timer");
        return service_reload_finish(m, u, ServiceResult::FailureResources);
    }

    // This is a race, but what it finds are mistakes that are always there.
    let _ = service_check_reload_signal_handler(
        m,
        u,
        ", sending reload signal anyway",
        ", sending reload signal anyway",
    );

    let s = m[u].service();
    if let Err(e) = pidref_kill_and_sigcont(&s.main_pid, s.reload_signal) {
        log_unit_warning_errno!(m, u, e, "Failed to send reload signal");
        return service_reload_finish(m, u, ServiceResult::FailureResources);
    }
    service_set_state(m, u, ServiceState::ReloadSignal);
}

pub(super) fn service_enter_reload(m: &mut Manager, u: UnitIdx) {
    service_unwatch_control_pid(m, u);

    let s = m[u].service_mut();
    if matches!(
        s.notify_state,
        Some(NotifyState::Reloading | NotifyState::ReloadReady)
    ) {
        s.notify_state = None;
    }

    // The service has to report a reload that it began after this, so we do not mistake one for ours
    // that was going on anyway.
    s.reload_begin_usec = now(libc::CLOCK_MONOTONIC);

    let Some(command) = service_set_control_command(m, u, ServiceExecCommand::Reload) else {
        return service_enter_reload_signal(m, u);
    };
    let timeout = m[u].service().timeout_start_usec;
    if let Err(e) = service_spawn_control(m, u, "service_enter_reload", command, timeout) {
        log_unit_warning_errno!(m, u, e, "Failed to spawn 'reload' task");
        return service_reload_finish(m, u, ServiceResult::FailureResources);
    }
    service_set_state(m, u, ServiceState::Reload);
}

pub(super) fn service_get_effective_reload_credentials(m: &Manager, u: UnitIdx) -> bool {
    m[u].service()
        .refresh_on_reload_flags
        .contains(ServiceRefreshOnReload::CREDENTIALS)
        && exec_context_has_credentials(m[u].exec())
}

pub(super) fn service_get_effective_reload_extensions(m: &Manager, u: UnitIdx) -> bool {
    m[u].service()
        .refresh_on_reload_flags
        .contains(ServiceRefreshOnReload::EXTENSIONS)
        && service_can_reload_extensions(m, u, false)
}

fn exit(status: i32) -> ! {
    // SAFETY: a forked child must not run the exit handlers of the manager.
    unsafe { libc::_exit(status) }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkerError {
    Fork(Errno),
    Watch(Errno),
}

/// Runs `child` in a process of its own, for operations that may take long. That process is the control
/// process, without a command.
fn service_fork_worker(
    m: &mut Manager,
    u: UnitIdx,
    name: &str,
    what: &str,
    fork_error: &str,
    child: impl FnOnce(&mut Manager) -> i32,
) -> std::result::Result<(), WorkerError> {
    let worker = unit_fork_helper_process(m, u, name, false)
        .map_err(|e| WorkerError::Fork(log_unit_error_errno!(m, u, e, "{fork_error}")))?;
    let Some(worker) = worker else {
        let _context = log_context_push_unit(m, u);
        log_set_max_level(unit_get_log_level_max(&m[u]));
        exit(child(m))
    };
    unit_watch_pidref(m, u, &worker, true).map_err(|e| {
        WorkerError::Watch(log_unit_warning_errno!(
            m,
            u,
            e,
            "Failed to watch {what} helper process"
        ))
    })?;
    m[u].service_mut().control_pid = worker;
    Ok(())
}

/// There is no command, but there will be a control process.
fn service_prepare_worker(m: &mut Manager, u: UnitIdx) {
    service_unwatch_control_pid(m, u);
    let s = m[u].service_mut();
    s.control_command = None;
    s.control_command_id = None;
}

pub(super) fn service_enter_refresh_credentials(m: &mut Manager, u: UnitIdx) {
    if !service_get_effective_reload_credentials(m, u) {
        return service_enter_reload(m, u);
    }
    service_prepare_worker(m, u);

    let timeout = m[u].service().timeout_start_usec;
    if let Err(e) = service_arm_timer(m, u, true, timeout) {
        log_unit_warning_errno!(m, u, e, "Failed to install timer");
        return service_reload_finish(m, u, ServiceResult::FailureResources);
    }
    let r = service_fork_worker(
        m,
        u,
        "(sd-refresh-creds)",
        "credentials refresh",
        "Failed to fork process to refresh credentials",
        |m| match unit_refresh_credentials(m, u) {
            Err(e) if errno_is_privilege(e) => EXIT_NOPERMISSION,
            Err(_) => libc::EXIT_FAILURE,
            Ok(false) => EXIT_NOTINSTALLED,
            Ok(true) => libc::EXIT_SUCCESS,
        },
    );
    match r {
        Ok(()) => service_set_state(m, u, ServiceState::RefreshCredentials),
        Err(_) => service_reload_finish(m, u, ServiceResult::FailureResources),
    }
}

fn service_should_reload_extensions(m: &Manager, u: UnitIdx) -> bool {
    if !service_get_effective_reload_extensions(m, u) {
        return false;
    }
    if !pidref_is_set(&m[u].service().main_pid) {
        log_unit_debug!(
            m,
            u,
            "Not reloading extensions for service without main PID."
        );
        return false;
    }
    true
}

/// In the child process.
fn refresh_extensions(m: &Manager, u: UnitIdx) -> i32 {
    let c = m[u].exec();
    let p = RefreshExtensions {
        private_namespace_dir: "/run/systemd",
        incoming_dir: "/run/systemd/incoming",
        propagate_dir: &format!("/run/systemd/propagate/{}", m[u].id),
        runtime_scope: m.runtime_scope,
        extension_images: &c.extension_images,
        extension_directories: &c.extension_directories,
        extension_image_policy: c.extension_image_policy.as_ref(),
    };
    // No sysexts: these typically have the executables of the service, for which a reload does nothing.
    match refresh_extensions_in_namespace(
        &m[u].service().main_pid,
        "SYSTEMD_CONFEXT_HIERARCHIES",
        &p,
    ) {
        Err(e) => {
            log_unit_error_errno!(m, u, e, "Failed to refresh extensions in unit's namespace");
            libc::EXIT_FAILURE
        }
        Ok(()) => {
            log_unit_debug!(m, u, "Refreshed extensions in unit's namespace");
            libc::EXIT_SUCCESS
        }
    }
}

fn service_enter_refresh_extensions(m: &mut Manager, u: UnitIdx) {
    if !service_should_reload_extensions(m, u) {
        return service_enter_refresh_credentials(m, u);
    }
    service_prepare_worker(m, u);

    let timeout = m[u].service().timeout_start_usec;
    if let Err(e) = service_arm_timer(m, u, true, timeout) {
        log_unit_warning_errno!(m, u, e, "Failed to install timer");
        return service_reload_finish(m, u, ServiceResult::FailureResources);
    }
    let r = service_fork_worker(
        m,
        u,
        "(sd-refresh-extensions)",
        "extensions refresh",
        "Failed to fork process to refresh extensions in unit's namespace",
        |m| refresh_extensions(m, u),
    );
    match r {
        Ok(()) => service_set_state(m, u, ServiceState::RefreshExtensions),
        Err(_) => service_reload_finish(m, u, ServiceResult::FailureResources),
    }
}

/// `command` is the one after the control command.
pub(super) fn service_run_next_control(m: &mut Manager, u: UnitIdx, command: CommandRef) {
    use ServiceState::*;
    debug_assert_ne!(
        command.list,
        ServiceExecCommand::Start,
        "ExecStart= has no control command"
    );

    m[u].service_mut().control_command = Some(command);
    service_unwatch_control_pid(m, u);

    let s = m[u].service();
    let state = s.state;
    let timeout = if matches!(
        state,
        Condition | StartPre | Start | StartPost | Running | Reload | ReloadPost
    ) {
        s.timeout_start_usec
    } else {
        s.timeout_stop_usec
    };
    if let Err(e) = service_spawn_control(m, u, "service_run_next_control", command, timeout) {
        log_unit_warning_errno!(m, u, e, "Failed to spawn next control task");
        match state {
            Condition | StartPre | StartPost | Stop => {
                service_enter_signal(m, u, StopSigterm, ServiceResult::FailureResources);
            }
            StopPost => service_enter_dead(m, u, ServiceResult::FailureResources, true),
            Reload | ReloadPost => service_reload_finish(m, u, ServiceResult::FailureResources),
            _ => service_enter_stop(m, u, ServiceResult::FailureResources),
        }
    }
}

/// `command` is the one after the main command.
pub(super) fn service_run_next_main(m: &mut Manager, u: UnitIdx, command: CommandRef) {
    debug_assert_eq!(
        m[u].service().kind,
        Some(ServiceType::Oneshot),
        "only Type=oneshot has several main commands"
    );

    m[u].service_mut().main_command = Some(command);
    service_unwatch_main_pid(m, u);

    let s = m[u].service();
    let timeout = s.timeout_start_usec;
    let flags = service_exec_flags(s, ServiceExecCommand::Start, ExecFlags::SETUP_CREDENTIALS);
    match service_spawn(m, u, "service_run_next_main", command, flags, timeout) {
        Ok(pidref) => {
            let start_timestamp = m[u].service().command(command).exec_status.start_timestamp;
            let _ = service_set_main_pidref(m, u, pidref, Some(start_timestamp));
        }
        Err(e) => {
            log_unit_warning_errno!(m, u, e, "Failed to spawn next main task");
            service_enter_stop(m, u, ServiceResult::FailureResources);
        }
    }
}

pub(super) fn service_start(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    use ServiceState::*;

    if m[u].service().state == AutoRestart {
        // A client is in a hurry. The job has to be queued again, since its type changes.
        service_enter_restart(m, u, true);
        return Err(Errno::EAGAIN);
    }
    debug_assert!(
        matches!(
            m[u].service().state,
            Dead | Failed | DeadResourcesPinned | AutoRestartQueued
        ),
        "start of a service that is {}",
        m[u].service().state
    );

    unit_acquire_invocation_id(m, u)?;

    let s = m[u].service_mut();
    s.main_pid_known = false;
    s.main_pid_alien = false;
    s.forbid_restart = false;
    if s.state != AutoRestartQueued {
        s.n_restarts = 0;
    }

    s.result = ServiceResult::Success;
    s.reload_result = ServiceResult::Success;
    s.reload_begin_usec = USEC_INFINITY;
    s.revalidate_runtime_begin_usec = USEC_INFINITY;

    s.status_text = None;
    s.status_errno = 0;
    s.status_bus_error = None;
    s.status_varlink_error = None;

    s.notify_access_override = None;
    s.notify_state = None;

    s.watchdog_original_usec = s.watchdog_usec;
    s.watchdog_override_enable = false;
    s.watchdog_override_usec = USEC_INFINITY;

    exec_command_reset_status_list_array(&mut s.exec_command);
    s.main_exec_status = ExecStatus::default();

    if m[u].cgroup_runtime.is_some() {
        unit_cgroup_disable_all_controllers(m, u);
        if let Some(crt) = &mut m[u].cgroup_runtime {
            crt.reset_accounting = true;
        }
    }

    service_enter_condition(m, u);
    Ok(true)
}

/// Answers the client that asked for the mount.
pub(super) fn service_live_mount_finish(
    m: &mut Manager,
    u: UnitIdx,
    f: ServiceResult,
    error: &str,
) {
    let s = m[u].service_mut();
    s.live_mount_result = f;
    let Some(request) = s.mount_request.take() else {
        return;
    };

    let member = strna(request.member());
    if f == ServiceResult::Success {
        let _ = request.reply_method_return(&());
        log_unit_debug!(m, u, "'{member}' method succeeded");
    } else {
        let message = format!("method '{member}' for unit '{}' failed", m[u].id);
        let _ = request.reply_method_error(&Error::new(error, message));
        log_unit_debug!(m, u, "'{member}' method failed: {error}");
    }
}

pub(super) fn service_reload_finish(m: &mut Manager, u: UnitIdx, f: ServiceResult) {
    let s = m[u].service_mut();
    s.reload_result = f;
    s.reload_begin_usec = USEC_INFINITY;
    // Or service_enter_running() would take it for a new reload.
    if s.notify_state == Some(NotifyState::Reloading) {
        s.notify_state = None;
    }
    service_enter_running(m, u, ServiceResult::Success);
}

pub(super) fn service_stop(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    use ServiceState::*;

    m[u].service_mut().forbid_restart = true;

    let state = m[u].service().state;
    match state {
        // On it already.
        Stop | StopSigterm | StopSigkill | StopPost | FinalWatchdog | FinalSigterm
        | FinalSigkill => {}

        AutoRestart | AutoRestartQueued => {
            let state = service_determine_dead_state(m[u].service());
            service_set_state(m, u, state);
        }

        // Something is running, do not bother with ExecStop=.
        Mounting | RefreshExtensions | RefreshCredentials | Condition | StartPre | Start
        | StartPost | Reload | ReloadSignal | ReloadNotify | ReloadPost | StopWatchdog => {
            if state == Mounting {
                service_live_mount_finish(
                    m,
                    u,
                    ServiceResult::FailureProtocol,
                    BUS_ERROR_UNIT_INACTIVE,
                );
            }
            if matches!(state, Mounting | RefreshExtensions | RefreshCredentials) {
                service_kill_control_process(m, u);
            }
            service_enter_signal(m, u, StopSigterm, ServiceResult::Success);
        }

        Cleaning => service_enter_signal(m, u, FinalSigkill, ServiceResult::Success),

        Running | RunningRevalidating | Exited => {
            service_enter_stop(m, u, ServiceResult::Success);
            return Ok(true);
        }

        #[expect(
            clippy::unreachable,
            reason = "unit_stop() leaves inactive units alone, C has assert_not_reached() here"
        )]
        DeadBeforeAutoRestart | FailedBeforeAutoRestart | Dead | Failed | DeadResourcesPinned => {
            unreachable!("unit_stop() does not stop a unit in state {state}")
        }
    }
    Ok(false)
}

pub(super) fn service_reload(m: &mut Manager, u: UnitIdx) -> Result<bool> {
    let s = m[u].service_mut();
    debug_assert!(
        matches!(
            s.state,
            ServiceState::Running | ServiceState::RunningRevalidating | ServiceState::Exited
        ),
        "reload of a service that is {}",
        s.state
    );
    s.reload_result = ServiceResult::Success;
    s.refreshed_mask = ServiceRefreshOnReload::empty();
    service_enter_refresh_extensions(m, u);
    Ok(true)
}

/// In the child process.
fn mount_in_namespace(m: &Manager, u: UnitIdx, mount: &LiveMount) -> i32 {
    let (src, dst) = (mount.source, mount.destination);
    let mut flags = MountInNamespaceFlags::empty();
    flags.set(MountInNamespaceFlags::READ_ONLY, mount.read_only);
    flags.set(
        MountInNamespaceFlags::MAKE_FILE_OR_DIRECTORY,
        mount.make_file_or_directory,
    );

    let main_pid = &m[u].service().main_pid;
    let r = if mount.is_image {
        let policy = m[u]
            .exec()
            .mount_image_policy
            .clone()
            .unwrap_or(IMAGE_POLICY_SERVICE);
        mount_image_in_namespace(main_pid, src, dst, flags, mount.options, &policy)
    } else {
        bind_mount_in_namespace(main_pid, src, dst, flags)
    };
    match r {
        Err(e) => {
            log_unit_error_errno!(
                m,
                u,
                e,
                "Failed to mount '{src}' on '{dst}' in unit's namespace"
            );
            libc::EXIT_FAILURE
        }
        Ok(()) => {
            log_unit_debug!(m, u, "Mounted '{src}' on '{dst}' in unit's namespace");
            libc::EXIT_SUCCESS
        }
    }
}

/// Returns the error and, for the client, what it was that failed.
fn service_fork_mount_worker(
    m: &mut Manager,
    u: UnitIdx,
    mount: &LiveMount,
) -> std::result::Result<(), (Errno, &'static str)> {
    let fork_error = format!(
        "Failed to fork process to mount '{}' on '{}' in unit's namespace",
        mount.source, mount.destination
    );
    service_fork_worker(m, u, "(sd-mount-in-ns)", "live mount", &fork_error, |m| {
        mount_in_namespace(m, u, mount)
    })
    .map_err(|e| match e {
        WorkerError::Fork(e) => (e, "failed to fork off helper process into namespace"),
        WorkerError::Watch(e) => (e, "failed to watch live mount helper process"),
    })
}

pub(super) fn service_live_mount(
    m: &mut Manager,
    u: UnitIdx,
    mount: &LiveMount,
) -> std::result::Result<(), sd_bus::Error> {
    let (src, dst) = (mount.source, mount.destination);
    let s = m[u].service();
    debug_assert!(
        s.mount_request.is_none(),
        "an earlier live mount is not finished"
    );

    let what = format!("Live mounting '{src}' on '{dst}' for unit '{}'", m[u].id);
    if s.state != ServiceState::Running || !pidref_is_set(&s.main_pid) {
        log_unit_warning!(m, u, "Service is not running, cannot live mount.");
        return Err(Error::new(
            BUS_ERROR_UNIT_INACTIVE,
            format!("{what} cannot be scheduled: service not running"),
        ));
    }
    let runtime_prefix = m.prefix[ExecDirectoryType::Runtime as usize]
        .as_deref()
        .unwrap_or_default();
    if mount_point_is_credentials(runtime_prefix, dst) {
        log_unit_warning!(
            m,
            u,
            "Refusing to live mount over credential mount '{dst}'."
        );
        return Err(Error::new(
            SD_BUS_ERROR_INVALID_ARGS,
            format!("{what} cannot be scheduled: cannot mount over credential mount"),
        ));
    }
    if path_startswith_set(dst, &m[u].exec().inaccessible_paths).is_some() {
        log_unit_warning!(
            m,
            u,
            "{dst} is not accessible to this unit, cannot live mount."
        );
        return Err(Error::new(
            SD_BUS_ERROR_INVALID_ARGS,
            format!("{what} cannot be scheduled: destination is not accessible to this unit"),
        ));
    }

    service_prepare_worker(m, u);
    m[u].service_mut().live_mount_result = ServiceResult::Success;

    // Opening an image can take long, so a child process does it. The client gets the answer once that
    // is done, and knows that the mount is there then.
    let timeout = m[u].service().timeout_start_usec;
    let r = match service_arm_timer(m, u, true, timeout) {
        Err(e) => Err((
            log_unit_error_errno!(m, u, e, "Failed to install timer"),
            "failed to install timer",
        )),
        Ok(()) => service_fork_mount_worker(m, u, mount),
    };
    if let Err((e, problem)) = r {
        m[u].service_mut().live_mount_result = ServiceResult::FailureResources;
        service_enter_running(m, u, ServiceResult::Success);
        return Err(Error::from_errno(
            e,
            format!("{what}: {problem}: {}", strerror(e)),
        ));
    }

    m[u].service_mut().mount_request = Some(mount.message.clone());
    service_set_state(m, u, ServiceState::Mounting);
    Ok(())
}

pub(super) fn service_can_live_mount(
    m: &mut Manager,
    u: UnitIdx,
) -> std::result::Result<(), sd_bus::Error> {
    if exec_needs_mount_namespace(m[u].exec(), None) {
        return Ok(());
    }
    Err(Error::new(
        SD_BUS_ERROR_INVALID_ARGS,
        format!(
            "Unit '{}' not running in private mount namespace, cannot live mount.",
            m[u].id
        ),
    ))
}
