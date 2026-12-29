//! The state across a reload or a re-execution. Other versions of the manager, and upstream's, have to be
//! able to read it, and the other way around.

use std::os::fd::{AsFd, OwnedFd};

use sd_basic::escape::{UnescapeFlags, cescape, cunescape};
use sd_basic::extract_word::{ExtractFlags, extract_first_word, extract_many_words};
use sd_basic::fd_util::borrow_fd;
use sd_basic::fdset::FdSet;
use sd_basic::log::ToErrno;
use sd_basic::parse_util::{parse_boolean, parse_pid, safe_atoi, safe_atou, safe_atou64};
use sd_basic::pidref::pidref_is_set;
use sd_basic::serialize::{
    deserialize_dual_timestamp, deserialize_fd, deserialize_pidref, deserialize_usec,
    serialize_bool, serialize_dual_timestamp, serialize_fd, serialize_item, serialize_item_escaped,
    serialize_item_format, serialize_pidref, serialize_usec,
};
use sd_basic::string_util::one_zero;
use sd_basic::unit_def::{NotifyAccess, ServiceState, UnitType};
use sd_basic::unit_name::unit_name_to_type;
use sd_basic::{Errno, Result, log_error_errno};

use super::*;
use crate::manager::{Manager, manager_load_unit};
use crate::unit::{RefField, UnitIdx, unit_ref_set};

/// `ExecStart 0 /bin/foo "foo" "bar"`, where a plus sign before the index marks the last command of a
/// list: it does not matter then if the command is not found later.
pub(super) fn service_serialize_exec_command(
    s: &Service,
    f: &mut String,
    key: &str,
    command: Option<CommandRef>,
) {
    let Some(r) = command else { return };
    let command = s.command(r);
    let args: Vec<String> = command
        .argv
        .iter()
        .map(|arg| format!("\"{}\"", cescape(arg)))
        .collect();
    let _ = serialize_item_format(
        f,
        key,
        format_args!(
            "{} {}{} {} {}",
            r.list,
            if s.next_command(r).is_some() { "" } else { "+" },
            r.index,
            cescape(&command.path),
            args.join(" ")
        ),
    );
}

