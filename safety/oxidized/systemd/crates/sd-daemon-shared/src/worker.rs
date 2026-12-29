//! The pool of worker processes that upstream has in userdbd-manager.c, nsresourced-manager.c and mountfsd-manager.c, and
//! the main loop of the workers from userwork.c, nsresourcework.c and mountwork.c. They differ in names and numbers only.
//!
//! Workers call accept() on the same socket. One that had no time to wait asks the manager for more of them by SIGUSR2.

use std::os::fd::{AsFd, AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::rc::Rc;

use nix::sys::socket::{SockFlag, accept4, setsockopt, sockopt};
use sd_basic::argv_util::rename_process;
use sd_basic::build_path::invoke_callout_binary;
use sd_basic::common_signal::SignalInfo;
use sd_basic::env_util::{getenv_bool, set_unset_env};
use sd_basic::errno::errno_is_resource;
use sd_basic::exit_status::EXIT_EXEC;
use sd_basic::fd_util::{fd_cloexec, fd_nonblock};
use sd_basic::io_util::fd_wait_for_event;
use sd_basic::log::log_get_max_level;
use sd_basic::pidfd_util::pidfd_get_inode_id_self_cached;
use sd_basic::pidref::{PidRef, pidref_kill, pidref_set_parent};
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork_full};
use sd_basic::sd_daemon::{SD_LISTEN_FDS_START, sd_listen_fds};
use sd_basic::signal_util::signal_to_string;
use sd_basic::syslog_util::log_level_to_string_alloc;
use sd_basic::time::{
    RateLimit, USEC_INFINITY, USEC_PER_MSEC, USEC_PER_SEC, Usec, format_timespan, now, usec_add,
};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_error_errno_field,
    log_warning,
};
use sd_event::SourceId;

use crate::daemon::{Application, Daemon, set_signal_exit};
use crate::event_source::{
    ChildStatus, add_child, add_memory_pressure, add_signal, add_sigrtmin18,
};
use crate::varlink_event::{AttachedServer, VarlinkServer};

const LISTEN_TIMEOUT_USEC: Usec = 25 * USEC_PER_SEC;

const ITERATIONS_MAX: u32 = 64;
const RUNTIME_MAX_USEC: Usec = 5 * 60 * USEC_PER_SEC;
const PRESSURE_SLEEP_TIME_USEC: Usec = 50 * USEC_PER_MSEC;
const LISTEN_IDLE_USEC: Usec = 90 * USEC_PER_SEC;

pub struct WorkerPool<M> {
    pub binary: &'static str,
    /// Tells a worker whether it is one of the first `workers_min`, which do not exit when they are idle.
    pub fixed_worker_variable: &'static str,
    pub workers_min: usize,
    pub workers_max: usize,
    pub ratelimit: RateLimit,
    /// Whether to wait for a while when too many workers were started, instead of giving up.
    pub defer: bool,
    /// More to put into the environment of a worker, called in the child.
    pub environment: fn(&M) -> Result,
    pub listen_fd: Option<OwnedFd>,
    workers_fixed: Vec<libc::pid_t>,
    workers_dynamic: Vec<libc::pid_t>,
    deferred_start_worker_event_source: Option<SourceId>,
}

pub trait HasWorkerPool: Application {
    fn worker_pool(&mut self) -> &mut WorkerPool<Self>;
}

impl<M> WorkerPool<M> {
    pub fn new(
        binary: &'static str,
        fixed_worker_variable: &'static str,
        workers_min: usize,
        workers_max: usize,
        ratelimit: RateLimit,
    ) -> Self {
        Self {
            binary,
            fixed_worker_variable,
            workers_min,
            workers_max,
            ratelimit,
            defer: false,
            environment: |_| Ok(()),
            listen_fd: None,
            workers_fixed: Vec::new(),
            workers_dynamic: Vec::new(),
            deferred_start_worker_event_source: None,
        }
    }

    fn current_workers(&self) -> usize {
        self.workers_fixed.len() + self.workers_dynamic.len()
    }
}

/// The event sources of `manager_new()`.
pub fn manager_setup_events<M: HasWorkerPool>(m: &mut M) -> Result {
    set_signal_exit(m)?;
    add_sigrtmin18(m.event_loop())?;
    if let Err(e) = add_memory_pressure(m.event_loop()) {
        log_debug_errno!(
            e,
            "Failed to allocate memory pressure event source, ignoring"
        );
    }
    m.daemon().set_watchdog();
    let on_sigusr2 = |m: &mut M, _: &SignalInfo| {
        let _ = start_workers(m, true);
    };
    add_signal(m.event_loop(), libc::SIGUSR2, Rc::new(on_sigusr2))?;
    Ok(())
}

