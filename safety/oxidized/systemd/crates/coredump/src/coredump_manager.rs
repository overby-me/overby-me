//! `src/coredump/coredump-manager.c`: `systemd-coredumpd.service`, which listens on the socket the kernel sends core
//! files to and has a worker process for each.

use std::collections::HashMap;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::rc::Rc;

use nix::sys::socket::{AddressFamily, SockFlag, SockType, accept4, socket};
use sd_basic::daemon_util::{
    NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE, NotifyOnDrop, notify_push_fd, notify_reloading,
    notify_remove_fd_warn, notify_start,
};
use sd_basic::errno::errno_is_accept_again;
use sd_basic::fd_util::fd_nonblock;
use sd_basic::label_util::mac_init;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_WARNING, log_setup};
use sd_basic::namespace_util::{NamespaceType, namespace_is_init};
use sd_basic::pidfd_util::{
    PIDFD_INFO_COREDUMP, PIDFD_INFO_COREDUMP_SIGNAL, pidfd_info_mask_is_supported,
};
use sd_basic::pidref::{PidRef, pidref_kill};
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork_full};
use sd_basic::sd_daemon::{
    SD_LISTEN_FDS_START, sd_is_socket_unix, sd_listen_fds_with_names, sd_notify,
};
use sd_basic::signal_util::{signal_to_string, sigprocmask_many};
use sd_basic::socket_address::{bind, sockaddr_un_set_path, sockaddr_un_unlink};
use sd_basic::socket_util::SOMAXCONN_DELUXE;
use sd_basic::time::{USEC_PER_MINUTE, USEC_PER_SEC, format_timespan};
use sd_basic::umask_util::UmaskGuard;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_warning, log_warning_errno};
use sd_daemon_shared::daemon::event_loop;
use sd_daemon_shared::event_source::{ChildStatus, SignalHandler, add_child, add_signal};
use sd_daemon_shared::{Daemon, application};
use sd_event::{Enabled, Fired, PRIORITY_NORMAL, SourceId};
use sd_shared::elf_util::{dlopen_dw, dlopen_elf};
use sd_shared::log_full_synthetic;

use crate::coredump_config::CoredumpConfig;
use crate::coredump_worker::coredump_worker;

const COREDUMP_SOCKET_PATH: &str = "/run/systemd/coredumpd/kernel";
const COREDUMP_SOCKET_MAX_WORKERS: usize = 8;
const WORKER_TIMEOUT_USEC: u64 = 5 * USEC_PER_MINUTE;

// No new connections once we are to exit. That a worker has ended is noticed before it is killed for being slow, and
// both before another one is started.
const EVENT_PRIORITY_SIGTERM_SIGINT: i64 = PRIORITY_NORMAL - 4;
const EVENT_PRIORITY_WORKER_SIGCHLD: i64 = PRIORITY_NORMAL - 3;
const EVENT_PRIORITY_WORKER_TIMER: i64 = PRIORITY_NORMAL - 2;
const EVENT_PRIORITY_COREDUMP_SOCKET: i64 = PRIORITY_NORMAL - 1;
const EVENT_PRIORITY_SIGHUP: i64 = PRIORITY_NORMAL + 1;

struct Worker {
    pidref: PidRef,
    timer_event_source: SourceId,
}

struct Manager {
    daemon: Daemon<Manager>,
    config: CoredumpConfig,
    coredump_socket_event_source: Option<SourceId>,
    /// By PID, which stays reserved until we have waited for the process.
    workers: HashMap<libc::pid_t, Worker>,
    exit: Option<Result<i32>>,
}

application!(Manager, daemon);

fn on_worker_sigchld(m: &mut Manager, si: ChildStatus) {
    if let Some(worker) = m.workers.remove(&si.pid) {
        m.daemon.event.remove(worker.timer_event_source);
    }
    match si.code {
        libc::CLD_EXITED if si.status == 0 => log_debug!("Worker [{}] exited.", si.pid),
        libc::CLD_EXITED => log_warning!("Worker [{}] exited with code {}.", si.pid, si.status),
        _ => {
            log_warning!(
                "Worker [{}] terminated by signal {} ({}).",
                si.pid,
                si.status,
                signal_to_string(si.status)
            );
        }
    }
}

