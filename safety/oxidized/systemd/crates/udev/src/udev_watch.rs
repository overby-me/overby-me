//! `src/udev/udev-watch.c`: a block device that somebody had open for writing may have changed, which the kernel does
//! not tell. So there are inotify watches on device nodes, and a synthetic uevent when one is closed.
//!
//! /run/udev/watch/ has two symlinks for each watch, from the watch handle to the device ID and back.

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::rc::Rc;

use nix::dir::Dir;
use nix::fcntl::{AT_FDCWD, OFlag, open};
use nix::sys::stat::Mode;
use nix::unistd::{UnlinkatFlags, symlinkat, unlinkat};
use sd_basic::common_signal::SignalInfo;
use sd_basic::daemon_util::notify_push_fd;
use sd_basic::dirent_util::read_entries_all;
use sd_basic::errno::{errno_is_device_absent, errno_is_transient, errno_of};
use sd_basic::fs_util::{open_mkdir, readlinkat_malloc};
use sd_basic::inotify_util::{InotifyEvent, inotify_add_watch, inotify_events, inotify_init1};
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::parse_util::safe_atoi;
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork};
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::sd_daemon::sd_notify;
use sd_basic::signal_util::{si_code_from_process, signalfd_new, sigprocmask_many};
use sd_basic::string_util::{DIGITS, in_charset, strna};
use sd_basic::time::{USEC_PER_MINUTE, USEC_PER_SEC};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno, log_warning,
    log_warning_errno,
};
use sd_daemon_shared::event_source::add_child;
use sd_device::{Device, DeviceAction, log_device_debug, log_device_debug_errno};
use sd_dissect::blockdev_util::block_device_is_whole_disk;
use sd_dissect::reread_partition_table::{RereadPartitionTableFlags, reread_partition_table};

use crate::udev_manager::{
    EVENT_PRIORITY_INOTIFY_WATCH, Manager, event_reset_time_relative, manager_create_queue_file,
    manager_requeue_locked_events_by_device,
};
use crate::udev_trace::device_trace_point;
use crate::udev_worker::UdevWorker;

const WATCH_DIR: &str = "/run/udev/watch/";
const WATCH_DIR_OLD: &str = "/run/udev/watch.old/";

fn open_watch_dir() -> Result<OwnedFd> {
    open(
        WATCH_DIR,
        OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_RDONLY,
        Mode::empty(),
    )
}

fn unlink_at(dirfd: &OwnedFd, name: &str) -> Result {
    match unlinkat(dirfd, name, UnlinkatFlags::NoRemoveDir) {
        Err(Errno::ENOENT) => Ok(()),
        r => r,
    }
}

fn device_new_from_watch_handle(wd: i32) -> Result<Device> {
    if wd < 0 {
        return Err(Errno::EBADF);
    }
    Device::new_from_device_id(&readlinkat_malloc(AT_FDCWD, &format!("{WATCH_DIR}{wd}"))?)
}

fn entry_names(dir: &str) -> Result<(Dir, Vec<String>)> {
    let mut d = Dir::open(
        dir,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    let names = read_entries_all(&mut d)?
        .iter()
        .filter_map(|e| e.name().filter(|n| !n.starts_with('.')).map(str::to_owned))
        .collect();
    Ok((d, names))
}

/// Logs all watches, and what is wrong with them.
pub fn udev_watch_dump() {
    let (dir, names) = match entry_names(WATCH_DIR) {
        Err(e) => {
            log_full_errno!(
                if e == Errno::ENOENT {
                    LOG_DEBUG
                } else {
                    LOG_WARNING
                },
                e,
                "Failed to open old watches directory '{WATCH_DIR}'"
            );
            return;
        }
        Ok(r) => r,
    };
    let read = |name: &str| readlinkat_malloc(dir.as_fd(), name);
    let devnode_of = |id: &str| {
        Device::new_from_device_id(id)
            .and_then(|d| d.devname())
            .ok()
    };

    let (mut pending, ids): (Vec<&String>, Vec<&String>) =
        names.iter().partition(|n| safe_atoi(n).is_ok());
    for id in ids {
        let wd = match read(id) {
            Ok(wd) => wd,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Found broken inotify watch, failed to read symlink {id}, ignoring"
                );
                continue;
            }
        };
        let devnode = devnode_of(id);
        let devnode = strna(devnode.as_deref());
        match read(&wd) {
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Found broken inotify watch {wd} on {devnode} ({id}), failed to read symlink {wd}, ignoring"
                );
            }
            Ok(back) if back != *id => log_warning!(
                "Found broken inotify watch {wd} on {devnode} ({id}), broken symlink chain: {id} → {wd} → {back}"
            ),
            Ok(_) => {
                log_debug!("Found inotify watch {wd} on {devnode} ({id}).");
                pending.retain(|p| **p != wd);
            }
        }
    }

    for w in pending {
        let id = match read(w) {
            Ok(id) => id,
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Found broken inotify watch {w}, failed to read symlink {w}, ignoring"
                );
                continue;
            }
        };
        let devnode = devnode_of(&id);
        let wd = read(&id).ok();
        let wd = wd.as_deref().unwrap_or("(null)");
        log_warning!(
            "Found broken inotify watch {wd} on {} ({id}), broken symlink chain: {w} → {id} → {wd}",
            strna(devnode.as_deref())
        );
    }
}

