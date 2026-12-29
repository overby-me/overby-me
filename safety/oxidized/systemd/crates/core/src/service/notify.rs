//! sd_notify() messages, and the watchdog, which these feed.

use std::rc::Rc;

use sd_basic::daemon_util::fdstore_detected;
use sd_basic::errno::errno_is_not_supported;
use sd_basic::escape::cescape;
use sd_basic::fd_util::fdname_is_valid;
use sd_basic::fdset::FdSet;
use sd_basic::log::{LOG_NOTICE, LOG_WARNING};
use sd_basic::parse_util::{parse_errno, safe_atou64};
use sd_basic::pidref::{
    PidRef, pidref_acquire_pidfd_id, pidref_equal, pidref_is_set, pidref_set_pidfd_consume,
    pidref_set_pidstr,
};
use sd_basic::string_util::{
    StringSafeFlags, empty_to_na, empty_to_null, free_and_strdup, string_is_safe,
};
use sd_basic::strv::{strv_contains, strv_find_startswith, strv_join};
use sd_basic::time::{
    DualTimestamp, USEC_INFINITY, Usec, format_timespan, now, timestamp_is_set, usec_add,
};
use sd_basic::unit_def::{FreezerState, NotifyAccess, ServiceState};
use sd_basic::utf8::utf8_is_valid;
use sd_basic::{Errno, Result};
use sd_event::{Enabled, Fired, SourceId};

use super::*;
use crate::manager::{EVENT_PRIORITY_SERVICE_WATCHDOG, Manager};
use crate::unit::{Ucred, UnitIdx, unit_add_to_dbus_queue};

const STATUS_TEXT_MAX: usize = 16 * 1024;

fn service_override_notify_access(m: &mut Manager, u: UnitIdx, access: Option<NotifyAccess>) {
    m[u].service_mut().notify_access_override = access;
    log_unit_debug!(m, u, "notify_access={}", m[u].service().notify_access);
    log_unit_debug!(
        m,
        u,
        "notify_access_override={}",
        access.map_or("(null)", NotifyAccess::as_str)
    );
}

pub(super) fn service_stop_watchdog(m: &mut Manager, u: UnitIdx) {
    service_drop_source(m, u, |s| &mut s.watchdog_event_source);
    m[u].service_mut().watchdog_timestamp = DualTimestamp::NULL;
}

pub(super) fn service_start_watchdog(m: &mut Manager, u: UnitIdx) {
    let s = m[u].service();
    let watchdog_usec = s.effective_watchdog_usec();
    if !timestamp_is_set(watchdog_usec) {
        return service_stop_watchdog(m, u);
    }
    let at = usec_add(s.watchdog_timestamp.monotonic, watchdog_usec);

    let r = if let Some(source) = s.watchdog_event_source {
        if let Err(e) = m.event.set_time(source, at) {
            log_unit_warning_errno!(m, u, e, "Failed to reset watchdog timer");
            return;
        }
        m.event.set_enabled(source, Enabled::OneShot)
    } else {
        let handler = Rc::new(move |m: &mut Manager, _: SourceId, _: Fired| {
            service_dispatch_watchdog(m, u);
            Ok(())
        });
        let source = match m.event.add_time(libc::CLOCK_MONOTONIC, at, 0, handler) {
            Ok(source) => source,
            Err(e) => {
                log_unit_warning_errno!(m, u, e, "Failed to add watchdog timer");
                return;
            }
        };
        m[u].service_mut().watchdog_event_source = Some(source);
        m.event.set_description(source, "service-watchdog");
        // After all else that might be a sign of life.
        m.event
            .set_priority(source, EVENT_PRIORITY_SERVICE_WATCHDOG)
    };
    if let Err(e) = r {
        log_unit_warning_errno!(m, u, e, "Failed to install watchdog timer");
    }
}

pub(super) fn service_reset_watchdog(m: &mut Manager, u: UnitIdx) {
    let freezer_state = m[u].freezer_state;
    if freezer_state.objective() != FreezerState::Running {
        log_unit_debug!(
            m,
            u,
            "Service is currently {freezer_state}, skipping resetting watchdog."
        );
        return;
    }
    m[u].service_mut().watchdog_timestamp = DualTimestamp::now();
    service_start_watchdog(m, u);
}