fn on_worker_timeout(m: &mut Manager, pid: libc::pid_t) {
    let Some(worker) = m.workers.get(&pid) else {
        return;
    };
    log_warning!(
        "Worker [{pid}] is running longer than {}, killing the worker.",
        format_timespan(WORKER_TIMEOUT_USEC, USEC_PER_SEC)
    );
    let _ = pidref_kill(&worker.pidref, libc::SIGKILL);
}

fn manager_spawn_worker(m: &mut Manager, coredump_fd: OwnedFd) -> Result {
    // The kernel does not tell when the process crashed.
    let timestamp = m.daemon.event.now(libc::CLOCK_REALTIME);

    let child = pidref_safe_fork_full(
        "(coredump-worker)",
        None,
        &mut [coredump_fd.as_raw_fd()],
        ForkFlags::DEATHSIG_SIGTERM
            | ForkFlags::RESET_SIGNALS
            | ForkFlags::CLOSE_ALL_FDS
            | ForkFlags::REOPEN_LOG
            | ForkFlags::LOG,
    )?;
    let pidref = match child {
        ForkResult::Child(_) => {
            let r = coredump_worker(&m.config, coredump_fd, timestamp);
            // SAFETY: a forked child must not run the exit handlers of its parent.
            unsafe {
                libc::_exit(if r.is_ok() {
                    libc::EXIT_SUCCESS
                } else {
                    libc::EXIT_FAILURE
                })
            }
        }
        ForkResult::Parent(pidref) => pidref,
    };

    let pid = pidref.pid;
    let child = add_child(
        m,
        pidref.clone(),
        Rc::new(|m: &mut Manager, _, si| on_worker_sigchld(m, si)),
    )?;
    let event = &mut m.daemon.event;
    event.set_priority(child, EVENT_PRIORITY_WORKER_SIGCHLD)?;
    event.set_description(child, "worker-child-event");
    let timer = event.add_time_relative(
        libc::CLOCK_MONOTONIC,
        WORKER_TIMEOUT_USEC,
        USEC_PER_SEC,
        Rc::new(move |m, _, _| {
            on_worker_timeout(m, pid);
            Ok(())
        }),
    )?;
    event.set_priority(timer, EVENT_PRIORITY_WORKER_TIMER)?;
    event.set_description(timer, "worker-timeout");

    m.workers.insert(
        pid,
        Worker {
            pidref,
            timer_event_source: timer,
        },
    );
    Ok(())
}

fn on_connect(m: &mut Manager, source: SourceId, fd: i32) {
    match accept4(fd, SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK) {
        Err(e) => {
            if !errno_is_accept_again(e) {
                log_warning_errno!(e, "Failed to accept coredump socket connection, ignoring");
            }
            return;
        }
        Ok(coredump_fd) => {
            // SAFETY: the descriptor is new.
            let coredump_fd = unsafe { OwnedFd::from_raw_fd(coredump_fd) };
            if let Err(e) = manager_spawn_worker(m, coredump_fd) {
                log_warning_errno!(e, "Failed to spawn worker process, ignoring");
            }
        }
    }
    if m.workers.len() >= COREDUMP_SOCKET_MAX_WORKERS
        && let Err(e) = m.daemon.event.set_enabled(source, Enabled::Off)
    {
        log_warning_errno!(
            e,
            "Failed to stop listening on the kernel coredump socket, ignoring"
        );
    }
}

fn manager_exit(m: &mut Manager, exit_code: Result<i32>) {
    if m.exit.is_some() {
        return;
    }
    m.exit = Some(exit_code);
    let _ = sd_notify(false, NOTIFY_STOPPING_MESSAGE);
    m.daemon
        .event
        .drop_source(&mut m.coredump_socket_event_source);
}

fn on_post(m: &mut Manager) {
    if m.exit.is_none()
        && m.workers.len() < COREDUMP_SOCKET_MAX_WORKERS
        && let Some(source) = m.coredump_socket_event_source
        && let Err(e) = m.daemon.event.set_enabled(source, Enabled::On)
    {
        log_error_errno!(
            e,
            "Failed to re-enable listening on the kernel coredump socket, terminating"
        );
        manager_exit(m, Err(e));
    }
    if let Some(exit_code) = m.exit
        && m.workers.is_empty()
    {
        match exit_code {
            Ok(code) => m.daemon.exit(code),
            Err(e) => m.daemon.exit_on_failure(Err(e)),
        }
    }
}

