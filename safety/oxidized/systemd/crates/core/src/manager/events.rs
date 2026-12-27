//! The handlers of the manager's event sources.

use std::os::fd::{AsFd, AsRawFd};

use sd_basic::common_signal::{self as signal_command, SignalInfo, sigrtmin18_handler};
use sd_basic::exit_status::{ExitStatusClass, exit_status_to_string};
use sd_basic::log::{LOG_DEBUG, LOG_INFO, LOG_WARNING, LogTarget};
use sd_basic::notify_recv::notify_recv_with_fds_strv;
use sd_basic::pidref::{PidRef, pidref_set_pid, pidref_set_pidfd_consume, waitid_status};
use sd_basic::process_util::{
    pid_get_comm, pid_is_valid, sigchld_code_to_string, siginfo_code_is_dead,
};
use sd_basic::sd_messages::SD_MESSAGE_TIME_CHANGE;
use sd_basic::signal_util::{si_code_from_process, signal_to_string};
use sd_basic::socket_util::{ReceivedMessage, cmsg_space, recvmsg_safe};
use sd_basic::special::{
    FALLBACK_CTRL_ALT_DEL_TARGET, SPECIAL_CTRL_ALT_DEL_TARGET, SPECIAL_DBUS_SERVICE,
    SPECIAL_DEFAULT_TARGET, SPECIAL_EMERGENCY_TARGET, SPECIAL_EXIT_TARGET, SPECIAL_HALT_TARGET,
    SPECIAL_KBREQUEST_TARGET, SPECIAL_KEXEC_TARGET, SPECIAL_POWEROFF_TARGET, SPECIAL_REBOOT_TARGET,
    SPECIAL_RESCUE_TARGET, SPECIAL_SIGPWR_TARGET, SPECIAL_SOFT_REBOOT_TARGET,
};
use sd_basic::time::{DualTimestamp, get_tzname};
use sd_basic::unit_def::JobMode;
use sd_basic::unit_name::UNIT_NAME_MAX;
use sd_basic::user_util::{gid_is_valid, uid_is_valid};
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_full, log_full_errno_field, log_info,
    log_struct, log_warning, log_warning_errno,
};
use sd_event::{Enabled, Fired};

use super::jobs::manager_add_job_by_name_or_warn_with_fallback;
use super::settings::{
    manager_override_log_level, manager_override_log_target, manager_restore_original_log_level,
    manager_restore_original_log_target,
};
use super::setup::{
    manager_dbus_is_running, manager_read_timezone_stat, manager_setup_time_change,
    manager_setup_timezone_change,
};
use super::status::{manager_close_idle_pipe, manager_override_show_status};
use super::{Manager, ManagerObjective, ShowStatus};
use crate::cgroup::{manager_get_unit_by_pidref_cgroup, unit_check_oom, unit_check_oomd_kill};
use crate::dbus::{bus_init_api, bus_init_system};
use crate::emergency_action::{EmergencyAction, EmergencyActionFlags, emergency_action};
use crate::job::JobType;
use crate::manager_dump::{manager_get_dump_jobs_string, manager_get_dump_string};
use crate::unit::{
    Ucred, UnitIdx, unit_notify_user_lookup, unit_status_string_short, unit_unwatch_pidref,
    unit_vtable,
};

/// For SIGRTMIN+18, on top of what all daemons understand.
const MANAGER_SIGNAL_COMMAND_DUMP_JOBS: i32 = signal_command::PRIVATE_BASE;

/// The units that are interested in a process, the one whose cgroup it is in
/// first. A unit may be in there repeatedly.
fn manager_get_units_for_pidref(m: &Manager, pidref: &PidRef) -> Vec<UnitIdx> {
    // The table only knows PIDs, which may have been reused.
    let is_same = |u: &UnitIdx| m[*u].pids.contains(pidref);
    let watching = m
        .watch_pids
        .get(&pidref.pid)
        .into_iter()
        .flatten()
        .copied()
        .filter(is_same);
    manager_get_unit_by_pidref_cgroup(m, pidref)
        .into_iter()
        .chain(watching)
        .collect()
}

