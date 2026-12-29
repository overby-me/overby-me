//! `src/udev/udev-worker.c`: the process that applies the rules to one device after the other.

use std::cell::{Cell, RefCell};
use std::os::fd::{AsRawFd, OwnedFd};
use std::rc::Rc;

use indexmap::IndexMap;
use nix::fcntl::OFlag;
use sd_basic::errno::{errno_is_device_absent_or_empty, errno_to_name};
use sd_basic::log::{LOG_DEBUG, LOG_WARNING, log_set_max_level};
use sd_basic::process_util::{getpid_cached, set_oom_score_adjust};
use sd_basic::sd_daemon::sd_notify;
use sd_basic::time::{USEC_INFINITY, USEC_PER_MINUTE, USEC_PER_MSEC, Usec};
use sd_basic::{Errno, Result, log_debug_errno, log_error_errno};
use sd_daemon_shared::event_source::add_signal;
use sd_device::{
    Device, DeviceAction, DeviceMonitor, log_device_debug, log_device_debug_errno,
    log_device_full_errno, log_device_full_errno_field, log_device_info, log_device_uevent,
    log_device_warning_errno,
};
use sd_dissect::blockdev_util::block_device_get_whole_disk;
use sd_event::{EventLoop, HasEventLoop};
use sd_netlink::Netlink;

use crate::udev_config::UdevConfig;
use crate::udev_def::EventMode;
use crate::udev_error::device_add_errno;
use crate::udev_event::{UdevEvent, udev_event_execute_rules};
use crate::udev_rules::UdevRules;
use crate::udev_spawn::udev_event_execute_run;
use crate::udev_trace::device_trace_point;
use crate::udev_watch::{udev_watch_begin, udev_watch_end};

pub const DEFAULT_WORKER_TIMEOUT_USEC: Usec = 3 * USEC_PER_MINUTE;
pub const MIN_WORKER_TIMEOUT_USEC: Usec = USEC_PER_MSEC;

pub struct UdevWorker {
    pub rtnl: RefCell<Option<Netlink>>,
    pub monitor: RefCell<DeviceMonitor>,
    /// Global properties, set by `udevadm control`.
    pub properties: IndexMap<String, String>,
    pub rules: Rc<UdevRules>,
    pub config: UdevConfig,
    pub manager_pid: libc::pid_t,
    /// Ends the event loop once it is set.
    exit: Cell<Option<Result>>,
}

struct WorkerLoop {
    event: EventLoop<Self>,
    worker: Rc<UdevWorker>,
}

impl HasEventLoop for WorkerLoop {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl UdevWorker {
    pub fn new(
        monitor: DeviceMonitor,
        properties: IndexMap<String, String>,
        rules: Rc<UdevRules>,
        config: UdevConfig,
        manager_pid: libc::pid_t,
    ) -> Self {
        Self {
            rtnl: RefCell::new(None),
            monitor: RefCell::new(monitor),
            properties,
            rules,
            config,
            manager_pid,
            exit: Cell::new(None),
        }
    }

    /// Tells the manager. Without a way to do so there is no point in going on.
    fn notify(&self, dev: &Device, message: &str) -> Result {
        sd_notify(false, message).map(drop).inspect_err(|e| {
            log_device_warning_errno!(
                dev,
                *e,
                "Failed to send notification message to manager process"
            );
            self.exit.set(Some(Err(*e)));
        })
    }