fn on_synthesized_events_clear(manager: &mut Manager) {
    for uuid in manager.synthesized_events.drain(..) {
        log_warning!("Could not receive synthesized event with UUID {uuid}, ignoring.");
    }
}

fn synthesize_change_one(manager: &mut Manager, dev: &Device) -> Result {
    log_device_debug!(
        dev,
        "device is closed, synthesising 'change' on {}",
        dev.syspath()
    );
    let uuid = dev
        .trigger_with_uuid(DeviceAction::Change)
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to trigger 'change' uevent"))?;

    device_trace_point!(synthetic_change_event, dev);

    // As long as we wait for one, /run/udev/queue stays. Usually events come in the order they were triggered, so it is
    // enough to know the latest ones.
    while manager.synthesized_events.len() >= 1024 {
        if let Some(id) = manager.synthesized_events.shift_remove_index(0) {
            log_debug!(
                "Too many synthesized events are waiting, forgetting synthesized event with UUID {id}."
            );
        }
    }
    manager.synthesized_events.insert(uuid);

    let r = event_reset_time_relative(
        &mut manager.daemon.event,
        &mut manager.synthesized_events_clear_event_source,
        USEC_PER_MINUTE,
        USEC_PER_SEC,
        Rc::new(|m, _, _| {
            on_synthesized_events_clear(m);
            Ok(())
        }),
        sd_event::PRIORITY_NORMAL,
        "synthesized-events-clear",
        true,
    );
    if let Err(e) = r {
        log_debug_errno!(
            e,
            "Failed to reset timer event source for clearing synthesized event UUIDs"
        );
    }
    Ok(())
}

fn synthesize_change(manager: &mut Manager, dev: &Device) -> Result {
    if dev.sysname_startswith(&["dm-"])?.is_some() || !block_device_is_whole_disk(dev)? {
        return synthesize_change_one(manager, dev);
    }

    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::LOG
        | ForkFlags::REOPEN_LOG;
    let pidref = match pidref_safe_fork("(udev-synth)", flags)? {
        ForkResult::Child(_) => {
            let _ = reread_partition_table(
                dev,
                RereadPartitionTableFlags::FORCE_UEVENT | RereadPartitionTableFlags::BSD_LOCK,
            );
            // SAFETY: a forked child must not run the exit handlers of its parent.
            unsafe { libc::_exit(libc::EXIT_SUCCESS) }
        }
        ForkResult::Parent(pidref) => pidref,
    };

    let pid = pidref.pid;
    let handler = Rc::new(move |m: &mut Manager, _: &_, _| {
        m.synthesize_change_children.shift_remove(&pid);
    });
    match add_child(manager, pidref, handler) {
        Err(e) => {
            log_debug_errno!(e, "Failed to add child event source for {pid}, ignoring");
        }
        Ok(_) => {
            manager.synthesize_change_children.insert(pid);
        }
    }
    Ok(())
}

