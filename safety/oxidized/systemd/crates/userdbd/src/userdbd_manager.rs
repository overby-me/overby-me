//! `src/userdb/userdbd-manager.c`

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use nix::sys::socket::{
    AddressFamily, Backlog, SockFlag, SockType, UnixAddr, bind, listen, socket,
};
use sd_basic::config::SYSTEMD_USERWORK_PATH;
use sd_basic::fs_util::symlink_idempotent;
use sd_basic::mkdir::mkdir_p;
use sd_basic::sd_daemon::{SD_LISTEN_FDS_START, sd_listen_fds};
use sd_basic::time::{RateLimit, USEC_PER_SEC};
use sd_basic::umask_util::UmaskGuard;
use sd_basic::{Errno, Result, log_error_errno};
use sd_daemon_shared::worker::{
    HasWorkerPool, WorkerPool, listen_fd_set_timeout, manager_setup_events, start_workers,
};
use sd_daemon_shared::{Daemon, application};
use sd_shared::log_error_synthetic;

const USERDB_WORKERS_MIN: usize = 3;
const USERDB_WORKERS_MAX: usize = 4096;
const SOCKET_PATH: &str = "/run/systemd/userdb/io.systemd.Multiplexer";

pub struct Manager {
    pub daemon: Daemon<Self>,
    pool: WorkerPool<Self>,
}

application!(Manager, daemon);

impl HasWorkerPool for Manager {
    fn worker_pool(&mut self) -> &mut WorkerPool<Self> {
        &mut self.pool
    }
}

pub fn manager_new() -> Result<Manager> {
    let mut pool = WorkerPool::new(
        SYSTEMD_USERWORK_PATH,
        "USERDB_FIXED_WORKER",
        USERDB_WORKERS_MIN,
        USERDB_WORKERS_MAX,
        RateLimit::new(2 * USEC_PER_SEC, 2500),
    );
    pool.defer = true;
    let mut m = Manager {
        daemon: Daemon::new()?,
        pool,
    };
    manager_setup_events(&mut m)?;
    Ok(m)
}

fn manager_make_listen_socket() -> Result<OwnedFd> {
    mkdir_p("/run/systemd/userdb", 0o755)
        .map_err(|e| log_error_errno!(e, "Failed to create /run/systemd/userdb"))?;
    let fd = socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::SOCK_CLOEXEC,
        None,
    )
    .map_err(|e| log_error_errno!(e, "Failed to bind on socket"))?;
    let _ = nix::unistd::unlink(SOCKET_PATH);
    {
        let _umask = UmaskGuard::new(0);
        bind(fd.as_raw_fd(), &UnixAddr::new(SOCKET_PATH)?)
            .map_err(|e| log_error_errno!(e, "Failed to bind socket"))?;
    }
    for alias in [
        "/run/systemd/userdb/io.systemd.NameServiceSwitch",
        "/run/systemd/userdb/io.systemd.DropIn",
    ] {
        symlink_idempotent("io.systemd.Multiplexer", alias, false)
            .map_err(|e| log_error_errno!(e, "Failed to symlink '{alias}'"))?;
    }
    listen(&fd, Backlog::MAXALLOWABLE)
        .map_err(|e| log_error_errno!(e, "Failed to listen on socket"))?;
    Ok(fd)
}

fn manager_scan_listen_fds() -> Result<Option<OwnedFd>> {
    match sd_listen_fds(true)
        .map_err(|e| log_error_errno!(e, "Failed to determine number of passed file descriptors"))?
    {
        0 => Ok(None),
        // SAFETY: we were just told that it is ours.
        1 => Ok(Some(unsafe { OwnedFd::from_raw_fd(SD_LISTEN_FDS_START) })),
        n => Err(log_error_synthetic!(
            Errno::EINVAL,
            "Expected one listening fd, got {n}."
        )),
    }
}

pub fn manager_startup(m: &mut Manager) -> Result {
    let listen_fd = match manager_scan_listen_fds()? {
        Some(fd) => fd,
        None => manager_make_listen_socket()?,
    };
    listen_fd_set_timeout(&listen_fd)?;
    m.pool.listen_fd = Some(listen_fd);
    start_workers(m, false)
}