    /// Sends the processed event to everybody who listens with sd-device or libudev.
    fn broadcast(&self, dev: &Device) -> Result {
        self.monitor
            .borrow()
            .send(None, dev)
            .map(drop)
            .inspect_err(|e| {
                log_device_warning_errno!(
                    dev,
                    *e,
                    "Failed to broadcast event to libudev listeners"
                );
                self.exit.set(Some(Err(*e)));
            })
    }
}

/// The disk a block device is on, and its device node, if locks on that matter.
pub fn udev_get_whole_disk(dev: &Device) -> Result<Option<(Device, String)>> {
    if dev.is_for_action(DeviceAction::Remove) {
        return Ok(None);
    }
    // See commit e918a1b5a94f270186dca59156354acd2a596494 of upstream for dm-,
    // 2e5b17d01347d3c3118be2b8ad63d20415dbb1f0 for md and fee854ee8ccde0cd28e0f925dea18cce35f3993d for drbd.
    let is_excluded = dev
        .sysname_startswith(&["dm-", "md", "drbd"])
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to check sysname"))?
        .is_some();
    if is_excluded {
        return Ok(None);
    }
    let disk = match block_device_get_whole_disk(dev) {
        // Not a block device, or the disk is gone already.
        Err(Errno::ENOTBLK | Errno::ENODEV) => return Ok(None),
        r => r.map_err(|e| log_device_debug_errno!(dev, e, "Failed to get whole disk device"))?,
    };
    let devname = disk
        .devname()
        .map_err(|e| log_device_debug_errno!(&disk, e, "Failed to get devname"))?;
    Ok(Some((disk, devname)))
}

/// Takes a shared lock on the disk, which others can hold an exclusive one on to keep us away, and wait for us with.
/// `EAGAIN` if somebody does, and the manager knows then.
fn worker_lock_whole_disk(worker: &UdevWorker, dev: &Device) -> Result<Option<OwnedFd>> {
    // Not on remove: the node may belong to another device by now.
    if dev.is_for_action(DeviceAction::Remove) {
        return Ok(None);
    }
    let Some((disk, whole_disk)) = udev_get_whole_disk(dev)? else {
        return Ok(None);
    };

    let fd =
        match disk.open(OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY) {
            Err(e) => {
                let ignore = errno_is_device_absent_or_empty(e);
                let suffix = if ignore { ", ignoring" } else { "" };
                log_device_debug_errno!(dev, e, "Failed to open '{whole_disk}'{suffix}");
                return if ignore { Ok(None) } else { Err(e) };
            }
            Ok(fd) => fd,
        };

    // SAFETY: takes no pointers.
    match Errno::result(unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) }) {
        Err(Errno::EAGAIN) => {
            log_device_full_errno_field!(
                dev,
                LOG_DEBUG,
                Errno::EAGAIN,
                "Block device {whole_disk} is currently locked, requeuing the event."
            );
            let _ = worker.notify(dev, &format!("TRY_AGAIN=1\nWHOLE_DISK={whole_disk}"));
            return Err(Errno::EAGAIN);
        }
        r => {
            r.map_err(|e| log_device_debug_errno!(dev, e, "Failed to flock({whole_disk})"))?;
        }
    }
    log_device_debug!(
        dev,
        "Successfully took flock(LOCK_SH) for {whole_disk}, it will be released after the event has been processed."
    );
    Ok(Some(fd))
}

nix::ioctl_write_ptr_bad!(blkroset, nix::request_code_none!(0x12, 93), libc::c_int);

/// Only when the device is new, so that people can boot read-only and then allow writes to some devices.
fn worker_mark_block_device_read_only(dev: &Device) -> Result {
    if !dev.is_for_action(DeviceAction::Add) || !dev.in_subsystem(&["block"])? {
        return Ok(());
    }
    // This is about physical devices. What is on top of them cannot write anyway.
    let is_synthetic = dev
        .sysname_startswith(&["dm-", "md", "drbd", "loop", "nbd", "zram"])
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to check sysname"))?
        .is_some();
    if is_synthetic {
        return Ok(());
    }

    let node = dev
        .devname()
        .map_err(|e| log_device_debug_errno!(dev, e, "Failed to get device node"))?;
    let fd =
        match dev.open(OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOCTTY) {
            Err(e) => {
                let ignore = errno_is_device_absent_or_empty(e);
                log_device_full_errno!(
                    dev,
                    if ignore { LOG_DEBUG } else { LOG_WARNING },
                    e,
                    "Failed to open device node '{node}'{}",
                    if ignore { ", ignoring" } else { "" }
                );
                return if ignore { Ok(()) } else { Err(e) };
            }
            Ok(fd) => fd,
        };
    // SAFETY: the argument is a pointer to an integer that outlives the call.
    unsafe { blkroset(fd.as_raw_fd(), &1) }.map_err(|e| {
        log_device_warning_errno!(dev, e, "Failed to mark block device '{node}' read-only")
    })?;
    log_device_info!(dev, "Successfully marked block device '{node}' read-only.");
    Ok(())
}