fn on_worker_exit<M: HasWorkerPool>(m: &mut M, child: &PidRef, si: ChildStatus) {
    let pid = child.pid;
    let pool = m.worker_pool();
    pool.workers_fixed.retain(|p| *p != pid);
    pool.workers_dynamic.retain(|p| *p != pid);

    match si.code {
        libc::CLD_EXITED if si.status == EXIT_EXEC => {
            // That would be the same for the next one, over and over again.
            log_error!("Worker {pid} failed to execute worker binary, exiting.");
            m.daemon().exit(libc::EXIT_FAILURE);
            return;
        }
        libc::CLD_EXITED if si.status == libc::EXIT_SUCCESS => {
            log_debug!("Worker {pid} exited successfully.")
        }
        libc::CLD_EXITED => log_warning!(
            "Worker {pid} died with a failure exit status {}, ignoring.",
            si.status
        ),
        libc::CLD_KILLED => {
            log_warning!(
                "Worker {pid} was killed by signal {}, ignoring.",
                signal_to_string(si.status)
            );
        }
        libc::CLD_DUMPED => {
            log_warning!(
                "Worker {pid} dumped core by signal {}, ignoring.",
                signal_to_string(si.status)
            );
        }
        _ => log_warning!("Got unexpected exit code from child, ignoring."),
    }
    let _ = start_workers(m, false);
}

/// Passes on what `systemctl kill` or the service manager have set.
fn setenv_systemd_log_level() -> Result {
    set_unset_env(
        "SYSTEMD_LOG_LEVEL",
        Some(&log_level_to_string_alloc(log_get_max_level())?),
        true,
    )
}

fn exec_worker<M: HasWorkerPool>(
    m: &mut M,
    pid: libc::pid_t,
    fixed: bool,
) -> Result<std::convert::Infallible> {
    let pool = m.worker_pool();
    let (binary, fixed_worker_variable, environment) =
        (pool.binary, pool.fixed_worker_variable, pool.environment);
    let listen_fd = pool.listen_fd.take().ok_or(Errno::EBADF)?;
    if listen_fd.as_raw_fd() == SD_LISTEN_FDS_START {
        fd_cloexec(listen_fd.as_fd(), false)
            .map_err(|e| log_error_errno!(e, "Failed to turn off O_CLOEXEC for fd 3"))?;
        // It stays open for the new program.
        let _ = listen_fd.into_raw_fd();
    } else {
        // SAFETY: descriptor 3 is not open in this process, all but the socket were closed after the fork.
        Errno::result(unsafe { libc::dup2(listen_fd.as_raw_fd(), SD_LISTEN_FDS_START) })
            .map_err(|e| log_error_errno!(e, "Failed to move listen fd to 3"))?;
    }

    let set = |name: &str, value: &str| {
        set_unset_env(name, Some(value), true)
            .map_err(|e| log_error_errno!(e, "Failed to set ${name}"))
    };
    set("LISTEN_PID", &pid.to_string())?;
    if let Ok(id) = pidfd_get_inode_id_self_cached() {
        set("LISTEN_PIDFDID", &id.to_string())?;
    }
    set("LISTEN_FDS", "1")?;
    set(fixed_worker_variable, if fixed { "1" } else { "0" })?;
    environment(m)?;
    setenv_systemd_log_level()
        .map_err(|e| log_error_errno!(e, "Failed to set $SYSTEMD_LOG_LEVEL"))?;

    // The second argument is only there for rename_process() to have some space.
    let name = binary.rsplit('/').next().unwrap_or(binary);
    let e = invoke_callout_binary(binary, &[name.to_owned(), "xxxxxxxxxxxxxxxx".to_owned()]);
    log_error_errno!(e, "Failed to start worker process");
    // SAFETY: a forked child must not run the exit handlers of its parent.
    unsafe {
        libc::_exit(if errno_is_resource(e) {
            libc::EXIT_FAILURE
        } else {
            EXIT_EXEC
        })
    }
}