fn service_override_watchdog_timeout(m: &mut Manager, u: UnitIdx, watchdog_override_usec: Usec) {
    let s = m[u].service_mut();
    s.watchdog_override_enable = true;
    s.watchdog_override_usec = watchdog_override_usec;
    service_reset_watchdog(m, u);

    let s = m[u].service();
    log_unit_debug!(m, u, "watchdog_usec={}", s.watchdog_usec);
    log_unit_debug!(m, u, "watchdog_override_usec={}", s.watchdog_override_usec);
}

fn service_dispatch_watchdog(m: &mut Manager, u: UnitIdx) {
    let limit = format_timespan(m[u].service().effective_watchdog_usec(), 1);
    if m.service_watchdogs {
        log_unit_error!(m, u, "Watchdog timeout (limit {limit})!");
        service_enter_signal(
            m,
            u,
            ServiceState::StopWatchdog,
            ServiceResult::FailureWatchdog,
        );
    } else {
        log_unit_warning!(
            m,
            u,
            "Watchdog disabled! Ignoring watchdog timeout (limit {limit})!"
        );
    }
}

/// The service says that something is wrong with itself.
fn service_force_watchdog(m: &mut Manager, u: UnitIdx) {
    if !m.service_watchdogs {
        return;
    }
    let status = m[u].service().status_text.as_deref().unwrap_or("<unset>");
    log_unit_error!(m, u, "Watchdog request (last status: {status})!");
    service_enter_signal(
        m,
        u,
        ServiceState::StopWatchdog,
        ServiceResult::FailureWatchdog,
    );
}

/// Only ever later, never earlier than it is set to.
fn service_extend_event_source_timeout(
    m: &mut Manager,
    u: UnitIdx,
    source: Option<SourceId>,
    extended: Usec,
) {
    let Some(source) = source else { return };
    let description = m.event.description(source);
    match m.event.time(source) {
        Err(e) => {
            log_unit_warning_errno!(
                m,
                u,
                e,
                "Failed to retrieve timeout time for event source '{description}', ignoring"
            );
        }
        Ok(current) if current >= extended => {}
        Ok(_) => {
            if let Err(e) = m.event.set_time(source, extended) {
                log_unit_warning_errno!(
                    m,
                    u,
                    e,
                    "Failed to set timeout time for event source '{description}', ignoring"
                );
            }
        }
    }
}

fn service_extend_timeout(m: &mut Manager, u: UnitIdx, extend_timeout_usec: Usec) {
    if !timestamp_is_set(extend_timeout_usec) {
        return;
    }
    let extended = usec_add(now(libc::CLOCK_MONOTONIC), extend_timeout_usec);
    let s = m[u].service();
    let (timer, watchdog) = (s.timer_event_source, s.watchdog_event_source);
    service_extend_event_source_timeout(m, u, timer, extended);
    service_extend_event_source_timeout(m, u, watchdog, extended);
}

fn service_notify_message_authorized(m: &Manager, u: UnitIdx, pid: &PidRef) -> bool {
    let s = m[u].service();
    let nr = pid.pid;
    let (main, control) = (&s.main_pid, &s.control_pid);
    match s.effective_notify_access() {
        NotifyAccess::None => {
            // The only one that is a mistake in the configuration.
            log_unit_warning!(
                m,
                u,
                "Got notification message from PID {nr}, but reception is disabled"
            );
            return false;
        }
        NotifyAccess::All => return true,
        NotifyAccess::Main if pidref_equal(pid, main) => return true,
        NotifyAccess::Exec if pidref_equal(pid, main) || pidref_equal(pid, control) => return true,
        NotifyAccess::Main | NotifyAccess::Exec => {}
    }

    let is_exec = s.effective_notify_access() == NotifyAccess::Exec;
    let permitted = match (pidref_is_set(main), is_exec && pidref_is_set(control)) {
        (true, true) => format!("main PID {} and control PID {}", main.pid, control.pid),
        (true, false) => format!("main PID {}", main.pid),
        (false, true) => format!("control PID {}", control.pid),
        (false, false) if is_exec => {
            "main PID and control PID which are currently not known".to_owned()
        }
        (false, false) => "main PID which is currently not known".to_owned(),
    };
    log_unit_debug!(
        m,
        u,
        "Got notification message from PID {nr}, but reception only permitted for {permitted}"
    );
    false
}