pub(super) fn service_serialize(
    m: &mut Manager,
    u: UnitIdx,
    f: &mut String,
    fds: &mut FdSet,
) -> Result {
    let m = &*m;
    let s = m[u].service();

    let _ = serialize_item(f, "state", s.state.as_str());
    let _ = serialize_item(f, "result", s.result.as_str());
    let _ = serialize_item(f, "reload-result", s.reload_result.as_str());
    let _ = serialize_item(f, "live-mount-result", s.live_mount_result.as_str());

    let _ = serialize_pidref(f, fds, "control-pid", &s.control_pid);
    if s.main_pid_known {
        let _ = serialize_pidref(f, fds, "main-pid", &s.main_pid);
    }
    let _ = serialize_bool(f, "main-pid-known", s.main_pid_known);
    let _ = serialize_bool(f, "bus-name-good", s.bus_name_good);

    let _ = serialize_item_format(f, "n-restarts", s.n_restarts);
    let _ = serialize_usec(
        f,
        "restart-randomized-delay-chosen-usec",
        s.restart_randomized_delay_chosen_usec,
    );
    let _ = serialize_bool(f, "forbid-restart", s.forbid_restart);

    service_serialize_exec_command(s, f, "control-command", s.control_command);
    service_serialize_exec_command(s, f, "main-command", s.main_command);

    serialize_fd(f, fds, "stdin-fd", s.stdin_fd.as_ref().map(AsFd::as_fd))?;
    serialize_fd(f, fds, "stdout-fd", s.stdout_fd.as_ref().map(AsFd::as_fd))?;
    serialize_fd(f, fds, "stderr-fd", s.stderr_fd.as_ref().map(AsFd::as_fd))?;
    serialize_fd(
        f,
        fds,
        "root-directory-fd",
        s.root_directory_fd.as_ref().map(AsFd::as_fd),
    )?;

    if let Some(fd) = s
        .exec_fd_event_source
        .and_then(|source| m.event.io_fd(source))
    {
        // SAFETY: the event source owns it, and stays.
        serialize_fd(f, fds, "exec-fd", unsafe { borrow_fd(fd) })?;
        let _ = serialize_bool(f, "exec-fd-hot", s.exec_fd_hot);
    }

    if let Some(socket) = s.accept_socket {
        serialize_item(f, "accept-socket", m[socket].id.as_str())?;
    }
    serialize_fd(f, fds, "socket-fd", s.socket_fd.as_ref().map(AsFd::as_fd))?;

    let mut put_dup = |fd: &OwnedFd| {
        fds.put_dup(fd.as_fd())
            .map_err(|e| log_error_errno!(e, "Failed to copy file descriptor for serialization"))
    };
    for fs in &s.fd_store {
        let copy = put_dup(&fs.fd)?;
        let (name, do_poll) = (cescape(&fs.fdname), one_zero(fs.do_poll));
        let _ = serialize_item_format(
            f,
            "fd-store-fd",
            format_args!("{copy} \"{name}\" {do_poll} {}", fs.index),
        );
    }
    for extra in &s.extra_fds {
        let copy = put_dup(&extra.fd)?;
        let _ = serialize_item_format(
            f,
            "extra-fd",
            format_args!("{copy} \"{}\"", cescape(&extra.fdname)),
        );
    }

    let status = &s.main_exec_status;
    if status.pid > 0 {
        let _ = serialize_item_format(f, "main-exec-status-pid", status.pid);
        let _ = serialize_dual_timestamp(f, "main-exec-status-start", &status.start_timestamp);
        let _ = serialize_dual_timestamp(f, "main-exec-status-exit", &status.exit_timestamp);
        let _ = serialize_dual_timestamp(f, "main-exec-status-handoff", &status.handoff_timestamp);
        if status.exit_timestamp.is_set() {
            let _ = serialize_item_format(f, "main-exec-status-code", status.code);
            let _ = serialize_item_format(f, "main-exec-status-status", status.status);
        }
    }

    let _ = serialize_item(
        f,
        "notify-access-override",
        s.notify_access_override.map(NotifyAccess::as_str),
    );
    let _ = serialize_item(f, "notify-state", s.notify_state.map(NotifyState::as_str));

    serialize_item_escaped(f, "status-text", s.status_text.as_deref())?;
    let _ = serialize_item_format(f, "status-errno", s.status_errno);
    let _ = serialize_item(f, "status-bus-error", s.status_bus_error.as_deref());
    let _ = serialize_item(f, "status-varlink-error", s.status_varlink_error.as_deref());

    let _ = serialize_dual_timestamp(f, "watchdog-timestamp", &s.watchdog_timestamp);
    let _ = serialize_usec(f, "watchdog-original-usec", s.watchdog_original_usec);
    if s.watchdog_override_enable {
        let _ = serialize_usec(f, "watchdog-override-usec", s.watchdog_override_usec);
    }

    let _ = serialize_usec(f, "reload-begin-usec", s.reload_begin_usec);
    let _ = serialize_usec(
        f,
        "revalidate-runtime-begin-usec",
        s.revalidate_runtime_begin_usec,
    );

    if !s.refreshed_mask.is_empty() {
        let l = service_refresh_on_reload_to_strv(s.refreshed_mask);
        let _ = serialize_item(f, "refreshed-mask", l.join(" ").as_str());
    }
    Ok(())
}

/// Finds the command in the present configuration, which may have changed. The first and the last value
/// are the list, and whether it was the last one there.
pub(super) fn service_find_serialized_command(
    s: &Service,
    value: &str,
) -> Result<(ServiceExecCommand, Option<CommandRef>, bool)> {
    let mut p = Some(value);
    let mut next = || {
        extract_first_word(
            &mut p,
            None,
            ExtractFlags::CUNESCAPE | ExtractFlags::UNQUOTE,
        )
    };

    let list = next()?
        .and_then(|w| ServiceExecCommand::from_string(&w))
        .ok_or(Errno::EINVAL)?;
    let index = next()?.ok_or(Errno::EINVAL)?;
    let last = index.starts_with('+');
    let index = safe_atou(&index)? as usize;
    let path = next()?.ok_or(Errno::EINVAL)?;
    let mut argv = Vec::new();
    while let Some(arg) = next()? {
        argv.push(arg);
    }
    if argv.is_empty() {
        return Err(Errno::EINVAL);
    }

    // In the same place, or else anywhere.
    let commands = &s.exec_command[list as usize];
    let is_same = |c: &ExecCommand| c.argv == argv && c.path == path;
    let found = if commands.get(index).is_some_and(is_same) {
        Some(index)
    } else {
        commands.iter().position(is_same)
    };
    Ok((list, found.map(|index| CommandRef { list, index }), last))
}