fn manager_process_inotify(manager: &mut Manager, e: &InotifyEvent) {
    if e.mask & libc::IN_IGNORED != 0 {
        log_debug!(
            "Received inotify event about removal of watch handle {}.",
            e.wd
        );
        if let Err(error) = udev_watch_clear_by_wd(None, None, e.wd) {
            log_warning_errno!(
                error,
                "Failed to remove saved symlink(s) for watch handle {}, ignoring",
                e.wd
            );
        }
        return;
    }
    if e.mask & libc::IN_CLOSE_WRITE == 0 {
        return;
    }

    // The device may be removed just after it was closed.
    let dev = match device_new_from_watch_handle(e.wd) {
        Ok(dev) => dev,
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to create sd_device object from watch handle, ignoring"
            );
            return;
        }
    };
    log_device_debug!(&dev, "Received inotify event of watch handle {}.", e.wd);

    let _ = manager_create_queue_file(manager);
    let _ = manager_requeue_locked_events_by_device(manager, &dev);
    let _ = synthesize_change(manager, &dev);
}

fn on_inotify(manager: &mut Manager) -> Result {
    let Some(fd) = &manager.inotify_fd else {
        return Ok(());
    };
    let mut buffer = [0; 16 * 1024];
    let l = match nix::unistd::read(fd, &mut buffer) {
        Err(e) if errno_is_transient(e) => return Ok(()),
        r => r.map_err(|e| log_error_errno!(e, "Failed to read inotify fd"))?,
    };
    for e in inotify_events(&buffer[..l], LOG_WARNING) {
        manager_process_inotify(manager, &e);
    }
    Ok(())
}

/// Takes over the watches of a previous udevd that did not hand over its inotify descriptor.
fn udev_watch_restore(manager: &mut Manager) -> Result {
    let remove_old = || {
        let _ = rm_rf(WATCH_DIR_OLD, RemoveFlags::ROOT | RemoveFlags::PHYSICAL);
    };
    remove_old();
    match std::fs::rename(WATCH_DIR, WATCH_DIR_OLD).map_err(|e| errno_of(&e)) {
        Err(Errno::ENOENT) => return Ok(()),
        r => {
            r.map_err(|e| log_warning_errno!(e, "Failed to move watches directory '{WATCH_DIR}'"))?;
        }
    }

    let (dir, names) = entry_names(WATCH_DIR_OLD).map_err(|e| {
        remove_old();
        log_warning_errno!(e, "Failed to open old watches directory '{WATCH_DIR_OLD}'")
    })?;
    for id in names.iter().filter(|n| !in_charset(n, DIGITS)) {
        match Device::new_from_device_id(id) {
            Ok(dev) => {
                let _ = manager_add_watch(manager, &dev);
            }
            Err(e) => {
                let wd = readlinkat_malloc(dir.as_fd(), id).ok();
                log_full_errno!(
                    if errno_is_device_absent(e) {
                        LOG_DEBUG
                    } else {
                        LOG_WARNING
                    },
                    e,
                    "Failed to create sd_device object from device ID '{id}' for watch handle '{}', ignoring",
                    strna(wd.as_deref())
                );
            }
        }
    }
    remove_old();
    Ok(())
}

/// Uses the inotify descriptor from the service manager, or a new one if there was none.
pub fn manager_init_inotify(manager: &mut Manager, fd: Option<OwnedFd>) -> Result {
    if let Some(fd) = fd {
        let n = fd.as_raw_fd();
        if manager.inotify_fd.is_some() {
            log_warning!("Received multiple inotify fd ({n}), ignoring.");
            return Err(Errno::EALREADY);
        }
        log_debug!("Received inotify fd ({n}) from service manager.");
        manager.inotify_fd = Some(fd);
        return Ok(());
    }
    if manager.inotify_fd.is_some() {
        return Ok(());
    }

    let fd = inotify_init1(libc::IN_CLOEXEC)
        .map_err(|e| log_error_errno!(e, "Failed to create inotify descriptor"))?;
    log_debug!(
        "Initialized new inotify instance, restoring inotify watches of previous invocation."
    );
    manager.inotify_fd = Some(fd);
    let _ = udev_watch_restore(manager);
    match manager
        .inotify_fd
        .as_ref()
        .map_or(Ok(false), |fd| notify_push_fd(fd.as_fd(), "inotify"))
    {
        Err(e) => {
            log_warning_errno!(e, "Failed to push inotify fd to service manager, ignoring");
        }
        Ok(_) => log_debug!("Pushed inotify fd to service manager."),
    }
    Ok(())
}