/// MAINPIDFD=1, or MAINPID= with an optional MAINPIDFDID=.
fn service_notify_message_parse_new_pid(
    m: &Manager,
    u: UnitIdx,
    tags: &[String],
    fds: &mut FdSet,
) -> Result<Option<PidRef>> {
    if strv_contains(tags, "MAINPIDFD=1") {
        let fd = if fds.len() == 1 {
            fds.steal_first()
        } else {
            None
        };
        let Some(fd) = fd else {
            let n = if fds.is_empty() {
                "no"
            } else {
                "more than one"
            };
            log_unit_warning!(m, u, "Got MAINPIDFD=1 with {n} fd, ignoring.");
            return Err(Errno::EINVAL);
        };
        return pidref_set_pidfd_consume(fd).map(Some).map_err(|e| {
            log_unit_warning_errno!(
                m,
                u,
                e,
                "Failed to create reference to received new main pidfd"
            )
        });
    }

    let Some(e) = strv_find_startswith(tags, "MAINPID=") else {
        return Ok(None);
    };
    let pidref = pidref_set_pidstr(e).map_err(|error| {
        log_unit_warning_errno!(
            m,
            u,
            error,
            "Failed to parse MAINPID={e} field in notification message, ignoring"
        )
    })?;

    let Some(e) = strv_find_startswith(tags, "MAINPIDFDID=") else {
        return Ok(Some(pidref));
    };
    let pidfd_id = safe_atou64(e).inspect_err(|r| {
        log_unit_warning_errno_field!(
            m,
            u,
            r,
            "Failed to parse MAINPIDFDID= in notification message, refusing: {e}"
        );
    })?;
    if let Err(error) = pidref_acquire_pidfd_id(&pidref) {
        if !errno_is_not_supported(error) {
            log_unit_warning_errno!(
                m,
                u,
                error,
                "Failed to acquire pidfd id of process {}, not validating MAINPIDFDID={pidfd_id}",
                pidref.pid
            );
        }
        return Ok(Some(pidref));
    }
    if pidref.fd_id.get() != pidfd_id {
        log_unit_warning!(
            m,
            u,
            "PIDFD ID of process {} ({}) mismatches with received MAINPIDFDID={pidfd_id}, not changing main PID.",
            pidref.pid,
            pidref.fd_id.get()
        );
        return Err(Errno::ESRCH);
    }
    Ok(Some(pidref))
}

/// STOPPING=, READY= and RELOADING=, where the former win over the latter.
fn service_notify_message_process_state(m: &mut Manager, u: UnitIdx, tags: &[String]) {
    use ServiceState::*;

    let monotonic_usec = match strv_find_startswith(tags, "MONOTONIC_USEC=") {
        None => USEC_INFINITY,
        Some(e) => safe_atou64(e).unwrap_or_else(|r| {
            log_unit_warning_errno_field!(
                m,
                u,
                r,
                "Failed to parse MONOTONIC_USEC= field in notification message, ignoring: {e}"
            );
            USEC_INFINITY
        }),
    };
    let is_reloading = strv_contains(tags, "RELOADING=1");
    // Type=notify-reload has to include the time, which proves that the reload began after we had asked
    // for it.
    let is_reload_answer = |s: &Service| {
        s.state == ReloadSignal
            && monotonic_usec != USEC_INFINITY
            && monotonic_usec >= s.reload_begin_usec
    };

    if strv_contains(tags, "STOPPING=1") {
        let s = m[u].service_mut();
        s.notify_state = Some(NotifyState::Stopping);
        if matches!(
            s.state,
            Running
                | RunningRevalidating
                | RefreshExtensions
                | RefreshCredentials
                | ReloadSignal
                | ReloadNotify
        ) {
            service_enter_stop_by_notify(m, u);
        }
        return;
    }

    if strv_contains(tags, "READY=1") {
        let s = m[u].service();
        if s.notify_state == Some(NotifyState::Stopping) {
            log_unit_error!(
                m,
                u,
                "Service must stop after STOPPING=1 notification, refusing attempted transition to READY."
            );
            return;
        }
        if s.kind == Some(ServiceType::NotifyReload)
            && s.state == Start
            && service_check_reload_signal_handler(m, u, ", refusing service startup", ", ignoring")
                == Err(Errno::EOPNOTSUPP)
        {
            return service_enter_signal(m, u, StopSigterm, ServiceResult::FailureProtocol);
        }

        let s = m[u].service_mut();
        s.notify_state = Some(if s.notify_state == Some(NotifyState::Reloading) {
            NotifyState::ReloadReady
        } else {
            NotifyState::Ready
        });

        // Both in one message: the reload is over already.
        if is_reloading {
            if is_reload_answer(s) {
                service_enter_reload_post(m, u);
            } else if matches!(s.state, Running | RunningRevalidating) {
                service_propagate_reload(m, u);
            }
        }

        let s = m[u].service();
        if matches!(
            s.kind,
            Some(ServiceType::Notify | ServiceType::NotifyReload)
        ) && s.state == Start
        {
            service_enter_start_post(m, u);
        }
        if m[u].service().state == ReloadNotify {
            service_enter_reload_post(m, u);
        }
    } else if is_reloading {
        let s = m[u].service_mut();
        if s.notify_state == Some(NotifyState::Stopping) {
            log_unit_error!(
                m,
                u,
                "Service must stop after STOPPING=1 notification, refusing attempted transition to RELOADING."
            );
            return;
        }
        s.notify_state = Some(NotifyState::Reloading);

        // Not service_enter_reload_by_notify(), as we asked for the reload: it was propagated then, and
        // the timeout began then.
        if is_reload_answer(s) {
            service_set_state(m, u, ReloadNotify);
        }
        // While the bus name is gone it has to wait, service_enter_running() will look at `notify_state`.
        if m[u].service().state == Running {
            service_enter_reload_by_notify(m, u);
        }
    }
}