fn service_deserialize_exec_command(m: &mut Manager, u: UnitIdx, key: &str, value: &str) -> Result {
    let s = m[u].service_mut();
    let (list, command, last) = service_find_serialized_command(s, value)?;
    if command.is_some() {
        if key == "control-command" {
            s.control_command = command;
            s.control_command_id = Some(list);
        } else {
            s.main_command = command;
        }
    } else if last {
        log_unit_debug!(m, u, "Current command vanished from the unit file.");
    } else {
        log_unit_warning!(
            m,
            u,
            "Current command vanished from the unit file, execution of the command list won't be resumed."
        );
    }
    Ok(())
}

fn service_deserialize_fd_store_fd(m: &mut Manager, u: UnitIdx, value: &str, fds: &mut FdSet) {
    let flags = ExtractFlags::CUNESCAPE | ExtractFlags::UNQUOTE;
    let Ok([Some(fdv), Some(fdn), fdp, fdi]) =
        extract_many_words(&mut Some(value), Some(" "), flags)
    else {
        log_unit_debug!(m, u, "Failed to deserialize fd-store-fd, ignoring: {value}");
        return;
    };
    let Ok(fd) = deserialize_fd(fds, &fdv) else {
        return;
    };

    // Older versions did not write the last two.
    let do_poll = match fdp.as_deref().map_or(Ok(true), parse_boolean) {
        Ok(b) => b,
        Err(e) => {
            let fdp = fdp.unwrap_or_default();
            log_unit_debug_errno_field!(
                m,
                u,
                e,
                "Failed to deserialize fd-store-fd do_poll, ignoring: {fdp}"
            );
            return;
        }
    };
    let index = fdi.map_or(0, |fdi| {
        safe_atou64(&fdi).unwrap_or_else(|_| {
            log_unit_debug!(m, u, "Failed to parse fd-store-fd index '{fdi}', ignoring.");
            0
        })
    });

    // Our supervisor still has it, if it ever did. Keep the number it has there.
    match service_add_fd_store_unbounded(m, u, fd, Some(&fdn), do_poll) {
        Ok(true) if index > 0 => m[u].service_mut().fd_store[0].index = index,
        Ok(_) => {}
        Err(e) => {
            log_unit_debug_errno!(m, u, e, "Failed to store deserialized fd '{fdn}', ignoring");
        }
    }
}

fn service_deserialize_extra_fd(m: &mut Manager, u: UnitIdx, value: &str, fds: &mut FdSet) {
    let flags = ExtractFlags::CUNESCAPE | ExtractFlags::UNQUOTE;
    let Ok([Some(fdv), Some(fdname)]) = extract_many_words(&mut Some(value), Some(" "), flags)
    else {
        log_unit_debug!(m, u, "Failed to deserialize extra-fd, ignoring: {value}");
        return;
    };
    if let Ok(fd) = deserialize_fd(fds, &fdv) {
        m[u].service_mut()
            .extra_fds
            .push(ServiceExtraFd { fd, fdname });
    }
}

fn service_deserialize_accept_socket(m: &mut Manager, u: UnitIdx, value: &str) {
    if unit_name_to_type(value) != Some(UnitType::Socket) {
        log_unit_debug!(
            m,
            u,
            "Deserialized accept-socket is not a socket unit, ignoring: {value}"
        );
        return;
    }
    match manager_load_unit(m, Some(value), None) {
        Err(e) => {
            log_unit_debug_errno!(
                m,
                u,
                e.errno(),
                "Failed to load accept-socket unit '{value}'"
            );
        }
        Ok(socket) => {
            unit_ref_set(m, u, RefField::ServiceAcceptSocket, socket);
            m[socket].socket_mut().n_connections += 1;
        }
    }
}