fn on_sighup(m: &mut Manager) {
    if m.exit.is_some() {
        return;
    }
    let _ = notify_reloading();
    m.config = CoredumpConfig::load();
    if let Err(e) = sd_notify(false, NOTIFY_READY_MESSAGE) {
        log_warning_errno!(e, "Failed to send readiness notification, ignoring");
    }
}

fn manager_init_event(m: &mut Manager, coredump_socket: OwnedFd) -> Result {
    // Children are waited for with their pidfds, which needs SIGCHLD to be blocked.
    sigprocmask_many(libc::SIG_BLOCK, &[libc::SIGCHLD])?;
    m.daemon.set_watchdog();

    let event = &mut m.daemon.event;
    let on_sigterm: SignalHandler<Manager> = Rc::new(|m, _| manager_exit(m, Ok(0)));
    for (signal, name, handler, priority, description) in [
        (
            libc::SIGINT,
            "SIGINT",
            on_sigterm.clone(),
            EVENT_PRIORITY_SIGTERM_SIGINT,
            "sigint-event-source",
        ),
        (
            libc::SIGTERM,
            "SIGTERM",
            on_sigterm,
            EVENT_PRIORITY_SIGTERM_SIGINT,
            "sigterm-event-source",
        ),
        (
            libc::SIGHUP,
            "SIGHUP",
            Rc::new(|m: &mut Manager, _: &_| on_sighup(m)),
            EVENT_PRIORITY_SIGHUP,
            "sighup-event-source",
        ),
    ] {
        let s = add_signal(event, signal, handler)
            .and_then(|s| event.set_priority(s, priority).map(|()| s))
            .map_err(|e| log_error_errno!(e, "Failed to create {name} event source"))?;
        event.set_description(s, description);
    }

    event
        .add_post(Rc::new(|m, _, _| {
            on_post(m);
            Ok(())
        }))
        .map_err(|e| log_error_errno!(e, "Failed to create post event source"))?;

    let s = event
        .add_io_owned(
            coredump_socket,
            libc::EPOLLIN as u32,
            Rc::new(|m, source, fired| {
                if let Fired::Io { fd, .. } = fired {
                    on_connect(m, source, fd);
                }
                Ok(())
            }),
        )
        .map_err(|e| log_error_errno!(e, "Failed to allocate IO event source"))?;
    event.set_description(s, "coredump-socket-event");
    event
        .set_priority(s, EVENT_PRIORITY_COREDUMP_SOCKET)
        .map_err(|e| log_error_errno!(e, "Failed to set priority of IO event source"))?;
    m.coredump_socket_event_source = Some(s);
    Ok(())
}

fn manager_open_coredump_socket() -> Result<OwnedFd> {
    let flags = SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK;
    let fd = socket(AddressFamily::Unix, SockType::Stream, flags, None)
        .map_err(|e| log_error_errno!(e, "Failed to create AF_UNIX socket"))?;
    let sa = sockaddr_un_set_path(COREDUMP_SOCKET_PATH)
        .map_err(|e| log_error_errno!(e, "Failed to set path for AF_UNIX socket"))?;
    let _ = sockaddr_un_unlink(&sa);
    {
        let _umask = UmaskGuard::new(0o077);
        bind(fd.as_fd(), &sa).map_err(|e| {
            log_error_errno!(e, "Failed to bind AF_UNIX socket at {COREDUMP_SOCKET_PATH}")
        })?;
    }
    // SAFETY: the descriptor is a socket of ours.
    Errno::result(unsafe { libc::listen(fd.as_raw_fd(), SOMAXCONN_DELUXE) }).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to listen AF_UNIX socket at {COREDUMP_SOCKET_PATH}"
        )
    })?;
    Ok(fd)
}

/// Leaves the socket with the service manager, so that nothing is lost while the service is restarted.
fn manager_push_coredump_socket(fd: &OwnedFd) {
    match notify_push_fd(fd.as_fd(), "coredump-socket") {
        Ok(_) => log_debug!("Pushed coredump socket to service manager."),
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to push coredump socket to service manager, ignoring"
            );
        }
    }
}