/// Returns true if this changed the main process.
fn service_notify_message_change_main_pid(
    m: &mut Manager,
    u: UnitIdx,
    ucred: &Ucred,
    tags: &[String],
    fds: &mut FdSet,
) -> bool {
    use ServiceState::*;

    let Ok(Some(new_main_pid)) = service_notify_message_parse_new_pid(m, u, tags, fds) else {
        return false;
    };
    let nr = new_main_pid.pid;
    let s = m[u].service();
    if !matches!(
        s.state,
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
            | Stop
            | StopSigterm
    ) || (s.main_pid_known && pidref_equal(&new_main_pid, &s.main_pid))
    {
        return false;
    }

    match service_is_suitable_main_pid(m, u, &new_main_pid, LOG_WARNING) {
        Ok(true) => {}
        Ok(false) if ucred.uid == 0 => {
            log_unit_debug!(
                m,
                u,
                "New main PID {nr} does not belong to service, but we'll accept it as the request to change it came from a privileged process."
            );
        }
        Ok(false) => {
            log_unit_warning!(
                m,
                u,
                "New main PID {nr} does not belong to service, refusing."
            );
            return false;
        }
        Err(_) => return false,
    }

    let _ = service_set_main_pidref(m, u, new_main_pid, None);
    if let Err(e) = service_watch_main_pid(m, u, false) {
        log_unit_warning_errno!(m, u, e, "Failed to watch new main PID {nr} for service");
    }
    true
}