fn is_only_epollin(fired: Fired) -> bool {
    matches!(fired, Fired::Io { revents, .. } if revents == libc::EPOLLIN as u32)
}

/// Nothing else may be sent along with a barrier. Closing its descriptor, by
/// dropping the message, is what the sender waits for.
fn manager_process_barrier_fd(tags: &[String], n_fds: usize) -> bool {
    if !tags.iter().any(|t| t == "BARRIER=1") {
        return false;
    }
    if tags.len() != 1 {
        log_warning!("Extra notification messages sent with BARRIER=1, ignoring everything.");
    } else if n_fds != 1 {
        log_warning!("Got incorrect number of fds with BARRIER=1, closing them.");
    }
    true
}

pub(super) fn manager_dispatch_notify_fd(m: &mut Manager, fired: Fired) -> Result {
    if !is_only_epollin(fired) {
        log_warning!("Got unexpected poll event for notify fd.");
        return Ok(());
    }
    let Some(fd) = &m.notify_fd else {
        return Ok(());
    };
    // Any other error turns the source off: no notifications anymore, but that
    // beats waking up for the same message forever.
    let mut message = match notify_recv_with_fds_strv(fd.as_fd()) {
        Err(Errno::EAGAIN) => return Ok(()),
        r => r?,
    };

    let pid = message.pidref.pid;
    if manager_process_barrier_fd(&message.tags, message.fds.len()) {
        log_debug!("Received barrier notification message from PID {pid}.");
        message.fds.close(true);
        return Ok(());
    }

    let units = manager_get_units_for_pidref(m, &message.pidref);
    if units.is_empty() {
        log_debug!("Cannot find unit for notify message of PID {pid}, ignoring.");
    }
    let ucred = Ucred {
        pid: message.ucred.pid,
        uid: message.ucred.uid,
        gid: message.ucred.gid,
    };
    m.notifygen = m.notifygen.wrapping_add(1);
    for u in units {
        if m[u].notifygen == m.notifygen {
            continue;
        }
        m[u].notifygen = m.notifygen;

        if let Some(notify_message) = unit_vtable(m, u).notify_message {
            notify_message(
                m,
                u,
                &message.pidref,
                &ucred,
                &message.tags,
                &mut message.fds,
            );
        } else {
            log_unit_debug!(
                m,
                u,
                "Got notification message from unexpected unit type, ignoring: {}",
                sd_basic::string_util::cellescape(
                    message.tags.join(", "),
                    sd_basic::string_util::CELLESCAPE_DEFAULT_LENGTH
                )
            );
        }
    }

    if !message.fds.is_empty() {
        log_warning!("Got extra auxiliary fds with notification message, closing them.");
        message.fds.close(true);
    }
    Ok(())
}

