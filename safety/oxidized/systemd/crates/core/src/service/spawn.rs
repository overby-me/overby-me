//! Starting the processes of a service.

use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};

use nix::fcntl::OFlag;
use sd_basic::Result;
use sd_basic::env_util::strv_env_merge;
use sd_basic::fd_util::fd_dup;
use sd_basic::mount_util::mount_fd_clone;
use sd_basic::pidfd_util::pidfd_get_inode_id_self_cached;
use sd_basic::pidref::{PidRef, pidref_acquire_pidfd_id, pidref_is_set};
use sd_basic::process_util::{getpid_cached, sigchld_code_to_string};
use sd_basic::signal_util::signal_to_string;
use sd_basic::socket_util::{
    Sockaddr, getpeername, sockaddr_port, sockaddr_pretty, socket_get_cookie,
};
use sd_basic::special::SPECIAL_DBUS_SERVICE;
use sd_basic::string_util::strna;
use sd_basic::time::Usec;
use sd_basic::unit_def::{NotifyAccess, UnitType};
use sd_event::SourceId;

use super::*;
use crate::execute::{
    ExecFlags, ExecInput, ExecOutput, ExecParameters, exec_needs_pid_namespace, exec_spawn,
};
use crate::manager::Manager;
use crate::socket::{socket_collect_fds, socket_fdname};
use crate::unit::{
    UnitIdx, activation_details_append_env, unit_prepare_exec, unit_set_exec_params,
    unit_watch_pidref,
};
use crate::unit_dependency_atom::UnitDependencyAtom;

/// The descriptors for `$LISTEN_FDS` with their names, sockets first.
#[derive(Default)]
struct CollectedFds {
    fds: Vec<RawFd>,
    names: Vec<String>,
    n_socket_fds: usize,
    n_stashed_fds: usize,
}

fn service_collect_fds(m: &Manager, u: UnitIdx, with_stashed: bool) -> CollectedFds {
    let s = m[u].service();
    let mut c = CollectedFds::default();

    if let (Some(fd), Some(socket)) = (&s.socket_fd, s.accept_socket) {
        // Only the connection this instance is for.
        c.fds.push(fd.as_raw_fd());
        c.names.push(socket_fdname(m, socket));
    } else {
        for other in m.unit_dependencies(u, UnitDependencyAtom::TRIGGERED_BY) {
            if m[other].unit_type() != UnitType::Socket {
                continue;
            }
            let fds = socket_collect_fds(m[other].socket());
            if fds.is_empty() {
                continue;
            }
            c.names
                .extend(std::iter::repeat_n(socket_fdname(m, other), fds.len()));
            c.fds.extend(fds);
        }
    }
    c.n_socket_fds = c.fds.len();

    if with_stashed {
        let stored = s.fd_store.iter().map(|fs| (&fs.fd, &fs.fdname));
        let extra = s.extra_fds.iter().map(|e| (&e.fd, &e.fdname));
        for (fd, name) in stored.chain(extra) {
            c.fds.push(fd.as_raw_fd());
            c.names.push(name.clone());
        }
        c.n_stashed_fds = c.fds.len() - c.n_socket_fds;
    }
    c
}

/// A pipe, see `service_dispatch_exec_io()`. Returns the source that has the read end, and the write end.
fn service_allocate_exec_fd(m: &mut Manager, u: UnitIdx) -> Result<(SourceId, OwnedFd)> {
    let (read, write) = nix::unistd::pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)
        .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to allocate exec_fd pipe"))?;
    Ok((service_allocate_exec_fd_event_source(m, u, read)?, write))
}

fn service_exec_needs_notify_socket(s: &Service, flags: ExecFlags) -> bool {
    let access = s.effective_notify_access();
    if flags.contains(ExecFlags::IS_CONTROL) {
        matches!(access, NotifyAccess::Exec | NotifyAccess::All)
    } else {
        // It is the main process then, we do not start others.
        access != NotifyAccess::None
    }
}

