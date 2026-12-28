//! `src/nsresourced/nsresourced-manager.c`

use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::rc::Rc;

use indexmap::IndexSet;
use nix::sys::socket::{AddressFamily, SockFlag, SockType, UnixAddr, bind, listen, socket};
use sd_basic::config::SYSTEMD_NSRESOURCEWORK_PATH;
use sd_basic::env_util::set_unset_env;
use sd_basic::errno::{errno_is_not_supported, errno_is_privilege};
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fs_util::symlink_idempotent;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_NOTICE, LOG_WARNING};
use sd_basic::mkdir::mkdir_p;
use sd_basic::namespace_util::namespace_open_by_id;
use sd_basic::parse_util::safe_atou64;
use sd_basic::recurse_dir::{RecurseDirFlags, readdir_all};
use sd_basic::sd_daemon::{SD_LISTEN_FDS_START, sd_is_socket, sd_listen_fds_with_names};
use sd_basic::time::{RateLimit, USEC_PER_SEC};
use sd_basic::uid_classification::{
    CONTAINER_UID_MAX, CONTAINER_UID_MIN, DYNAMIC_UID_MAX, DYNAMIC_UID_MIN, uid_is_transient,
};
use sd_basic::umask_util::UmaskGuard;
use sd_basic::xattr_util::xsetxattr;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_full_errno,
    log_full_errno_field, log_warning, log_warning_errno,
};
use sd_bpf::bpf_ringbuf::RingBuffer;
use sd_daemon_shared::worker::{
    HasWorkerPool, WorkerPool, listen_fd_set_timeout, manager_setup_events, start_workers,
};
use sd_daemon_shared::{Daemon, application};
use sd_event::{HasEventLoop, SourceId};

use nsresourced::userns_registry::{
    UserNamespaceInfo, UserNamespaceReapStatus, userns_registry_load_by_userns_inode,
    userns_registry_lock, userns_registry_open_fd, userns_registry_reap_if_dead,
    userns_registry_release_by_info, userns_registry_release_by_userns_inode,
};
use nsresourced::userns_restrict::{UsernsRestrictBpf, userns_restrict_install};

const NSRESOURCE_WORKERS_MIN: usize = 5;
const NSRESOURCE_WORKERS_MAX: usize = 4096;
const SOCKET_PATH: &str = "/run/systemd/io.systemd.NamespaceResource";

pub struct Manager {
    pub daemon: Daemon<Self>,
    pool: WorkerPool<Self>,
    userns_restrict_bpf: Option<UsernsRestrictBpf>,
    userns_restrict_bpf_ring_buffer: Option<Rc<RingBuffer<OwnedFd>>>,
    userns_restrict_bpf_ring_buffer_event_source: Option<SourceId>,
    registry_fd: OwnedFd,
}

application!(Manager, daemon);

impl HasWorkerPool for Manager {
    fn worker_pool(&mut self) -> &mut WorkerPool<Self> {
        &mut self.pool
    }
}

/// Tells the workers whether to enable the interface for user namespaces.
fn worker_environment(m: &Manager) -> Result {
    let supported = if m.userns_restrict_bpf.is_some() {
        "1"
    } else {
        "0"
    };
    set_unset_env("NSRESOURCE_API", Some(supported), true)
        .map_err(|e| log_error_errno!(e, "Failed to set $NSRESOURCE_API"))
}

pub fn manager_new() -> Result<Manager> {
    let mut pool = WorkerPool::new(
        SYSTEMD_NSRESOURCEWORK_PATH,
        "NSRESOURCE_FIXED_WORKER",
        NSRESOURCE_WORKERS_MIN,
        NSRESOURCE_WORKERS_MAX,
        RateLimit::new(2 * USEC_PER_SEC, 250),
    );
    pool.defer = true;
    pool.environment = worker_environment;
    let mut m = Manager {
        daemon: Daemon::new()?,
        pool,
        userns_restrict_bpf: None,
        userns_restrict_bpf_ring_buffer: None,
        userns_restrict_bpf_ring_buffer_event_source: None,
        registry_fd: userns_registry_open_fd()
            .map_err(|e| log_error_errno!(e, "Failed to open registry directory"))?,
    };
    manager_setup_events(&mut m)?;
    Ok(m)
}