/// Deals with one process that died. The source stays enabled until there is
/// none left, so that more important events are handled in between.
pub(super) fn manager_dispatch_sigchld(m: &mut Manager) -> Result {
    // Leave the zombie for now, so that /proc/$PID can still be looked at.
    let si = waitid_status(libc::P_ALL, 0, libc::WNOHANG | libc::WNOWAIT).unwrap_or_else(|e| {
        if e != Errno::ECHILD {
            log_error_errno!(e, "Failed to peek for child with waitid(), ignoring");
        }
        None
    });
    let Some(si) = si else {
        let Some(source) = m.sigchld_event_source else {
            return Ok(());
        };
        return m
            .event
            .set_enabled(source, Enabled::Off)
            .map_err(|e| log_error_errno!(e, "Failed to disable SIGCHLD event source"));
    };

    if siginfo_code_is_dead(si.code) {
        let status = if si.code == libc::CLD_EXITED {
            exit_status_to_string(si.status, ExitStatusClass::FULL)
                .unwrap_or("n/a")
                .to_owned()
        } else {
            signal_to_string(si.status)
        };
        log_debug!(
            "Child {} ({}) died (code={}, status={}/{status})",
            si.pid,
            pid_get_comm(si.pid).as_deref().unwrap_or("n/a"),
            sigchld_code_to_string(si.code).unwrap_or("n/a"),
            si.status
        );

        // It is too late for a pidfd.
        let pidref = PidRef::from_pid(si.pid);
        let units = manager_get_units_for_pidref(m, &pidref);
        if let Some(&main) = units.first() {
            // The notification of the kernel about it may come later.
            let _ = unit_check_oom(m, main);
            let _ = unit_check_oomd_kill(m, main);
        } else {
            log_debug!(
                "Got SIGCHLD for process {} we weren't interested in, ignoring.",
                si.pid
            );
        }

        m.sigchldgen = m.sigchldgen.wrapping_add(1);
        for u in units {
            if m[u].sigchldgen == m.sigchldgen {
                continue;
            }
            m[u].sigchldgen = m.sigchldgen;
            log_unit_debug!(m, u, "Child {} belongs to {}.", si.pid, m[u].id);
            unit_unwatch_pidref(m, u, &pidref);
            if let Some(sigchld_event) = unit_vtable(m, u).sigchld_event {
                sigchld_event(m, u, si.pid, si.code, si.status);
            }
        }
    }

    if let Err(e) = waitid_status(libc::P_PID, si.pid as libc::id_t, 0) {
        log_error_errno!(e, "Failed to dequeue child, ignoring");
    }
    Ok(())
}

fn manager_start_special_with_fallback(
    m: &mut Manager,
    name: &str,
    fallback: Option<&str>,
    mode: JobMode,
) {
    let Ok(Some(j)) =
        manager_add_job_by_name_or_warn_with_fallback(m, JobType::Start, name, fallback, mode)
    else {
        return;
    };
    let status = format!(
        "Activating special unit {}...",
        unit_status_string_short(m, m[j].unit)
    );
    log_info!("{status}");
    let _ = sd_basic::sd_daemon::sd_notify(false, &format!("STATUS={status}"));
    m.status_ready = false;
}

fn manager_start_special(m: &mut Manager, name: &str, mode: JobMode) {
    manager_start_special_with_fallback(m, name, None, mode);
}

fn manager_handle_ctrl_alt_del(m: &mut Manager) {
    if m.ctrl_alt_del_ratelimit.below() || m.cad_burst_action == EmergencyAction::None {
        manager_start_special_with_fallback(
            m,
            SPECIAL_CTRL_ALT_DEL_TARGET,
            Some(FALLBACK_CTRL_ALT_DEL_TARGET),
            JobMode::ReplaceIrreversibly,
        );
    } else {
        let action = m.cad_burst_action;
        emergency_action(
            m,
            action,
            EmergencyActionFlags::WARN,
            None,
            None,
            "Ctrl-Alt-Del was pressed more than 7 times within 2s",
        );
    }
}

fn read_signal(m: &Manager) -> Result<Option<SignalInfo>> {
    let Some(fd) = &m.signal_fd else {
        return Ok(None);
    };
    match SignalInfo::read(fd.as_fd()) {
        Err(e) if sd_basic::errno::errno_is_transient(e) => Ok(None),
        Err(Errno::EIO) => {
            log_warning!("Truncated read from signal fd, ignoring!");
            Ok(None)
        }
        // This turns the source off, or else the loop would be busy with it.
        r => r
            .map(Some)
            .map_err(|e| log_error_errno!(e, "Reading from signal fd failed")),
    }
}