pub fn manager_start_inotify(manager: &mut Manager) -> Result {
    manager_init_inotify(manager, None)?;
    udev_watch_dump();

    let Some(fd) = manager.inotify_fd.as_ref().map(AsRawFd::as_raw_fd) else {
        return Ok(());
    };
    let source = manager
        .daemon
        .event
        .add_io(fd, libc::EPOLLIN as u32, Rc::new(|m, _, _| on_inotify(m)))
        .map_err(|e| log_error_errno!(e, "Failed to create inotify event source"))?;
    manager
        .daemon
        .event
        .set_priority(source, EVENT_PRIORITY_INOTIFY_WATCH)
        .map_err(|e| log_error_errno!(e, "Failed to set priority to inotify event source"))?;
    manager
        .daemon
        .event
        .set_description(source, "manager-inotify");
    manager.inotify_event = Some(source);
    Ok(())
}

/// Removes both symlinks of a watch handle.
fn udev_watch_clear_by_wd(dev: Option<&Device>, dirfd: Option<&OwnedFd>, wd: i32) -> Result {
    let opened;
    let dirfd = match dirfd {
        Some(dirfd) => dirfd,
        None => {
            opened = open_watch_dir()
                .map_err(|e| log_device_debug_errno!(dev, e, "Failed to open {WATCH_DIR}"))?;
            &opened
        }
    };

    let wd = wd.to_string();
    let read = |name: &str| {
        readlinkat_malloc(dirfd.as_fd(), name)
            .map_err(|e| log_device_debug_errno!(dev, e, "Failed to read '{WATCH_DIR}{name}'"))
    };
    let clear = || {
        let id = read(&wd)?;
        let back = read(&id)?;
        if back != wd {
            log_device_debug!(dev, "Unmatching watch handle found: {wd} -> {id} -> {back}");
            return Err(Errno::ESTALE);
        }
        unlink_at(dirfd, &id)
            .map_err(|e| log_device_debug_errno!(dev, e, "Failed to remove '{WATCH_DIR}{id}'"))
    };
    if readlinkat_malloc(dirfd.as_fd(), &wd) == Err(Errno::ENOENT) {
        return Ok(());
    }
    let r = clear();
    r.and(
        unlink_at(dirfd, &wd)
            .map_err(|e| log_device_debug_errno!(dev, e, "Failed to remove '{WATCH_DIR}{wd}'")),
    )
}

/// Removes both symlinks of a device. Returns the watch handle, if there was one.
fn udev_watch_clear(dev: &Device, dirfd: &OwnedFd) -> Result<Option<i32>> {
    let id = dev
        .device_id()
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get device ID"))?;
    if readlinkat_malloc(dirfd.as_fd(), &id) == Err(Errno::ENOENT) {
        return Ok(None);
    }

    let read = |name: &str| {
        readlinkat_malloc(dirfd.as_fd(), name).map_err(|e| {
            log_device_debug_errno!(dev, e, "Failed to read symlink '{WATCH_DIR}{name}'")
        })
    };
    let clear = || {
        let wd_str = read(&id)?;
        let wd = safe_atoi(&wd_str).map_err(|e| {
            log_device_debug_errno!(
                dev,
                e,
                "Failed to parse watch handle from symlink '{WATCH_DIR}{id}'"
            )
        })?;
        if wd < 0 {
            log_device_debug!(dev, "Invalid watch handle {wd}.");
            return Err(Errno::EBADF);
        }
        let owner = read(&wd_str)?;
        if owner != id {
            log_device_debug!(
                dev,
                "Symlink '{WATCH_DIR}{wd_str}' is owned by another device '{owner}'."
            );
            return Err(Errno::ENOENT);
        }
        // Nobody else removes a symlink that is ours, or replaces it by one of another device. So this need not be
        // atomic.
        if let Err(e) = unlink_at(dirfd, &wd_str) {
            log_device_debug_errno!(dev, e, "Failed to remove '{WATCH_DIR}{wd_str}', ignoring");
        }
        Ok(Some(wd))
    };
    let r = clear();
    // This one is always ours.
    if let Err(e) = unlink_at(dirfd, &id) {
        log_device_debug_errno!(dev, e, "Failed to remove '{WATCH_DIR}{id}', ignoring");
    }
    r
}