fn manager_unload_bpf(m: &mut Manager) {
    if let Some(source) = m.userns_restrict_bpf_ring_buffer_event_source.take() {
        m.event_loop().remove(source);
    }
    m.userns_restrict_bpf_ring_buffer = None;
    m.userns_restrict_bpf = None;
}

/// The caller has the lock of the registry, once there are workers.
fn manager_release_userns_by_info(m: &Manager, info: &mut UserNamespaceInfo) {
    // The kernel may use the inode number for a new namespace already, whose entry and restrictions would go then.
    if info.userns_id != 0 {
        match namespace_open_by_id(info.userns_id) {
            Ok(_) => {
                log_warning!(
                    "Refusing to release user namespace {} (id {}): the namespace is still alive.",
                    info.userns_inode,
                    info.userns_id
                );
                return;
            }
            Err(e) if e == Errno::ESTALE || errno_is_privilege(e) || errno_is_not_supported(e) => {}
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to probe liveness of user namespace {} (id {}), proceeding with release",
                    info.userns_inode,
                    info.userns_id
                );
            }
        }
    }
    userns_registry_release_by_info(m.userns_restrict_bpf.as_ref(), m.registry_fd.as_fd(), info);
}

fn manager_release_userns_by_inode(m: &Manager, inode: u64) {
    match userns_registry_load_by_userns_inode(m.registry_fd.as_fd(), inode) {
        Ok(mut info) => manager_release_userns_by_info(m, &mut info),
        Err(e) => {
            log_full_errno!(
                if e == Errno::ENOENT {
                    LOG_DEBUG
                } else {
                    LOG_WARNING
                },
                e,
                "Failed to load registry entry for user namespace {inode}, proceeding with inode-only cleanup"
            );
            userns_registry_release_by_userns_inode(
                m.userns_restrict_bpf.as_ref(),
                m.registry_fd.as_fd(),
                inode,
            );
        }
    }
}

/// Adds a user namespace that is still alive to the BPF maps. Usually it is there, but not if an upgrade had to replace the
/// maps by new ones. `info` is the entry in the registry, if the caller has it.
fn manager_restore_userns_policy(m: &Manager, inode: u64, info: Option<UserNamespaceInfo>) {
    let Some(bpf) = &m.userns_restrict_bpf else {
        return;
    };
    let info = match info.map_or_else(
        || userns_registry_load_by_userns_inode(m.registry_fd.as_fd(), inode),
        Ok,
    ) {
        Ok(info) => info,
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to load registry entry for user namespace {inode} while restoring BPF policy, ignoring"
            );
            return;
        }
    };
    if let Err(e) = bpf.register_by_inode(inode) {
        log_debug_errno!(
            e,
            "Failed to restore write restriction for user namespace {inode}, ignoring"
        );
        return;
    }

    // Older entries do not say, and those are the ones that an upgrade finds. A "self" allocation maps the UID of the caller
    // instead of a transient range, so its first UID is that of its owner, and not one that we hand out: a managed
    // allocation with one UID may have been given that of its caller by accident.
    let deny = info.setgroups_deny.unwrap_or(
        info.size == 1 && info.start_uid == info.owner && !uid_is_transient(info.start_uid),
    );
    if deny && let Err(e) = bpf.setgroups_deny_by_inode(inode) {
        log_debug_errno!(
            e,
            "Failed to restore setgroups() denial for user namespace {inode}, ignoring"
        );
    }
}

fn manager_scan_registry(m: &Manager) -> Result<IndexSet<u32>> {
    let mut registry_inodes = IndexSet::new();
    let entries = readdir_all(m.registry_fd.as_fd(), RecurseDirFlags::IGNORE_DOT)
        .map_err(|e| log_full_errno_field!(LOG_ERR, e, "Failed to enumerate registry."))?;
    for entry in entries {
        let name = entry.name.to_string_lossy();
        let Some(u) = name
            .strip_prefix('i')
            .and_then(|p| p.strip_suffix(".userns"))
        else {
            continue;
        };
        let inode = match safe_atou64(u) {
            Ok(inode) => inode,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to parse userns inode number from '{name}', skipping"
                );
                continue;
            }
        };
        let Ok(inode) = u32::try_from(inode) else {
            log_warning!("userns inode number outside of 32bit range, skipping.");
            continue;
        };
        registry_inodes.insert(inode);
        log_debug!("Found user namespace {inode} in registry directory");
    }
    Ok(registry_inodes)
}