pub(super) fn manager_dispatch_signal_fd(m: &mut Manager, fired: Fired) -> Result {
    if !is_only_epollin(fired) {
        log_warning!("Got unexpected events from signal file descriptor.");
        return Ok(());
    }
    let Some(si) = read_signal(m)? else {
        return Ok(());
    };

    let is_routine = si.signo == libc::SIGCHLD || (si.signo == libc::SIGTERM && m.is_user());
    log_received_signal(if is_routine { LOG_DEBUG } else { LOG_INFO }, &si);

    match si.signo {
        libc::SIGCHLD => {
            if let Some(source) = m.sigchld_event_source
                && let Err(e) = m.event.set_enabled(source, Enabled::On)
            {
                log_warning_errno!(e, "Failed to enable SIGCHLD event source, ignoring");
            }
        }
        // For compatibility with the original sysvinit.
        libc::SIGTERM if m.is_system() => m.objective = ManagerObjective::Reexecute,
        libc::SIGINT if m.is_system() => manager_handle_ctrl_alt_del(m),
        libc::SIGTERM | libc::SIGINT => {
            manager_start_special(m, SPECIAL_EXIT_TARGET, JobMode::ReplaceIrreversibly);
        }
        libc::SIGWINCH => {
            if m.is_system() {
                manager_start_special(m, SPECIAL_KBREQUEST_TARGET, JobMode::Replace);
            }
        }
        libc::SIGPWR => {
            if m.is_system() {
                manager_start_special(m, SPECIAL_SIGPWR_TARGET, JobMode::Replace);
            }
        }
        libc::SIGUSR1 => {
            if manager_dbus_is_running(m, false) {
                log_info!("Trying to reconnect to bus...");
                let _ = bus_init_api(m);
                if m.is_system() {
                    let _ = bus_init_system(m);
                }
            } else {
                manager_start_special(m, SPECIAL_DBUS_SERVICE, JobMode::Replace);
            }
        }
        libc::SIGUSR2 => match manager_get_dump_string(m, &[]) {
            Ok(dump) => log_info!("{dump}"),
            Err(e) => drop(log_warning_errno!(e, "Failed to acquire manager dump")),
        },
        libc::SIGHUP => m.objective = ManagerObjective::Reload,
        signo => dispatch_realtime_signal(m, signo - libc::SIGRTMIN(), &si),
    }
    Ok(())
}

/// `log_received_signal()`
fn log_received_signal(level: i32, si: &SignalInfo) {
    let name = signal_to_string(si.signo);
    if si_code_from_process(si.code) && pid_is_valid(si.pid) {
        let comm = pid_get_comm(si.pid);
        log_full!(
            level,
            "Received SIG{name} from PID {} ({}).",
            si.pid,
            comm.as_deref().unwrap_or("n/a")
        );
    } else {
        log_full!(level, "Received SIG{name}.");
    }
}

/// By the number relative to SIGRTMIN.
fn dispatch_realtime_signal(m: &mut Manager, n: i32, si: &SignalInfo) {
    use JobMode::{Isolate, ReplaceIrreversibly};

    if m.is_system() {
        let target = match n {
            0 => Some((SPECIAL_DEFAULT_TARGET, Isolate)),
            1 => Some((SPECIAL_RESCUE_TARGET, Isolate)),
            2 => Some((SPECIAL_EMERGENCY_TARGET, Isolate)),
            3 => Some((SPECIAL_HALT_TARGET, ReplaceIrreversibly)),
            4 => Some((SPECIAL_POWEROFF_TARGET, ReplaceIrreversibly)),
            5 => Some((SPECIAL_REBOOT_TARGET, ReplaceIrreversibly)),
            6 => Some((SPECIAL_KEXEC_TARGET, ReplaceIrreversibly)),
            7 => Some((SPECIAL_SOFT_REBOOT_TARGET, ReplaceIrreversibly)),
            _ => None,
        };
        if let Some((target, mode)) = target {
            return manager_start_special(m, target, mode);
        }
        // The immediate variants are 10 apart from the targets.
        let objective = match n {
            13 => Some(ManagerObjective::Halt),
            14 => Some(ManagerObjective::Poweroff),
            15 => Some(ManagerObjective::Reboot),
            16 => Some(ManagerObjective::Kexec),
            17 => Some(ManagerObjective::SoftReboot),
            _ => None,
        };
        if let Some(objective) = objective {
            m.objective = objective;
            return;
        }
    }

    match n {
        18 => dispatch_signal_command(m, si),
        20 => manager_override_show_status(m, Some(ShowStatus::Yes), "signal"),
        21 => manager_override_show_status(m, Some(ShowStatus::No), "signal"),
        22 => manager_override_log_level(m, LOG_DEBUG),
        23 => manager_restore_original_log_level(m),
        24 => {
            if m.is_user() {
                m.objective = ManagerObjective::Exit;
            }
        }
        25 => m.objective = ManagerObjective::Reexecute,
        // The latter was about syslog-or-kmsg once.
        26 | 29 => manager_restore_original_log_target(m),
        27 => manager_override_log_target(m, LogTarget::Console),
        28 => manager_override_log_target(m, LogTarget::Kmsg),
        _ => log_warning!("Got unhandled signal <{}>.", signal_to_string(si.signo)),
    }
}