fn start_one_worker<M: HasWorkerPool>(m: &mut M) -> Result {
    let pool = m.worker_pool();
    let fixed = pool.workers_fixed.len() < pool.workers_min;
    let listen_fd = pool.listen_fd.as_ref().ok_or(Errno::EBADF)?.as_raw_fd();

    let r = pidref_safe_fork_full(
        "(sd-worker)",
        None,
        &mut [listen_fd],
        ForkFlags::RESET_SIGNALS
            | ForkFlags::DEATHSIG_SIGTERM
            | ForkFlags::REOPEN_LOG
            | ForkFlags::LOG
            | ForkFlags::CLOSE_ALL_FDS,
    )
    .map_err(|e| log_error_errno!(e, "Failed to fork new worker child"))?;
    let child = match r {
        ForkResult::Parent(child) => child,
        ForkResult::Child(own) => {
            let _ = exec_worker(m, own.pid, fixed);
            // SAFETY: as in exec_worker().
            unsafe { libc::_exit(libc::EXIT_FAILURE) }
        }
    };

    let pid = child.pid;
    add_child(
        m,
        child,
        Rc::new(|m, child, si| on_worker_exit(m, child, si)),
    )
    .map_err(|e| log_error_errno!(e, "Failed to watch child {pid}"))?;
    let pool = m.worker_pool();
    if fixed {
        &mut pool.workers_fixed
    } else {
        &mut pool.workers_dynamic
    }
    .push(pid);
    Ok(())
}

pub fn start_workers<M: HasWorkerPool>(m: &mut M, mut explicit_request: bool) -> Result {
    loop {
        let pool = m.worker_pool();
        let n = pool.current_workers();
        log_debug!("{n} workers running.");
        if n >= pool.workers_min && (!explicit_request || n >= pool.workers_max) {
            return Ok(());
        }
        if !pool.ratelimit.below() {
            if !pool.defer {
                log_error!("Worker threads requested too frequently, something is wrong.");
                m.daemon().exit(libc::EXIT_FAILURE);
                return Err(Errno::EUCLEAN);
            }
            // If none sticks something is wrong.
            if n == 0 {
                log_error!(
                    "Worker threads requested too frequently, but worker count is zero, something is wrong."
                );
                m.daemon().exit(libc::EXIT_FAILURE);
                return Err(Errno::EUCLEAN);
            }
            log_warning!(
                "Worker threads requested too frequently, not starting new ones for a while."
            );
            if pool.deferred_start_worker_event_source.is_none() {
                let end = pool.ratelimit.end();
                let source = m
                    .event_loop()
                    .add_time(
                        libc::CLOCK_BOOTTIME,
                        end,
                        0,
                        Rc::new(|m: &mut M, source, _| {
                            m.worker_pool().deferred_start_worker_event_source = None;
                            m.event_loop().remove(source);
                            let _ = start_workers(m, false);
                            Ok(())
                        }),
                    )
                    .map_err(|e| {
                        log_error_errno!(e, "Failed to allocate deferred start worker event source")
                    })?;
                m.worker_pool().deferred_start_worker_event_source = Some(source);
            }
            return Ok(());
        }
        start_one_worker(m)?;
        explicit_request = false;
    }
}

/// Makes accept() time out, so that workers notice when they have been idle for long enough.
pub fn listen_fd_set_timeout(listen_fd: &OwnedFd) -> Result {
    let timeout = nix::sys::time::TimeVal::new((LISTEN_TIMEOUT_USEC / USEC_PER_SEC) as i64, 0);
    setsockopt(listen_fd, sockopt::ReceiveTimeout, &timeout)
        .map_err(|e| log_error_errno!(e, "Failed to se SO_RCVTIMEO"))
}

/// Serves one connection until it is closed, or nothing has happened on it for `idle`.
fn process_connection<M: Application>(
    m: &mut M,
    attached: &AttachedServer<M>,
    fd: OwnedFd,
    idle: Usec,
) -> Result {
    attached
        .server
        .add_connection(fd)
        .map_err(|e| log_error_errno!(e, "Failed to add connection"))?;
    attached
        .attach_connections(m)
        .map_err(|e| log_error_errno!(e, "Failed to attach Varlink server to event loop"))?;
    while !attached.server.links().is_empty() && m.daemon().exit_code().is_none() {
        let busy = crate::daemon::run(m, idle)
            .map_err(|e| log_error_errno!(e, "Failed to run event loop"))?;
        if !busy {
            for link in attached.server.links() {
                link.close();
            }
            break;
        }
    }
    Ok(())
}