/// The service whose end triggered this one through OnFailure= or OnSuccess=. `None` if there are several
/// that could have, since we do not know which one it was.
fn service_get_triggering_service(m: &Manager, u: UnitIdx) -> Option<UnitIdx> {
    let candidates = m.unit_dependencies(
        u,
        UnitDependencyAtom::ON_SUCCESS_OF | UnitDependencyAtom::ON_FAILURE_OF,
    );
    match candidates.as_slice() {
        [] => None,
        [other] => Some(*other).filter(|other| m[*other].unit_type() == UnitType::Service),
        [candidate, other, ..] => {
            log_unit_warning!(
                m,
                u,
                "multiple trigger source candidates for exit status propagation ({}, {}), skipping.",
                m[*candidate].id,
                m[*other].id
            );
            None
        }
    }
}

/// `cred_flag` is for `ExecStart` only.
pub(super) fn service_exec_flags(
    s: &Service,
    command_id: ServiceExecCommand,
    cred_flag: ExecFlags,
) -> ExecFlags {
    use ServiceExecCommand::*;
    debug_assert_eq!(
        cred_flag.is_empty(),
        command_id != Start,
        "a flag about credentials goes with ExecStart= and nothing else"
    );

    let mut flags = ExecFlags::APPLY_SANDBOXING | ExecFlags::APPLY_CHROOT;

    // Everything up to the main process gets the terminal.
    if matches!(command_id, Condition | StartPre | Start) {
        flags |= ExecFlags::APPLY_TTY_STDIN;
    }

    // ExecStartPre= can be there to update credentials, hence these are read anew for each of its
    // commands. They are settled once the first main process starts.
    flags |= match command_id {
        Condition | StartPost => ExecFlags::SETUP_CREDENTIALS,
        StartPre => ExecFlags::SETUP_CREDENTIALS_FRESH,
        _ => ExecFlags::empty(),
    };

    if matches!(command_id, StartPre | Start) {
        flags |= ExecFlags::SETENV_MONITOR_RESULT;
    }
    if command_id == Start {
        return flags | cred_flag | ExecFlags::PASS_FDS | ExecFlags::SET_WATCHDOG;
    }

    flags |= ExecFlags::IS_CONTROL;
    // From the main process on there can be a delegated subtree not to interfere with.
    if !matches!(command_id, Condition | StartPre) {
        flags |= ExecFlags::CONTROL_CGROUP;
    }
    // Only what the main process sees as well.
    if matches!(command_id, Reload | ReloadPost)
        && s.refreshed_mask
            .contains(ServiceRefreshOnReload::CREDENTIALS)
    {
        flags |= ExecFlags::SETUP_CREDENTIALS;
    }
    if matches!(command_id, Stop | StopPost) {
        flags |= ExecFlags::SETENV_RESULT;
    }
    flags
}

/// `$REMOTE_ADDR` and the like, for an instance that serves a connection.
fn append_connection_env(s: &Service, env: &mut Vec<String>) -> Result {
    let Some(fd) = &s.socket_fd else {
        return Ok(());
    };
    let fd = fd.as_fd();

    // The client may be gone already, so do without if there is no address.
    if let Ok(sa) = getpeername(fd)
        && matches!(
            sa,
            Sockaddr::Inet(_) | Sockaddr::Inet6(_) | Sockaddr::Vsock { .. } | Sockaddr::Unix(_)
        )
    {
        let is_unix = matches!(sa, Sockaddr::Unix(_));
        let addr = sockaddr_pretty(&sa, true, false)?;
        if !is_unix || addr.starts_with(['/', '@']) {
            env.push(format!("REMOTE_ADDR={addr}"));
        }
        if !is_unix {
            env.push(format!("REMOTE_PORT={}", sockaddr_port(&sa)?));
        }
    }
    if let Ok(cookie) = socket_get_cookie(fd) {
        env.push(format!("SO_COOKIE={cookie}"));
    }
    Ok(())
}