/// SIGRTMIN+18 carries a command. The ones about logging are overridden here so
/// that they can be undone.
fn dispatch_signal_command(m: &mut Manager, si: &SignalInfo) {
    if si.code != libc::SI_QUEUE {
        return sigrtmin18_handler(si);
    }
    match si.value {
        v @ signal_command::LOG_LEVEL_BASE..=signal_command::LOG_LEVEL_END => {
            manager_override_log_level(m, v - signal_command::LOG_LEVEL_BASE);
        }
        signal_command::CONSOLE => manager_override_log_target(m, LogTarget::Console),
        signal_command::JOURNAL => manager_override_log_target(m, LogTarget::Journal),
        signal_command::KMSG => manager_override_log_target(m, LogTarget::Kmsg),
        signal_command::NULL => manager_override_log_target(m, LogTarget::Null),
        MANAGER_SIGNAL_COMMAND_DUMP_JOBS => {
            log_info!("{}", manager_get_dump_jobs_string(m, &[], "  "))
        }
        _ => sigrtmin18_handler(si),
    }
}

pub(super) fn manager_dispatch_time_change_fd(m: &mut Manager) -> Result {
    log_struct!(LOG_DEBUG, ["MESSAGE_ID" => SD_MESSAGE_TIME_CHANGE], "Time has been changed");

    // The timer is of no use anymore after it was canceled.
    let _ = manager_setup_time_change(m);
    for u in m.all_units() {
        if let Some(time_change) = unit_vtable(m, u).time_change {
            time_change(m, u);
        }
    }
    Ok(())
}

pub(super) fn manager_dispatch_timezone_change(m: &mut Manager) -> Result {
    log_debug!("inotify event for /etc/localtime");
    if !manager_read_timezone_stat(m) {
        return Ok(());
    }

    // Watch the new file, if it was replaced.
    let _ = manager_setup_timezone_change(m);

    // This reads the new time zone as well.
    let name = get_tzname(true);
    log_debug!(
        "Timezone has been changed (now: {}).",
        name.as_deref().unwrap_or("n/a")
    );
    for u in m.all_units() {
        if let Some(timezone_change) = unit_vtable(m, u).timezone_change {
            timezone_change(m, u);
        }
    }
    Ok(())
}

/// Some Type=idle service does not want to wait any longer for the boot to
/// complete. From now on stay out of its output, which is all that Type=idle is
/// about, and do not let the others wait either.
pub(super) fn manager_dispatch_idle_pipe_fd(m: &mut Manager) -> Result {
    m.no_console_output = m.n_on_console > 0;
    manager_close_idle_pipe(m);
    Ok(())
}

