//! `src/mountfsd/mountfsd-manager.c`

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use nix::sys::socket::{
    AddressFamily, Backlog, SockFlag, SockType, UnixAddr, bind, listen, socket,
};
use sd_basic::config::SYSTEMD_MOUNTWORK_PATH;
use sd_basic::sd_daemon::{SD_LISTEN_FDS_START, sd_listen_fds};
use sd_basic::time::{RateLimit, USEC_PER_SEC};
use sd_basic::umask_util::UmaskGuard;
use sd_basic::{Errno, Result, log_error, log_error_errno};
use sd_daemon_shared::worker::{
    HasWorkerPool, WorkerPool, listen_fd_set_timeout, manager_setup_events, start_workers,
};
use sd_daemon_shared::{Daemon, application};

const MOUNTFS_WORKERS_MIN: usize = 3;
const MOUNTFS_WORKERS_MAX: usize = 4096;
const SOCKET_PATH: &str = "/run/systemd/io.systemd.MountFileSystem";

pub struct Manager {
    daemon: Daemon<Self>,
    pool: WorkerPool<Self>,
}

application!(Manager, daemon);

impl HasWorkerPool for Manager {
    fn worker_pool(&mut self) -> &mut WorkerPool<Self> {
        &mut self.pool
    }
}

pub fn manager_new() -> Result<Manager> {
    let pool = WorkerPool::new(
        SYSTEMD_MOUNTWORK_PATH,
        "MOUNTFS_FIXED_WORKER",
        MOUNTFS_WORKERS_MIN,
        MOUNTFS_WORKERS_MAX,
        RateLimit::new(5 * USEC_PER_SEC, 50),
    );
    let mut m = Manager {
        daemon: Daemon::new()?,
        pool,
    };
    manager_setup_events(&mut m)?;
    Ok(m)
}

fn make_listen_socket() -> Result<OwnedFd> {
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
    listen(&fd, Backlog::MAXCONN).map_err(|e| log_error_errno!(e, "Failed to listen on socket"))?;
    Ok(fd)
}

pub fn manager_startup(m: &mut Manager) -> Result {
    let n = sd_listen_fds(false).map_err(|e| {
        log_error_errno!(e, "Failed to determine number of passed file descriptors")
    })?;
    let listen_fd = match n {
        0 => make_listen_socket()?,
        // SAFETY: we were just told that it is ours.
        1 => unsafe { OwnedFd::from_raw_fd(SD_LISTEN_FDS_START) },
        n => {
            log_error!("Expected one listening fd, got {n}.");
            return Err(Errno::EINVAL);
        }
    };
    listen_fd_set_timeout(&listen_fd)?;
    m.pool.listen_fd = Some(listen_fd);
    start_workers(m, false)
}