/// The `run()` of a worker. `new` makes its state and the server with all methods.
pub fn worker_run<M: Application>(
    name: &str,
    fixed_worker_variable: &str,
    new: impl FnOnce(Daemon<M>) -> Result<(M, VarlinkServer<M>)>,
) -> Result<i32> {
    worker_run_full(name, fixed_worker_variable, USEC_INFINITY, new)
}

/// Like [`worker_run()`], but closes connections on which nothing has happened for `connection_idle`.
pub fn worker_run_full<M: Application>(
    name: &str,
    fixed_worker_variable: &str,
    connection_idle: Usec,
    new: impl FnOnce(Daemon<M>) -> Result<(M, VarlinkServer<M>)>,
) -> Result<i32> {
    match sd_listen_fds(false) {
        Ok(1) => (),
        Ok(0) => {
            log_error!("No socket to listen on received.");
            return Err(Errno::EINVAL);
        }
        Ok(_) => {
            log_error!("Worker can only listen on a single socket at a time.");
            return Err(Errno::EINVAL);
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to determine number of listening fds"
            ));
        }
    }
    // SAFETY: we were just told that it is ours.
    let listen_fd = unsafe { OwnedFd::from_raw_fd(SD_LISTEN_FDS_START) };
    fd_nonblock(listen_fd.as_fd(), false).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to turn off non-blocking mode for listening socket"
        )
    })?;

    let (mut m, server) = new(Daemon::new()?)?;
    let attached = AttachedServer::new(server, 0, None);

    let fixed = getenv_bool(fixed_worker_variable)
        .map_err(|e| log_error_errno!(e, "Failed to parse {fixed_worker_variable}"))?;
    let listen_idle_usec = if fixed {
        USEC_INFINITY
    } else {
        LISTEN_IDLE_USEC
    };
    let parent = pidref_set_parent()
        .map_err(|e| log_error_errno!(e, "Failed to acquire pidfd of parent process"))?;

    let start_time = now(libc::CLOCK_MONOTONIC);
    let mut last_busy_usec = USEC_INFINITY;
    let mut n_iterations = 0;
    loop {
        // To flush out all memory that is in use.
        n_iterations += 1;
        if n_iterations > ITERATIONS_MAX + 1 {
            log_debug!("Exiting worker, processed {n_iterations} iterations, that's enough.");
            return Ok(0);
        }
        let n = now(libc::CLOCK_MONOTONIC);
        if n >= usec_add(start_time, RUNTIME_MAX_USEC) {
            log_debug!(
                "Exiting worker, ran for {}, that's enough.",
                format_timespan(n - start_time, 0)
            );
            return Ok(0);
        }
        if last_busy_usec == USEC_INFINITY {
            last_busy_usec = n;
        } else if listen_idle_usec != USEC_INFINITY
            && n >= usec_add(last_busy_usec, listen_idle_usec)
        {
            log_debug!(
                "Exiting worker, been idle for {}.",
                format_timespan(n - last_busy_usec, 0)
            );
            return Ok(0);
        }

        let _ = rename_process(&format!("{name}: waiting..."));
        let r = accept4(
            listen_fd.as_raw_fd(),
            SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
        );
        let _ = rename_process(&format!("{name}: processing..."));
        let fd = match r {
            // SAFETY: the kernel just made it for us.
            Ok(fd) => unsafe { OwnedFd::from_raw_fd(fd) },
            // The timeout of the socket, or somebody attached strace.
            Err(Errno::EAGAIN | Errno::EINTR) => continue,
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to accept() from listening socket"
                ));
            }
        };

        // If we did not have to wait, and there are more clients already, then more workers are needed.
        if now(libc::CLOCK_MONOTONIC) <= usec_add(n, PRESSURE_SLEEP_TIME_USEC) {
            let pending = fd_wait_for_event(listen_fd.as_fd(), libc::POLLIN, 0).map_err(|e| {
                log_error_errno!(e, "Failed to test for POLLIN on listening socket")
            })?;
            if pending & libc::POLLIN != 0 {
                pidref_kill(&parent, libc::SIGUSR2).map_err(|e| {
                    if e == Errno::ESRCH {
                        log_error_errno_field!(e, "Parent already died?")
                    } else {
                        log_error_errno!(e, "Failed to send SIGUSR2 signal to parent")
                    }
                })?;
            }
        }

        let _ = process_connection(&mut m, &attached, fd, connection_idle);
        last_busy_usec = USEC_INFINITY;
    }
}