fn inotify_rm_watch(fd: BorrowedFd, wd: i32) {
    // SAFETY: takes no pointers.
    unsafe { libc::inotify_rm_watch(fd.as_raw_fd(), wd) };
}

pub fn manager_add_watch(manager: &Manager, dev: &Device) -> Result {
    // The device node is gone, and may belong to another device by now.
    if dev.is_for_action(DeviceAction::Remove) {
        return Ok(());
    }
    let devnode = dev
        .devname()
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get device node"))?;
    let id = dev
        .device_id()
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get device ID"))?;
    let dirfd = open_mkdir("/run/udev/watch", OFlag::O_CLOEXEC | OFlag::O_RDONLY, 0o755)
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to create and open '{WATCH_DIR}'"))?;
    let inotify_fd = manager.inotify_fd.as_ref().ok_or(Errno::EBADF)?.as_fd();

    let _ = udev_watch_clear(dev, &dirfd);

    log_device_debug!(dev, "Adding watch on '{devnode}'");
    let wd = inotify_add_watch(inotify_fd, &devnode, libc::IN_CLOSE_WRITE)
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to watch device node '{devnode}'"))?;

    // The handle may have been used before.
    let _ = udev_watch_clear_by_wd(Some(dev), Some(&dirfd), wd);

    let wd_str = wd.to_string();
    let link = |target: &str, name: &str| {
        symlinkat(target, &dirfd, name).map_err(|e| {
            log_device_debug_errno!(
                dev,
                e,
                "Failed to create symlink '{WATCH_DIR}{name}' to '{target}'"
            )
        })
    };
    link(&wd_str, &id)
        .and_then(|()| link(&id, &wd_str))
        .inspect_err(|_| {
            let _ = unlink_at(&dirfd, &id);
            inotify_rm_watch(inotify_fd, wd);
        })
}

pub fn manager_remove_watch(manager: &Manager, dev: &Device) -> Result {
    let dirfd = match open_watch_dir() {
        Err(Errno::ENOENT) => return Ok(()),
        r => r.map_err(|e| log_device_debug_errno!(dev, e, "Failed to open {WATCH_DIR}"))?,
    };
    if let Some(wd) = udev_watch_clear(dev, &dirfd)?
        && let Some(fd) = &manager.inotify_fd
    {
        log_device_debug!(dev, "Removing watch handle {wd}.");
        inotify_rm_watch(fd.as_fd(), wd);
    }
    Ok(())
}

/// Asks the manager for something, and waits until it is done.
fn notify_and_wait_signal(worker: &UdevWorker, dev: &Device, message: &str) -> Result {
    if dev.devname().is_err() {
        return Ok(());
    }

    sigprocmask_many(libc::SIG_BLOCK, &[libc::SIGUSR1])?;
    let fd = signalfd_new(&[libc::SIGUSR1], libc::SFD_CLOEXEC)?;
    if !sd_notify(false, message)? {
        return Ok(());
    }
    loop {
        let si = match SignalInfo::read(fd.as_fd()) {
            Err(Errno::EINTR) => continue,
            r => r?,
        };
        if !si_code_from_process(si.code) {
            log_debug!(
                "Received SIGUSR1 with unexpected .si_code {}, ignoring.",
                si.code
            );
        } else if si.pid != worker.manager_pid {
            log_debug!(
                "Received SIGUSR1 from unexpected process [{}], ignoring.",
                si.pid
            );
        } else {
            return Ok(());
        }
    }
}

pub fn udev_watch_begin(worker: &UdevWorker, dev: &Device) -> Result {
    if dev.is_for_action(DeviceAction::Remove) {
        return Ok(());
    }
    notify_and_wait_signal(worker, dev, "INOTIFY_WATCH_ADD=1")
}

pub fn udev_watch_end(worker: &UdevWorker, dev: &Device) -> Result {
    notify_and_wait_signal(worker, dev, "INOTIFY_WATCH_REMOVE=1")
}