/// The value, or `None` with a message if it cannot be parsed. The error is `None::<Errno>` where C does not log one.
fn parsed<T, E: ToErrno>(
    m: &Manager,
    u: UnitIdx,
    what: &str,
    value: &str,
    r: std::result::Result<T, E>,
) -> Option<T> {
    r.map_err(|e| log_unit_debug_errno_field!(m, u, e, "Failed to parse {what} value: {value}"))
        .ok()
}

#[expect(
    clippy::too_many_lines,
    reason = "mirrors service_deserialize_item(), a case per key"
)]
pub(super) fn service_deserialize_item(
    m: &mut Manager,
    u: UnitIdx,
    key: &str,
    value: &str,
    fds: &mut FdSet,
) -> Result {
    match key {
        "state" => {
            if let Some(state) = parsed(
                m,
                u,
                "state",
                value,
                ServiceState::from_string(value).ok_or(Errno::EINVAL),
            ) {
                m[u].service_mut().deserialized_state = state;
            }
        }
        "result" | "reload-result" | "live-mount-result" => {
            let what = key.replace('-', " ");
            let r = parsed(
                m,
                u,
                &what,
                value,
                ServiceResult::from_string(value).ok_or(Errno::EINVAL),
            );
            let s = m[u].service_mut();
            let field = match key {
                "result" => &mut s.result,
                "reload-result" => &mut s.reload_result,
                _ => &mut s.live_mount_result,
            };
            if let Some(f) = r.filter(|f| *f != ServiceResult::Success) {
                *field = f;
            }
        }
        // The first one wins: a pidfd is followed by the bare PID.
        "control-pid" => {
            if !pidref_is_set(&m[u].service().control_pid)
                && let Ok(pidref) = deserialize_pidref(fds, value)
            {
                m[u].service_mut().control_pid = pidref;
            }
        }
        "main-pid" => {
            if !pidref_is_set(&m[u].service().main_pid)
                && let Ok(pidref) = deserialize_pidref(fds, value)
            {
                let _ = service_set_main_pidref(m, u, pidref, None);
            }
        }
        "main-pid-known" | "bus-name-good" | "forbid-restart" => {
            if let Some(b) = parsed(m, u, key, value, parse_boolean(value)) {
                let s = m[u].service_mut();
                match key {
                    "main-pid-known" => s.main_pid_known = b,
                    "bus-name-good" => s.bus_name_good = b,
                    _ => s.forbid_restart = b,
                }
            }
        }
        "accept-socket" => service_deserialize_accept_socket(m, u, value),
        "socket-fd" => {
            close_asynchronously(m[u].service_mut().socket_fd.take());
            m[u].service_mut().socket_fd = deserialize_fd(fds, value).ok();
        }
        "fd-store-fd" => service_deserialize_fd_store_fd(m, u, value, fds),
        "extra-fd" => service_deserialize_extra_fd(m, u, value, fds),
        "main-exec-status-pid" => {
            if let Some(pid) = parsed(m, u, key, value, parse_pid(value).or(Err(None::<Errno>))) {
                m[u].service_mut().main_exec_status.pid = pid;
            }
        }
        "main-exec-status-code" | "main-exec-status-status" | "status-errno" => {
            if let Some(i) = parsed(m, u, key, value, safe_atoi(value).or(Err(None::<Errno>))) {
                let s = m[u].service_mut();
                match key {
                    "main-exec-status-code" => s.main_exec_status.code = i,
                    "main-exec-status-status" => s.main_exec_status.status = i,
                    _ => s.status_errno = i,
                }
            }
        }
        "main-exec-status-start"
        | "main-exec-status-exit"
        | "main-exec-status-handoff"
        | "watchdog-timestamp" => {
            if let Ok(t) = deserialize_dual_timestamp(value) {
                let s = m[u].service_mut();
                match key {
                    "main-exec-status-start" => s.main_exec_status.start_timestamp = t,
                    "main-exec-status-exit" => s.main_exec_status.exit_timestamp = t,
                    "main-exec-status-handoff" => s.main_exec_status.handoff_timestamp = t,
                    _ => s.watchdog_timestamp = t,
                }
            }
        }
        "main-command" | "control-command" => {
            if let Err(e) = service_deserialize_exec_command(m, u, key, value) {
                log_unit_debug_errno!(m, u, e, "Failed to parse serialized command \"{value}\"");
            }
        }
        "notify-access-override" => {
            if let Some(access) = parsed(
                m,
                u,
                key,
                value,
                NotifyAccess::from_string(value).ok_or(None::<Errno>),
            ) {
                m[u].service_mut().notify_access_override = Some(access);
            }
        }
        "notify-state" => {
            if let Some(state) = parsed(
                m,
                u,
                key,
                value,
                NotifyState::from_string(value).ok_or(None::<Errno>),
            ) {
                m[u].service_mut().notify_state = Some(state);
            }
        }
        "n-restarts" => match safe_atou(value) {
            Ok(n) => m[u].service_mut().n_restarts = n,
            Err(e) => {
                log_unit_debug_errno!(
                    m,
                    u,
                    e,
                    "Failed to parse serialized restart counter '{value}'"
                );
            }
        },
        "stdin-fd" | "stdout-fd" | "stderr-fd" => {
            let fd = deserialize_fd(fds, value).ok();
            if fd.is_some() {
                m[u].exec_mut().stdio_as_fds = true;
            }
            let s = m[u].service_mut();
            let field = match key {
                "stdin-fd" => &mut s.stdin_fd,
                "stdout-fd" => &mut s.stdout_fd,
                _ => &mut s.stderr_fd,
            };
            close_asynchronously(std::mem::replace(field, fd));
        }
        "root-directory-fd" => {
            let fd = deserialize_fd(fds, value).ok();
            if fd.is_some() {
                m[u].exec_mut().root_directory_as_fd = true;
            }
            close_asynchronously(std::mem::replace(
                &mut m[u].service_mut().root_directory_fd,
                fd,
            ));
        }
        "exec-fd" => {
            if let Ok(fd) = deserialize_fd(fds, value) {
                service_drop_source(m, u, |s| &mut s.exec_fd_event_source);
                m[u].service_mut().exec_fd_event_source =
                    service_allocate_exec_fd_event_source(m, u, fd).ok();
            }
        }
        "status-text" => match cunescape(value, UnescapeFlags::empty()) {
            Ok(text) => m[u].service_mut().status_text = Some(text),
            Err(e) => {
                log_unit_debug_errno!(m, u, e, "Failed to unescape status text '{value}'");
            }
        },
        "status-bus-error" => m[u].service_mut().status_bus_error = Some(value.to_owned()),
        "status-varlink-error" => m[u].service_mut().status_varlink_error = Some(value.to_owned()),
        "restart-randomized-delay-chosen-usec"
        | "watchdog-original-usec"
        | "watchdog-override-usec"
        | "reload-begin-usec"
        | "revalidate-runtime-begin-usec" => {
            if let Ok(usec) = deserialize_usec(value) {
                let s = m[u].service_mut();
                match key {
                    "restart-randomized-delay-chosen-usec" => {
                        s.restart_randomized_delay_chosen_usec = usec
                    }
                    "watchdog-original-usec" => s.watchdog_original_usec = usec,
                    "watchdog-override-usec" => {
                        s.watchdog_override_usec = usec;
                        s.watchdog_override_enable = true;
                    }
                    "reload-begin-usec" => s.reload_begin_usec = usec,
                    _ => s.revalidate_runtime_begin_usec = usec,
                }
            }
        }
        "refreshed-mask" => {
            if let Some(mask) = parsed(
                m,
                u,
                key,
                value,
                service_refresh_on_reload_from_string_many(value),
            ) {
                m[u].service_mut().refreshed_mask = mask;
            }
        }
        _ => log_unit_debug!(m, u, "Unknown serialization key: {key}"),
    }
    Ok(())
}