/// A child found out the UID and GID to run as, which cannot be done here since
/// NSS may well need a service that is yet to be started. We want to know in
/// order to clean up IPC objects later. The datagram is made of both IDs and
/// the name of the unit.
pub(super) fn manager_dispatch_user_lookup_fd(m: &mut Manager) -> Result {
    const IDS: usize = 2 * size_of::<u32>();

    let Some([fd, _]) = &m.user_lookup_fds else {
        return Ok(());
    };
    let mut buffer = [0u8; IDS + UNIT_NAME_MAX + 1];
    // SAFETY: the buffer is as large as said.
    let r = Errno::result(unsafe {
        libc::recv(
            fd.as_raw_fd(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            libc::MSG_DONTWAIT,
        )
    });
    let l = match r {
        Ok(l) => l as usize,
        Err(e) if sd_basic::errno::errno_is_transient(e) => return Ok(()),
        Err(e) => return Err(log_error_errno!(e, "Failed to read from user lookup fd")),
    };

    if l <= IDS {
        log_warning!("Received too short user lookup message, ignoring.");
        return Ok(());
    }
    if l > IDS + UNIT_NAME_MAX {
        log_warning!("Received too long user lookup message, ignoring.");
        return Ok(());
    }
    let id = |at: usize| {
        u32::from_ne_bytes([buffer[at], buffer[at + 1], buffer[at + 2], buffer[at + 3]])
    };
    let (uid, gid) = (id(0), id(4));
    if !uid_is_valid(uid) && !gid_is_valid(gid) {
        log_warning!("Got user lookup message with invalid UID/GID pair, ignoring.");
        return Ok(());
    }
    let name = &buffer[IDS..l];
    if name.contains(&0) {
        log_warning!("Received lookup message with embedded NUL character, ignoring.");
        return Ok(());
    }
    let Some(u) = std::str::from_utf8(name).ok().and_then(|name| m.unit(name)) else {
        log_debug!("Got user lookup message but unit doesn't exist, ignoring.");
        return Ok(());
    };

    log_unit_debug!(m, u, "User lookup succeeded: uid={uid} gid={gid}");
    unit_notify_user_lookup(
        m,
        u,
        Some(uid).filter(|uid| uid_is_valid(*uid)),
        Some(gid).filter(|gid| gid_is_valid(*gid)),
    );
    Ok(())
}

/// Receives from one of the socket pairs. Everything but a real error is
/// logged and ignored.
fn receive_from_child(
    fd: std::os::fd::BorrowedFd,
    buffer: &mut [u8],
    control_size: usize,
    what: &str,
) -> Result<Option<ReceivedMessage>> {
    match recvmsg_safe(
        fd,
        buffer,
        control_size,
        libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC,
    ) {
        Ok(message) => Ok(Some(message)),
        Err(e) if sd_basic::errno::errno_is_transient(e) => Ok(None),
        Err(e @ Errno::ECHRNG) => {
            log_full_errno_field!(
                LOG_WARNING,
                e,
                "Got message with truncated control data (unexpected fds sent?), ignoring."
            );
            Ok(None)
        }
        Err(e @ Errno::EXFULL) => {
            log_full_errno_field!(
                LOG_WARNING,
                e,
                "Got message with truncated payload data, ignoring."
            );
            Ok(None)
        }
        Err(e) => Err(log_error_errno!(e, "Failed to receive {what} message")),
    }
}

/// A child is about to execute the binary of a service, and says when.
pub(super) fn manager_dispatch_handoff_timestamp_fd(m: &mut Manager) -> Result {
    let Some([fd, _]) = &m.handoff_timestamp_fds else {
        return Ok(());
    };
    let mut buffer = [0u8; 2 * size_of::<u64>()];
    let control_size = cmsg_space(size_of::<libc::ucred>());
    let Some(message) =
        receive_from_child(fd.as_fd(), &mut buffer, control_size, "handoff timestamp")?
    else {
        return Ok(());
    };

    if message.size != buffer.len() {
        log_warning!(
            "Got handoff timestamp message of unexpected size {} (expected {}), ignoring.",
            message.size,
            buffer.len()
        );
        return Ok(());
    }
    let Some(ucred) = message.ucred().filter(|c| pid_is_valid(c.pid)) else {
        log_warning!("Received handoff timestamp message without valid credentials. Ignoring.");
        return Ok(());
    };
    log_debug!("Got handoff timestamp event for PID {}.", ucred.pid);

    let units = manager_get_units_for_pidref(m, &PidRef::from_pid(ucred.pid));
    if units.is_empty() {
        log_debug!(
            "Got handoff timestamp for process {} we are not interested in, ignoring.",
            ucred.pid
        );
        return Ok(());
    }

    let usec = |at: usize| u64::from_ne_bytes(std::array::from_fn(|i| buffer[at + i]));
    let timestamp = DualTimestamp {
        realtime: usec(0),
        monotonic: usec(size_of::<u64>()),
    };
    let ucred = Ucred {
        pid: ucred.pid,
        uid: ucred.uid,
        gid: ucred.gid,
    };
    for u in units {
        if let Some(notify_handoff_timestamp) = unit_vtable(m, u).notify_handoff_timestamp {
            notify_handoff_timestamp(m, u, &ucred, &timestamp);
        }
    }
    Ok(())
}

/// Prefers the pidfd. Kernels before 6.5 do not send any, in which case the PID
/// may have been reused.
fn pin_process(pidfd: Option<std::os::fd::OwnedFd>, pid: i32) -> Option<PidRef> {
    let r = match pidfd {
        Some(fd) => pidref_set_pidfd_consume(fd),
        None => pidref_set_pid(pid),
    };
    r.inspect_err(|e| {
        if *e == Errno::ESRCH {
            log_full_errno_field!(
                LOG_DEBUG,
                *e,
                "PidRef child process died before message is processed. Ignoring."
            );
        } else {
            log_warning_errno!(*e, "Failed to pin pidref child process, ignoring message");
        }
    })
    .ok()
}

/// With PrivatePIDs= the executor forks once more. The message has the PID of
/// the child and its pidfd, and comes with credentials and pidfd of the parent.
pub(super) fn manager_dispatch_pidref_transport_fd(m: &mut Manager) -> Result {
    let Some([fd, _]) = &m.pidref_transport_fds else {
        return Ok(());
    };
    let mut buffer = [0u8; size_of::<i32>()];
    let control_size = cmsg_space(size_of::<libc::ucred>()) + 2 * cmsg_space(size_of::<i32>());
    let Some(mut message) = receive_from_child(fd.as_fd(), &mut buffer, control_size, "pidref")?
    else {
        return Ok(());
    };

    if message.size != buffer.len() {
        log_warning!(
            "Got pidref message of unexpected size {} (expected {}), ignoring.",
            message.size,
            buffer.len()
        );
        return Ok(());
    }
    let child_pid = i32::from_ne_bytes(buffer);

    let Some(ucred) = message.ucred().filter(|c| pid_is_valid(c.pid)) else {
        log_warning!("Received pidref message without valid credentials. Ignoring.");
        return Ok(());
    };
    let Some(parent) = pin_process(message.pidfd.take(), ucred.pid) else {
        return Ok(());
    };
    if parent.pid != ucred.pid {
        log_warning!(
            "Got SCM_PIDFD for parent process {} but got SCM_CREDENTIALS for parent process {}. Ignoring.",
            parent.pid,
            ucred.pid
        );
        return Ok(());
    }

    if !pid_is_valid(child_pid) {
        log_warning!("Received pidref message without valid child PID. Ignoring.");
        return Ok(());
    }
    let Some(child) = pin_process(message.fds.drain(..).next(), child_pid) else {
        return Ok(());
    };
    if child.pid != child_pid {
        log_warning!(
            "Got SCM_RIGHTS for child process {} but PID in IOV message is {child_pid}. Ignoring.",
            child.pid
        );
        return Ok(());
    }
    log_debug!(
        "Got pidref event with parent PID {} and child PID {}.",
        parent.pid,
        child.pid
    );

    // The parent may be gone already.
    let Some(u) = manager_get_unit_by_pidref_cgroup(m, &parent)
        .or_else(|| manager_get_unit_by_pidref_cgroup(m, &child))
    else {
        log_debug!(
            "Got pidref for parent process {} and child process {} we are not interested in, ignoring.",
            parent.pid,
            child.pid
        );
        return Ok(());
    };
    match unit_vtable(m, u).notify_pidref {
        Some(notify_pidref) => notify_pidref(m, u, &parent, &child),
        None => log_unit_warning!(
            m,
            u,
            "Received pidref event from unexpected unit type '{}'.",
            m[u].unit_type()
        ),
    }
    Ok(())
}