fn check_coredump_socket(have: bool, fd: &OwnedFd) -> Result {
    let n = fd.as_raw_fd();
    if have {
        return Err(log_full_synthetic!(
            LOG_WARNING,
            Errno::EALREADY,
            "Received multiple coredump socket ({n}), ignoring."
        ));
    }
    let valid = sd_is_socket_unix(
        fd.as_fd(),
        libc::SOCK_STREAM,
        Some(true),
        Some(COREDUMP_SOCKET_PATH),
    )
    .map_err(|e| {
        log_warning_errno!(
            e,
            "Failed to check if fd ({n}) is a valid unix socket, ignoring"
        )
    })?;
    if !valid {
        return Err(log_full_synthetic!(
            LOG_WARNING,
            Errno::EINVAL,
            "Received invalid coredump socket ({n}), ignoring."
        ));
    }
    let _ = fd_nonblock(fd.as_fd(), true);
    Ok(())
}

/// The socket that a previous instance left with the service manager.
fn manager_listen_fds() -> Result<Option<OwnedFd>> {
    let names = sd_listen_fds_with_names(false)
        .map_err(|e| log_error_errno!(e, "Failed to determine the number of file descriptors"))?;
    let mut coredump_socket = None;
    for (i, name) in names.iter().enumerate() {
        // SAFETY: the service manager passed the descriptors for us to own.
        let fd = unsafe { OwnedFd::from_raw_fd(SD_LISTEN_FDS_START + i as i32) };
        let r = if name == "coredump-socket" {
            check_coredump_socket(coredump_socket.is_some(), &fd)
        } else {
            log_warning!(
                "Received unexpected fd ({}: {name}), ignoring.",
                fd.as_raw_fd()
            );
            Err(Errno::EINVAL)
        };
        if r.is_ok() {
            coredump_socket = Some(fd);
        } else {
            let _ = notify_remove_fd_warn(name);
        }
    }
    Ok(coredump_socket)
}

/// Whether the kernel can send core files to a socket, and we are where they arrive.
///
/// Old kernels accept any core pattern, so there is no telling from that. `PIDFD_INFO_COREDUMP_SIGNAL` is of Linux 6.19,
/// newer than the protocol we use (6.17).
pub fn coredump_manager_check_requirements(log_level: i32) -> Result {
    match pidfd_info_mask_is_supported(PIDFD_INFO_COREDUMP | PIDFD_INFO_COREDUMP_SIGNAL) {
        Ok(true) => {}
        Ok(false) | Err(Errno::EOPNOTSUPP) => {
            return Err(log_full_synthetic!(
                log_level,
                Errno::EOPNOTSUPP,
                "ioctl(PIDFD_GET_INFO) does not support PIDFD_INFO_COREDUMP and/or PIDFD_INFO_COREDUMP_SIGNAL."
            ));
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to check if PIDFD_INFO_COREDUMP and PIDFD_INFO_COREDUMP_SIGNAL flags are supported by \
                 ioctl(PIDFD_GET_INFO)"
            ));
        }
    }
    log_debug!(
        "The kernel supports both PIDFD_INFO_COREDUMP and PIDFD_INFO_COREDUMP_SIGNAL, assuming the kernel coredump \
         socket is also supported."
    );

    for (kind, name) in [
        (NamespaceType::Pid, "pid"),
        (NamespaceType::User, "user"),
        (NamespaceType::Time, "time"),
    ] {
        let initial = namespace_is_init(kind).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to check if we are in the initial {name} namespace"
            )
        })?;
        if !initial {
            return Err(log_full_synthetic!(
                log_level,
                Errno::EOPNOTSUPP,
                "Running in a non-initial {name} namespace."
            ));
        }
    }
    Ok(())
}

pub fn coredump_manager() -> Result<i32> {
    log_setup();
    coredump_manager_check_requirements(LOG_ERR)?;
    mac_init()?;

    // The workers have them then, too.
    let _ = dlopen_dw(LOG_DEBUG);
    let _ = dlopen_elf(LOG_DEBUG);

    let mut m = Manager {
        daemon: Daemon::new().map_err(|e| log_error_errno!(e, "Failed to allocate event loop"))?,
        config: CoredumpConfig::load(),
        coredump_socket_event_source: None,
        workers: HashMap::new(),
        exit: None,
    };
    let coredump_socket = match manager_listen_fds()? {
        Some(fd) => fd,
        None => {
            let fd = manager_open_coredump_socket()?;
            manager_push_coredump_socket(&fd);
            fd
        }
    };
    manager_init_event(&mut m, coredump_socket)?;

    let _notify: NotifyOnDrop = notify_start(NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE);
    event_loop(&mut m).map_err(|e| log_error_errno!(e, "Event loop failed"))?;
    Ok(0)
}