/// How the service `source` ended, for its own stop commands or for one that it triggered.
fn append_result_env(
    m: &Manager,
    source: UnitIdx,
    prefix: &str,
    is_other: bool,
    env: &mut Vec<String>,
) {
    let s = m[source].service();
    let status = &s.main_exec_status;
    env.push(format!("{prefix}SERVICE_RESULT={}", s.result));
    if status.pid > 0 && status.exit_timestamp.is_set() {
        env.push(format!(
            "{prefix}EXIT_CODE={}",
            strna(sigchld_code_to_string(status.code))
        ));
        env.push(if status.code == libc::CLD_EXITED {
            format!("{prefix}EXIT_STATUS={}", status.status)
        } else {
            format!("{prefix}EXIT_STATUS={}", signal_to_string(status.status))
        });
    }
    if is_other {
        if !m[source].invocation_id.is_null() {
            env.push(format!("{prefix}INVOCATION_ID={}", m[source].invocation_id));
        }
        env.push(format!("{prefix}UNIT={}", m[source].id));
    }
}

fn service_build_environment(m: &Manager, u: UnitIdx, flags: ExecFlags) -> Result<Vec<String>> {
    let s = m[u].service();
    let mut env = Vec::new();

    if service_exec_needs_notify_socket(s, flags) && s.n_fd_store_max > 0 {
        env.push(format!("FDSTORE={}", s.n_fd_store_max));
    }
    if pidref_is_set(&s.main_pid) {
        env.push(format!("MAINPID={}", s.main_pid.pid));
        if pidref_acquire_pidfd_id(&s.main_pid).is_ok() {
            env.push(format!("MAINPIDFDID={}", s.main_pid.fd_id.get()));
        }
    }
    if m.is_user() && !exec_needs_pid_namespace(m[u].exec(), None) {
        env.push(format!("MANAGERPID={}", getpid_cached()));
        if let Ok(id) = pidfd_get_inode_id_self_cached() {
            env.push(format!("MANAGERPIDFDID={id}"));
        }
    }
    if let Some(pid_file) = &s.pid_file {
        env.push(format!("PIDFILE={pid_file}"));
    }
    append_connection_env(s, &mut env)?;

    if flags.contains(ExecFlags::SETENV_RESULT) {
        append_result_env(m, u, "", false, &mut env);
    } else if flags.contains(ExecFlags::SETENV_MONITOR_RESULT)
        && let Some(source) = service_get_triggering_service(m, u)
    {
        append_result_env(m, source, "MONITOR_", source != u, &mut env);
    }

    if m[u].debug_invocation {
        env.push("DEBUG_INVOCATION=1".to_owned());
    }
    if let Some(details) = &m[u].activation_details {
        env.extend(activation_details_append_env(details));
    }
    Ok(env)
}

/// Runs one of our commands. `caller` is for the log.
pub(super) fn service_spawn(
    m: &mut Manager,
    u: UnitIdx,
    caller: &str,
    command: CommandRef,
    flags: ExecFlags,
    timeout: Usec,
) -> Result<PidRef> {
    log_unit_debug!(
        m,
        u,
        "Will spawn child ({caller}): {}",
        m[u].service().command(command).path
    );

    unit_prepare_exec(m, u)?;
    debug_assert!(
        m[u].service().exec_fd_event_source.is_none(),
        "the previous command still has its exec fd"
    );

    let mut exec_fd_source = None;
    let r = service_spawn_command(m, u, command, flags, timeout, &mut exec_fd_source);
    // It is still there if we failed before the command could be run.
    m.event.drop_source(&mut exec_fd_source);
    r
}