fn worker_process_device(worker: &Rc<UdevWorker>, dev: &Device) -> Result {
    log_device_uevent(dev, "Processing device");

    // See https://systemd.io/BLOCK_DEVICE_LOCKING
    let _lock = match worker_lock_whole_disk(worker, dev) {
        Err(Errno::EAGAIN) => return Ok(()),
        r => r?,
    };

    if worker.config.blockdev_read_only {
        let _ = worker_mark_block_device_read_only(dev);
    }

    // What we do is not a reason for another event.
    if let Err(e) = udev_watch_end(worker, dev) {
        log_device_warning_errno!(dev, e, "Failed to remove inotify watch, ignoring");
    }

    let mut event = UdevEvent::new(dev, Some(worker.clone()), EventMode::UdevWorker);
    event.trace = worker.config.trace;
    udev_event_execute_rules(&mut event, &worker.rules)?;
    udev_event_execute_run(&mut event);

    if worker.rtnl.borrow().is_none() {
        worker.rtnl.replace(event.rtnl.take());
    }

    if event.inotify_watch
        && let Err(e) = udev_watch_begin(worker, dev)
    {
        log_device_warning_errno!(dev, e, "Failed to add inotify watch, ignoring");
    }

    // On remove the database entry is gone, and has to stay that way.
    if !dev.is_for_action(DeviceAction::Remove) {
        dev.add_property("ID_PROCESSING", None).map_err(|e| {
            log_device_warning_errno!(dev, e, "Failed to remove 'ID_PROCESSING' property")
        })?;
        dev.update_db().map_err(|e| {
            log_device_warning_errno!(dev, e, "Failed to update database under /run/udev/data/")
        })?;
    }

    log_device_uevent(dev, "Device processed");
    if worker.broadcast(dev).is_ok() {
        let _ = worker.notify(dev, "PROCESSED=1");
    }
    Ok(())
}

fn worker_device_monitor_handler(worker: &Rc<UdevWorker>, dev: &Device) {
    if let Err(e) = worker_process_device(worker, dev) {
        log_device_warning_errno!(dev, e, "Failed to process device, ignoring");
        let _ = device_add_errno(dev, e);
        // As far as it was processed.
        if worker.broadcast(dev).is_err() {
            return;
        }
        let name = errno_to_name(e as i32).map_or(String::new(), |n| format!("\nERRNO_NAME={n}"));
        if worker
            .notify(dev, &format!("ERRNO={}{name}", e as i32))
            .is_err()
        {
            return;
        }
    }
    // OPTIONS="log_level=" may have changed it.
    log_set_max_level(worker.config.log_level);
}

pub fn udev_worker_main(worker: &Rc<UdevWorker>, dev: &Device) -> Result {
    device_trace_point!(worker_spawned, dev, pid getpid_cached());

    // Only the manager is protected.
    if let Err(e) = set_oom_score_adjust(0) {
        log_debug_errno!(e, "Failed to reset OOM score, ignoring");
    }

    let event =
        EventLoop::new().map_err(|e| log_error_errno!(e, "Failed to allocate event loop"))?;
    let mut m = WorkerLoop {
        event,
        worker: worker.clone(),
    };
    add_signal(
        &mut m.event,
        libc::SIGTERM,
        Rc::new(|m: &mut WorkerLoop, _| {
            m.worker.exit.set(Some(Ok(())));
        }),
    )
    .map_err(|e| log_error_errno!(e, "Failed to set SIGTERM event"))?;

    let fd = {
        let mut monitor = worker.monitor.borrow_mut();
        monitor
            .start()
            .map_err(|e| log_error_errno!(e, "Failed to start device monitor"))?;
        monitor.fd().as_raw_fd()
    };
    m.event
        .add_io(
            fd,
            libc::EPOLLIN as u32,
            Rc::new(|m: &mut WorkerLoop, _, _| {
                let received = m.worker.monitor.borrow_mut().receive();
                if let Ok(Some(dev)) = received {
                    worker_device_monitor_handler(&m.worker, &dev);
                }
                Ok(())
            }),
        )
        .map_err(|e| log_error_errno!(e, "Failed to attach event loop to device monitor"))?;

    // The one we were started for.
    worker_device_monitor_handler(worker, dev);

    loop {
        if let Some(r) = worker.exit.get() {
            return r.map_err(|e| log_error_errno!(e, "Event loop failed"));
        }
        sd_event::run(&mut m, USEC_INFINITY)
            .map_err(|e| log_error_errno!(e, "Event loop failed"))?;
    }
}