fn manager_make_listen_socket(m: &mut Manager) -> Result {
    if m.pool.listen_fd.is_some() {
        return Ok(());
    }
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
    mkdir_p("/run/systemd/userdb", 0o755)
        .map_err(|e| log_error_errno!(e, "Failed to create /run/systemd/userdb"))?;
    symlink_idempotent(
        "../io.systemd.NamespaceResource",
        "/run/systemd/userdb/io.systemd.NamespaceResource",
        false,
    )
    .map_err(|e| log_error_errno!(e, "Failed to symlink userdb socket"))?;

    // So that we are only asked about users that we can know.
    let ids =
        format!("{CONTAINER_UID_MIN}-{CONTAINER_UID_MAX},{DYNAMIC_UID_MIN}-{DYNAMIC_UID_MAX}");
    for (xattr, value) in [
        ("user.userdb.uid", ids.as_str()),
        ("user.userdb.gid", ids.as_str()),
        ("user.userdb.username", "ns-*"),
        ("user.userdb.groupname", "ns-*"),
    ] {
        let _ = xsetxattr(AT_FDCWD, SOCKET_PATH, 0, xattr, value);
    }
    listen(&fd, nix::sys::socket::Backlog::MAXCONN)
        .map_err(|e| log_error_errno!(e, "Failed to listen on socket"))?;
    m.pool.listen_fd = Some(fd);
    Ok(())
}

/// Takes the socket, and returns the inodes of the user namespaces that the service manager keeps descriptors for. Those we
/// do not need ourselves.
fn manager_scan_listen_fds(m: &mut Manager) -> Result<IndexSet<u32>> {
    let mut fdstore_inodes = IndexSet::new();
    let names = sd_listen_fds_with_names(true).map_err(|e| {
        log_error_errno!(e, "Failed to determine number of passed file descriptors")
    })?;
    for (fd, name) in (SD_LISTEN_FDS_START..).zip(&names) {
        // SAFETY: we were just told that it is ours.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        if let Some(e) = name.strip_prefix("userns-") {
            match safe_atou64(e) {
                Ok(inode) => match u32::try_from(inode) {
                    Ok(inode) => drop(fdstore_inodes.insert(inode)),
                    Err(_) => log_warning!("Inode number outside of 32bit range, ignoring"),
                },
                Err(r) => drop(log_warning_errno!(
                    r,
                    "Failed to parse UID from fd name '{e}', ignoring"
                )),
            }
            continue;
        }
        // The name of the socket is not checked, for older versions.
        let is_socket = sd_is_socket(fd.as_fd(), libc::AF_UNIX, libc::SOCK_STREAM, Some(true))
            .map_err(|e| {
                log_error_errno!(e, "Failed to detect if passed file descriptor is a socket")
            })?;
        if is_socket {
            if m.pool.listen_fd.is_some() {
                log_error!("Passed more than one AF_UNIX/SOCK_STREAM socket, refusing.");
                return Err(Errno::ENOTUNIQ);
            }
            m.pool.listen_fd = Some(fd);
            continue;
        }
        log_warning!(
            "Closing passed file descriptor {} ({name}) we don't recognize.",
            fd.as_raw_fd()
        );
    }
    Ok(fdstore_inodes)
}

fn ringbuf_event(m: &Manager, data: &[u8]) -> Result {
    if !data.len().is_multiple_of(size_of::<u32>()) {
        return Err(Errno::EIO);
    }
    // The workers change the registry, too.
    let _lock = userns_registry_lock(m.registry_fd.as_fd())
        .map_err(|e| log_error_errno!(e, "Failed to lock registry"))?;
    for d in data.as_chunks::<4>().0 {
        let inode = u64::from(u32::from_ne_bytes(*d));
        log_debug!("Got BPF ring buffer notification that user namespace {inode} is now dead.");
        manager_release_userns_by_inode(m, inode);
    }
    Ok(())
}