fn service_spawn_command(
    m: &mut Manager,
    u: UnitIdx,
    command: CommandRef,
    mut flags: ExecFlags,
    timeout: Usec,
    exec_fd_source: &mut Option<SourceId>,
) -> Result<PidRef> {
    let s = m[u].service();
    let is_control = flags.contains(ExecFlags::IS_CONTROL);
    if is_control {
        if s.permissions_start_only {
            flags.remove(ExecFlags::APPLY_SANDBOXING);
        }
        if s.root_directory_start_only {
            flags.remove(ExecFlags::APPLY_CHROOT);
        }
    }
    let mut params = ExecParameters {
        flags,
        ..Default::default()
    };

    let c = m[u].exec();
    if flags.contains(ExecFlags::PASS_FDS) {
        let collected = service_collect_fds(m, u, true);
        log_unit_debug!(
            m,
            u,
            "Passing {} fds to service",
            collected.n_socket_fds + collected.n_stashed_fds
        );
        (params.fds, params.fd_names) = (collected.fds, collected.names);
        (params.n_socket_fds, params.n_stashed_fds) =
            (collected.n_socket_fds, collected.n_stashed_fds);
        params.open_files = s.open_files.clone();
    } else if matches!(c.std_input, ExecInput::Socket | ExecInput::NamedFd)
        || matches!(c.std_output, ExecOutput::Socket | ExecOutput::NamedFd)
        || matches!(c.std_error, ExecOutput::Socket | ExecOutput::NamedFd)
    {
        let collected = service_collect_fds(m, u, false);
        log_unit_debug!(
            m,
            u,
            "Passing {} sockets to service",
            collected.n_socket_fds
        );
        (params.fds, params.fd_names) = (collected.fds, collected.names);
        params.n_socket_fds = collected.n_socket_fds;
    }

    // To be closed on our side after the fork.
    let mut exec_fd = None;
    if !is_control && s.kind == Some(ServiceType::Exec) {
        let (source, fd) = service_allocate_exec_fd(m, u)?;
        *exec_fd_source = Some(source);
        params.exec_fd = Some(fd.as_raw_fd());
        exec_fd = Some(fd);
    }

    service_arm_timer(m, u, true, timeout)?;

    if service_exec_needs_notify_socket(m[u].service(), flags) {
        params.notify_socket = m.notify_socket.clone();
    }
    let our_env = service_build_environment(m, u, flags)?;

    unit_set_exec_params(m, u, &mut params)?;
    params.environment = strv_env_merge(&[&params.environment, &our_env]);

    // The bus itself must not ask nss-systemd about users, which would ask us over the bus.
    let is_dbus = m.is_system() && m[u].has_name(SPECIAL_DBUS_SERVICE);
    params.flags.set(ExecFlags::NSS_DYNAMIC_BYPASS, is_dbus);

    let raw = |fd: &Option<OwnedFd>| fd.as_ref().map(AsRawFd::as_raw_fd);
    let s = m[u].service();
    params.watchdog_usec = s.effective_watchdog_usec();
    params.selinux_context_net = s.socket_fd_selinux_context_net;
    if s.kind == Some(ServiceType::Idle) {
        params.idle_pipe = Some(m.idle_pipe.each_ref().map(raw));
    }
    params.stdin_fd = raw(&s.stdin_fd);
    params.stdout_fd = raw(&s.stdout_fd);
    params.stderr_fd = raw(&s.stderr_fd);

    let mut root_directory_fd = None;
    if let Some(fd) = &s.root_directory_fd {
        // Cloning can use up the original.
        let mut replacement = fd_dup(fd.as_fd())?;
        root_directory_fd = Some(mount_fd_clone(fd.as_fd(), true, Some(&mut replacement))?);
        m[u].service_mut().root_directory_fd = Some(replacement);
        params.root_directory_fd = raw(&root_directory_fd);
    }

    let mut c = m[u].service().command(command).clone();
    let pidref = exec_spawn(m, u, &mut c, &params);
    drop((exec_fd, root_directory_fd));
    let pidref = pidref?;

    let s = m[u].service_mut();
    s.command_mut(command).exec_status = c.exec_status;
    s.exec_fd_event_source = exec_fd_source.take();
    s.exec_fd_hot = false;

    unit_watch_pidref(m, u, &pidref, true)?;
    Ok(pidref)
}