pub(super) fn service_notify_message(
    m: &mut Manager,
    u: UnitIdx,
    pidref: &PidRef,
    ucred: &Ucred,
    tags: &[String],
    fds: &mut FdSet,
) {
    if !service_notify_message_authorized(m, u, pidref) {
        return;
    }
    log_unit_debug!(
        m,
        u,
        "Got notification message from PID {}: {}",
        pidref.pid,
        empty_to_na(Some(&strv_join(tags, ", ")))
    );

    let mut notify_dbus = service_notify_message_change_main_pid(m, u, ucred, tags, fds);

    service_notify_message_process_state(m, u, tags);

    if let Some(e) = strv_find_startswith(tags, "STATUS=") {
        let mut status = empty_to_null(Some(e));
        // The size of a datagram is limited to less than that.
        if e.len() > STATUS_TEXT_MAX {
            log_unit_warning!(
                m,
                u,
                "Status message overly long ({} > {STATUS_TEXT_MAX}), ignoring.",
                e.len()
            );
            status = None;
        } else if !utf8_is_valid(e) {
            // Stricter than `str`, and D-Bus would not take it.
            log_unit_warning!(
                m,
                u,
                "Status message in notification message is not UTF-8 clean, ignoring."
            );
            status = None;
        }
        notify_dbus |= free_and_strdup(&mut m[u].service_mut().status_text, status);
    }

    if let Some(e) = strv_find_startswith(tags, "NOTIFYACCESS=") {
        let access = NotifyAccess::from_string(e);
        if access.is_none() {
            log_unit_warning_errno!(
                m,
                u,
                Errno::EINVAL,
                "Failed to parse NOTIFYACCESS= field value '{e}' in notification message, ignoring"
            );
        }
        // Whoever may send this may also relax it. What we do not understand resets it.
        if access != Some(m[u].service().effective_notify_access()) {
            service_override_notify_access(m, u, access);
            notify_dbus = true;
        }
    }

    if let Some(e) = strv_find_startswith(tags, "ERRNO=") {
        match parse_errno(e) {
            Err(error) => {
                log_unit_warning_errno!(
                    m,
                    u,
                    error,
                    "Failed to parse ERRNO= field value '{e}' in notification message"
                );
            }
            Ok(status_errno) => {
                notify_dbus |= m[u].service().status_errno != status_errno;
                m[u].service_mut().status_errno = status_errno;
            }
        }
    }

    type StatusField = fn(&mut Service) -> &mut Option<String>;
    let status_errors: [(&str, StatusField); 2] = [
        ("BUSERROR=", |s| &mut s.status_bus_error),
        ("VARLINKERROR=", |s| &mut s.status_varlink_error),
    ];
    for (tag, field) in status_errors {
        let Some(e) = strv_find_startswith(tags, tag) else {
            continue;
        };
        if !e.is_empty() && !string_is_safe(e, StringSafeFlags::ASCII) {
            log_unit_warning!(m, u, "Got invalid {tag} string, ignoring: {}", cescape(e));
        } else {
            notify_dbus |= free_and_strdup(field(m[u].service_mut()), empty_to_null(Some(e)));
        }
    }

    if let Some(e) = strv_find_startswith(tags, "EXTEND_TIMEOUT_USEC=") {
        match safe_atou64(e) {
            Ok(usec) => service_extend_timeout(m, u, usec),
            Err(_) => log_unit_warning!(m, u, "Failed to parse EXTEND_TIMEOUT_USEC={e}"),
        }
    }

    match strv_find_startswith(tags, "WATCHDOG=") {
        None => {}
        Some("1") => service_reset_watchdog(m, u),
        Some("trigger") => service_force_watchdog(m, u),
        Some(_) => log_unit_warning!(m, u, "Passed WATCHDOG= field is invalid, ignoring."),
    }

    if let Some(e) = strv_find_startswith(tags, "WATCHDOG_USEC=") {
        match safe_atou64(e) {
            Ok(usec) => service_override_watchdog_timeout(m, u, usec),
            Err(_) => log_unit_warning!(m, u, "Failed to parse WATCHDOG_USEC={e}"),
        }
    }

    let s = m[u].service();
    if strv_contains(tags, "RESTART_RESET=1")
        && matches!(
            s.state,
            ServiceState::Running | ServiceState::RunningRevalidating | ServiceState::Stop
        )
    {
        log_unit_struct!(
            m,
            u,
            LOG_NOTICE,
            ["N_RESTARTS" => 0],
            "{}: Got RESTART_RESET=1, resetting restart counter from {}.",
            m[u].id,
            s.n_restarts
        );
        m[u].service_mut().n_restarts = 0;
        notify_dbus = true;
    }

    // The name is optional for adding, as it was not there at first.
    let name = strv_find_startswith(tags, "FDNAME=");
    let valid_name = name.filter(|name| fdname_is_valid(name));
    if strv_contains(tags, "FDSTOREREMOVE=1") {
        match valid_name {
            Some(name) => service_remove_fd_store(m, u, name),
            None => log_unit_warning!(
                m,
                u,
                "FDSTOREREMOVE=1 requested, but no valid file descriptor name passed, ignoring."
            ),
        }
    } else if strv_contains(tags, "FDSTORE=1") {
        if name.is_some() && valid_name.is_none() {
            log_unit_warning!(m, u, "Passed FDNAME= name is invalid, ignoring.");
        }
        let do_poll = !strv_contains(tags, "FDPOLL=0");
        let _ = service_add_fd_store_set(m, u, fds, valid_name, do_poll, fdstore_detected());
    }

    if notify_dbus {
        unit_add_to_dbus_queue(m, u);
    }
}