fn on_ringbuf_io(m: &mut Manager) {
    let Some(ring_buffer) = m.userns_restrict_bpf_ring_buffer.clone() else {
        return;
    };
    if let Err(e) = ring_buffer.consume(|data| ringbuf_event(m, data)) {
        log_error_errno!(e, "Got failure reading from BPF ring buffer");
    }
}

fn manager_setup_bpf(m: &mut Manager) -> Result {
    let bpf = match userns_restrict_install(true) {
        Ok(bpf) => bpf,
        Err(e) => {
            log_full_errno_field!(
                LOG_NOTICE,
                e,
                "Proceeding with user namespace interfaces disabled."
            );
            return Ok(());
        }
    };
    let map = bpf.userns_ringbuf().try_clone_to_owned().map_err(|e| {
        log_error_errno!(
            sd_basic::errno::errno_of(&e),
            "Failed to get fd of ring buffer"
        )
    })?;
    let ring_buffer = RingBuffer::new(map)
        .map_err(|e| log_error_errno!(e, "Failed to allocate BPF ring buffer object"))?;
    let source = m
        .event_loop()
        .add_io(
            ring_buffer.epoll_fd().as_raw_fd(),
            libc::EPOLLIN as u32,
            Rc::new(|m: &mut Manager, _, _| {
                on_ringbuf_io(m);
                Ok(())
            }),
        )
        .map_err(|e| log_error_errno!(e, "Failed to allocate event source for BPF ring buffer"))?;
    m.userns_restrict_bpf_ring_buffer = Some(Rc::new(ring_buffer));
    m.userns_restrict_bpf_ring_buffer_event_source = Some(source);
    m.userns_restrict_bpf = Some(bpf);
    Ok(())
}

/// Puts the programs in effect, by now the maps are up to date.
fn manager_attach_bpf(m: &mut Manager) {
    let Some(bpf) = &mut m.userns_restrict_bpf else {
        return;
    };
    // Some kernels can load BPF-LSM programs but not attach them, e.g. arm64 before 7.2.
    if let Err(e) = bpf.attach(true) {
        log_full_errno_field!(
            LOG_NOTICE,
            e,
            "Proceeding with user namespace interfaces disabled."
        );
        manager_unload_bpf(m);
    }
}

pub fn manager_startup(m: &mut Manager) -> Result {
    manager_setup_bpf(m)?;
    let fdstore_inodes = manager_scan_listen_fds(m)?;
    let registry_inodes = manager_scan_registry(m)?;

    for inode in fdstore_inodes.difference(&registry_inodes) {
        log_debug!("Found stale fd store entry for user namespace {inode}, removing.");
        manager_release_userns_by_inode(m, u64::from(*inode));
    }

    // A user namespace may have died without that we were told, e.g. because the ring buffer was full. The ones that are
    // alive, or may be, get their restrictions back.
    let mut can_probe = true;
    for inode in registry_inodes {
        let inode = u64::from(inode);
        let mut info = None;
        if can_probe {
            use UserNamespaceReapStatus as Status;
            match userns_registry_reap_if_dead(
                m.userns_restrict_bpf.as_ref(),
                m.registry_fd.as_fd(),
                inode,
            ) {
                Ok(Status::Released) => continue,
                Ok(Status::Unsupported(i)) => {
                    log_debug!(
                        "Cannot detect stale registry entries, restoring the rest unconditionally."
                    );
                    can_probe = false;
                    info = Some(i);
                }
                Ok(Status::Alive(i)) => info = Some(i),
                Ok(Status::Indeterminate(i)) => info = i,
                Err(e) => {
                    log_debug_errno!(
                        e,
                        "Failed to probe liveness of user namespace {inode}, assuming alive"
                    );
                }
            }
        }
        manager_restore_userns_policy(m, inode, info);
    }

    // Until now the programs of the previous version were still attached, so there was always a policy.
    manager_attach_bpf(m);

    manager_make_listen_socket(m)?;
    if let Some(fd) = &m.pool.listen_fd {
        listen_fd_set_timeout(fd)?;
    }
    start_workers(m, false)
}
