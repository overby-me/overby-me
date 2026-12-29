//! `src/udev/udev-manager.c`: the queue of events, and the workers that process them.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::rc::Rc;

use indexmap::{IndexMap, IndexSet};
use nix::unistd::unlink;
use sd_basic::cgroup_util::{
    CGroupFlags, cg_attach, cg_create, cg_kill, cg_kill_kernel_sigkill, cg_pid_get_path,
};
use sd_basic::daemon_util::{
    NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE, notify_push_fd, notify_reloading,
    notify_remove_fd_warn, notify_start,
};
use sd_basic::errno::{errno_is_device_absent, errno_is_not_supported, errno_is_privilege};
use sd_basic::fs_util::touch;
use sd_basic::id128::Id128;
use sd_basic::io_util::fd_wait_for_event;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING, log_close};
use sd_basic::notify_recv::notify_recv_with_fds_strv;
use sd_basic::path_util::{path_extract_directory, path_join};
use sd_basic::pidref::{
    PidRef, pidref_equal, pidref_kill, pidref_kill_and_sigcont, pidref_sigqueue,
};
use sd_basic::process_util::{ForkFlags, ForkResult, getpid_cached, pidref_safe_fork};
use sd_basic::sd_daemon::{sd_is_socket, sd_listen_fds_with_names, sd_notify};
use sd_basic::selinux_util::mac_selinux_maybe_reload;
use sd_basic::signal_util::signal_to_string;
use sd_basic::strv::{strv_contains, strv_find_startswith};
use sd_basic::time::{USEC_PER_MINUTE, USEC_PER_SEC, Usec, format_timespan, now, usec_add};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno, log_warning,
    log_warning_errno,
};
use sd_daemon_shared::daemon::event_loop;
use sd_daemon_shared::event_source::{
    ChildStatus, add_child, add_memory_pressure, add_signal, add_sigrtmin18,
};
use sd_daemon_shared::{AttachedServer, Daemon, application};
use sd_device::{
    Device, DeviceAction, DeviceMonitor, MonitorNetlinkGroup, NetlinkAddress, log_device_debug,
    log_device_error, log_device_error_errno, log_device_uevent, log_device_warning,
    log_device_warning_errno,
};
use sd_event::{Enabled, EventLoop, Handler, PRIORITY_NORMAL, SourceId};
use sd_shared::notify_recv::notify_socket_prepare;

use crate::udev_builtin::{
    udev_builtin_exit, udev_builtin_init, udev_builtin_reload, udev_builtin_should_reload,
};
use crate::udev_config::{
    UdevConfig, manager_deserialize_config, manager_kill_worker_timeout, manager_reload_config,
    manager_revert_config, manager_serialize_config,
};
use crate::udev_def::{ResolveNameTiming, UdevReloadFlags};
use crate::udev_error::{
    device_add_errno, device_add_exit_status, device_add_signal, device_broadcast_on_error,
};
use crate::udev_rules::{
    UdevRules, udev_rules_apply_static_dev_perms, udev_rules_load, udev_rules_should_reload,
};
use crate::udev_spawn::udev_warn_timeout;
use crate::udev_trace::device_trace_point;
use crate::udev_varlink::manager_start_varlink_server;
use crate::udev_watch::{
    manager_add_watch, manager_init_inotify, manager_remove_watch, manager_start_inotify,
    udev_watch_dump,
};
use crate::udev_worker::{UdevWorker, udev_get_whole_disk, udev_worker_main};

const EVENT_REQUEUE_INTERVAL_USEC: Usec = 200 * sd_basic::time::USEC_PER_MSEC;
const EVENT_REQUEUE_TIMEOUT_USEC: Usec = 3 * USEC_PER_MINUTE;

// The order matters, from the most important event source to the least.

/// Before monitor and inotify, to stop these at once. What they still read has to be serialized.
const EVENT_PRIORITY_SIGTERM: i64 = PRIORITY_NORMAL - 7;
/// Before the notifications of the workers: IN_IGNORED has to be seen before a request for a new watch.
pub(crate) const EVENT_PRIORITY_INOTIFY_WATCH: i64 = PRIORITY_NORMAL - 6;
/// Before the exit of workers, which report what they did right before that.
const EVENT_PRIORITY_WORKER_NOTIFY: i64 = PRIORITY_NORMAL - 5;
/// Before the timers that kill workers.
const EVENT_PRIORITY_WORKER_EXIT: i64 = PRIORITY_NORMAL - 4;
const EVENT_PRIORITY_WORKER_TIMER: i64 = PRIORITY_NORMAL - 3;
/// Before the monitor, or a flood of uevents would keep the queue from being processed. After the workers, to know
/// which of them are done.
const EVENT_PRIORITY_POST: i64 = PRIORITY_NORMAL - 2;
const EVENT_PRIORITY_DEVICE_MONITOR: i64 = PRIORITY_NORMAL - 1;
const EVENT_PRIORITY_SIGHUP: i64 = PRIORITY_NORMAL + 1;
/// No user gets in the way of the service.
pub(crate) const EVENT_PRIORITY_VARLINK: i64 = PRIORITY_NORMAL + 2;
/// Only there to trigger the post event source.
const EVENT_PRIORITY_REQUEUE_EVENT: i64 = PRIORITY_NORMAL + 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EventState {
    Queued,
    Running,
    /// Somebody else has a lock on the block device.
    Locked,
}

/// A uevent that is not processed yet.
struct Event {
    worker: Option<libc::pid_t>,
    state: EventState,
    dev: Device,
    action: DeviceAction,
    id: Option<String>,
    devpath: String,
    devpath_old: Option<String>,
    devnode: Option<String>,
    // For a locked device.
    requeue_next_usec: Usec,
    requeue_timeout_usec: Usec,
    whole_disk: Option<String>,
    /// The last event that has to be processed before this one, or was so already. By sequence number.
    blocker: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerState {
    Running,
    Idle,
    Killed,
}

struct Worker {
    pidref: PidRef,
    timeout_warning_event_source: Option<SourceId>,
    timeout_kill_event_source: Option<SourceId>,
    address: NetlinkAddress,
    state: WorkerState,
    /// The sequence number of the event.
    event: Option<u64>,
}

pub struct Manager {
    pub(crate) daemon: Daemon<Self>,
    workers: IndexMap<libc::pid_t, Worker>,
    /// By sequence number, i.e. in the order in which they have to be processed.
    events: BTreeMap<u64, Event>,
    workers_cgroup: Option<String>,

    rules: Option<Rc<UdevRules>>,
    pub(crate) properties: IndexMap<String, String>,

    monitor: Option<DeviceMonitor>,
    monitor_event_source: Option<SourceId>,
    pub(crate) varlink_server: Option<AttachedServer<Self>>,

    worker_notify_socket_path: String,

    // For udev_watch.
    pub(crate) inotify_fd: Option<OwnedFd>,
    pub(crate) inotify_event: Option<SourceId>,
    /// Processes that will cause uevents.
    pub(crate) synthesize_change_children: IndexSet<libc::pid_t>,
    /// The UUIDs of uevents we caused and did not receive yet.
    pub(crate) synthesized_events: IndexSet<Id128>,
    pub(crate) synthesized_events_clear_event_source: Option<SourceId>,

    kill_workers_event: Option<SourceId>,

    /// Events in the state `Locked`, by device node and by the time to look at them again.
    locked_events_by_disk: HashMap<String, Vec<u64>>,
    locked_events_by_time: BTreeSet<(Usec, u64)>,
    requeue_locked_events_timer_event_source: Option<SourceId>,

    last_usec: Usec,

    pub(crate) config_by_udev_conf: UdevConfig,
    pub(crate) config_by_command: UdevConfig,
    pub(crate) config_by_kernel: UdevConfig,
    pub(crate) config_by_control: UdevConfig,
    pub(crate) config: UdevConfig,

    queue_file_created: bool,
    pub(crate) stop_exec_queue: bool,
    exit: bool,
    children_max_reached_logged: bool,
}

application!(Manager, daemon);

/// `event_reset_time_relative()`: sets a timer, creating it if needed. One that is enabled already is only changed with
/// `force_reset`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn event_reset_time_relative<M: 'static>(
    event: &mut EventLoop<M>,
    source: &mut Option<SourceId>,
    usec: Usec,
    accuracy: Usec,
    handler: Handler<M>,
    priority: i64,
    description: &'static str,
    force_reset: bool,
) -> Result {
    let usec = usec_add(event.now(libc::CLOCK_MONOTONIC), usec);
    let id = match *source {
        Some(id) if !force_reset && event.enabled(id) != Enabled::Off => return Ok(()),
        Some(id) => {
            event.set_time(id, usec)?;
            event.set_time_accuracy(id, accuracy)?;
            event.set_enabled(id, Enabled::OneShot)?;
            id
        }
        None => *source.insert(event.add_time(libc::CLOCK_MONOTONIC, usec, accuracy, handler)?),
    };
    event.set_priority(id, priority)?;
    event.set_description(id, description);
    Ok(())
}

fn event_source_disable<M>(event: &mut EventLoop<M>, source: Option<SourceId>) -> Result {
    source.map_or(Ok(()), |id| event.set_enabled(id, Enabled::Off))
}

impl Manager {
    pub fn new() -> Result<Self> {
        Ok(Self {
            daemon: Daemon::new()?,
            workers: IndexMap::new(),
            events: BTreeMap::new(),
            workers_cgroup: None,
            rules: None,
            properties: IndexMap::new(),
            monitor: None,
            monitor_event_source: None,
            varlink_server: None,
            worker_notify_socket_path: String::new(),
            inotify_fd: None,
            inotify_event: None,
            synthesize_change_children: IndexSet::new(),
            synthesized_events: IndexSet::new(),
            synthesized_events_clear_event_source: None,
            kill_workers_event: None,
            locked_events_by_disk: HashMap::new(),
            locked_events_by_time: BTreeSet::new(),
            requeue_locked_events_timer_event_source: None,
            last_usec: 0,
            config_by_udev_conf: UdevConfig::default(),
            config_by_command: UdevConfig::default(),
            config_by_kernel: UdevConfig::default(),
            config_by_control: UdevConfig::default(),
            config: UdevConfig::default(),
            queue_file_created: false,
            stop_exec_queue: false,
            exit: false,
            children_max_reached_logged: false,
        })
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        udev_builtin_exit();
    }
}

/// The device is no longer waited for.
fn event_unlock(manager: &mut Manager, seqnum: u64) {
    let Some(event) = manager.events.get_mut(&seqnum) else {
        return;
    };
    manager
        .locked_events_by_time
        .remove(&(event.requeue_next_usec, seqnum));
    let Some(disk) = event.whole_disk.take() else {
        return;
    };
    if let Some(l) = manager.locked_events_by_disk.get_mut(&disk) {
        l.retain(|s| *s != seqnum);
        if l.is_empty() {
            manager.locked_events_by_disk.remove(&disk);
        }
    }
}

/// Forgets the event, as it is done.
fn event_enter_processed(manager: &mut Manager, seqnum: u64) {
    event_unlock(manager, seqnum);
    if let Some(pid) = manager.events.remove(&seqnum).and_then(|e| e.worker)
        && let Some(worker) = manager.workers.get_mut(&pid)
    {
        worker.event = None;
    }
}

fn manager_kill_workers(manager: &mut Manager, signo: i32) {
    for worker in manager.workers.values_mut() {
        worker.state = WorkerState::Killed;
        let _ = pidref_kill(&worker.pidref, signo);
    }
}

/// Makes the workers start over, with the present configuration.
pub(crate) fn manager_terminate_workers(manager: &mut Manager) {
    manager_kill_workers(manager, libc::SIGTERM);
}

pub(crate) fn manager_reset_kill_workers_timer(manager: &mut Manager) -> Result {
    let event = &mut manager.daemon.event;
    if manager.workers.is_empty() {
        return event_source_disable(event, manager.kill_workers_event).map_err(|e| {
            log_warning_errno!(
                e,
                "Failed to disable timer event source for cleaning up workers"
            )
        });
    }
    event_reset_time_relative(
        event,
        &mut manager.kill_workers_event,
        3 * USEC_PER_SEC,
        USEC_PER_SEC,
        Rc::new(|m: &mut Manager, _, _| {
            log_debug!("Cleaning up idle workers.");
            manager_terminate_workers(m);
            Ok(())
        }),
        EVENT_PRIORITY_WORKER_TIMER,
        "kill-workers-event",
        false,
    )
    .map_err(|e| {
        log_warning_errno!(
            e,
            "Failed to enable timer event source for cleaning up workers"
        )
    })
}

pub(crate) fn manager_exit(manager: &mut Manager) {
    if manager.exit {
        return;
    }
    manager.exit = true;
    let _ = sd_notify(false, NOTIFY_STOPPING_MESSAGE);

    // No new events from here on.
    if let Some(server) = manager.varlink_server.take() {
        server.free(manager);
    }
    let _ = manager_serialize_config(manager);

    // The descriptors stay: workers may still ask for watches, and if one fails its event has to be broadcast.
    manager.daemon.event.drop_source(&mut manager.inotify_event);
    manager
        .daemon
        .event
        .drop_source(&mut manager.monitor_event_source);

    manager_terminate_workers(manager);
    manager
        .daemon
        .event
        .drop_source(&mut manager.kill_workers_event);
    let _ = event_source_disable(
        &mut manager.daemon.event,
        manager.requeue_locked_events_timer_event_source,
    );
}

pub(crate) fn notify_ready(manager: &Manager) {
    if manager.exit {
        return;
    }
    let message = format!(
        "READY=1\nSTATUS=Processing with {} children at max",
        manager.config.children_max
    );
    if let Err(e) = sd_notify(false, &message) {
        log_warning_errno!(e, "Failed to send readiness notification, ignoring");
    }
}

fn resolve_name_timing(manager: &Manager) -> ResolveNameTiming {
    manager
        .config
        .resolve_name_timing
        .unwrap_or(ResolveNameTiming::Early)
}

/// Reads again what changed. Without `force` that is looked for every three seconds at most.
pub(crate) fn manager_reload(manager: &mut Manager, force: bool) {
    if manager.exit {
        return;
    }
    let now_usec = manager.daemon.event.now(libc::CLOCK_MONOTONIC);
    if !force && now_usec < usec_add(manager.last_usec, 3 * USEC_PER_SEC) {
        return;
    }
    manager.last_usec = now_usec;

    // Here, so that the workers inherit it.
    mac_selinux_maybe_reload();

    let mut flags = udev_builtin_should_reload();
    if udev_rules_should_reload(manager.rules.as_deref()) {
        flags |= UdevReloadFlags::RULES | UdevReloadFlags::KILL_WORKERS;
    }
    // udev.conf alone is no reason.
    if flags.is_empty() && !force {
        return;
    }

    let _ = notify_reloading();

    flags |= manager_reload_config(manager);

    if flags.contains(UdevReloadFlags::KILL_WORKERS) {
        manager_terminate_workers(manager);
    }

    udev_builtin_reload(flags);

    if flags.contains(UdevReloadFlags::RULES) {
        match udev_rules_load(resolve_name_timing(manager), &[]) {
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Failed to read udev rules, using the previously loaded rules, ignoring"
                );
            }
            Ok(rules) => manager.rules = Some(Rc::new(rules)),
        }
    }

    notify_ready(manager);
}

pub(crate) fn manager_revert(manager: &mut Manager) {
    if !manager_revert_config(manager).is_empty() {
        manager_terminate_workers(manager);
    }
}

fn on_worker_timeout_kill(manager: &mut Manager, pid: libc::pid_t) {
    let Some(worker) = manager.workers.get_mut(&pid) else {
        return;
    };
    let _ = pidref_kill_and_sigcont(&worker.pidref, manager.config.timeout_signal);
    worker.state = WorkerState::Killed;
    if let Some(seqnum) = worker.event {
        let dev = manager.events.get(&seqnum).map(|e| &e.dev);
        log_device_error!(dev, "Worker [{pid}] processing SEQNUM={seqnum} killed.");
    }
}

fn on_worker_timeout_warning(manager: &mut Manager, pid: libc::pid_t) {
    if let Some(seqnum) = manager.workers.get(&pid).and_then(|w| w.event) {
        let dev = manager.events.get(&seqnum).map(|e| &e.dev);
        log_device_warning!(
            dev,
            "Worker [{pid}] processing SEQNUM={seqnum} is taking a long time."
        );
    }
}

fn worker_attach_event(manager: &mut Manager, pid: libc::pid_t, seqnum: u64) {
    let kill_timeout = manager_kill_worker_timeout(manager);
    let warn_timeout = udev_warn_timeout(manager.config.timeout_usec);
    let (Some(worker), Some(event)) = (
        manager.workers.get_mut(&pid),
        manager.events.get_mut(&seqnum),
    ) else {
        return;
    };
    worker.state = WorkerState::Running;
    worker.event = Some(seqnum);
    event.state = EventState::Running;
    event.worker = Some(pid);

    let _ = event_reset_time_relative(
        &mut manager.daemon.event,
        &mut worker.timeout_warning_event_source,
        warn_timeout,
        USEC_PER_SEC,
        Rc::new(move |m, _, _| {
            on_worker_timeout_warning(m, pid);
            Ok(())
        }),
        EVENT_PRIORITY_WORKER_TIMER,
        "worker-timeout-warn",
        true,
    );
    let _ = event_reset_time_relative(
        &mut manager.daemon.event,
        &mut worker.timeout_kill_event_source,
        kill_timeout,
        USEC_PER_SEC,
        Rc::new(move |m, _, _| {
            on_worker_timeout_kill(m, pid);
            Ok(())
        }),
        EVENT_PRIORITY_WORKER_TIMER,
        "worker-timeout-kill",
        true,
    );
}

/// Returns the event that the worker was processing.
fn worker_detach_event(manager: &mut Manager, pid: libc::pid_t) -> Option<u64> {
    let worker = manager.workers.get_mut(&pid)?;
    let seqnum = worker.event.take();
    if let Some(event) = seqnum.and_then(|s| manager.events.get_mut(&s)) {
        event.worker = None;
    }
    if worker.state != WorkerState::Killed {
        worker.state = WorkerState::Idle;
    }
    let _ = event_source_disable(
        &mut manager.daemon.event,
        worker.timeout_warning_event_source,
    );
    let _ = event_source_disable(&mut manager.daemon.event, worker.timeout_kill_event_source);
    seqnum
}

fn on_worker_exit(manager: &mut Manager, si: ChildStatus) {
    let seqnum = worker_detach_event(manager, si.pid);
    let dev = seqnum
        .and_then(|s| manager.events.get(&s))
        .map(|e| e.dev.clone());
    if let Some(mut worker) = manager.workers.shift_remove(&si.pid) {
        manager
            .daemon
            .event
            .drop_source(&mut worker.timeout_warning_event_source);
        manager
            .daemon
            .event
            .drop_source(&mut worker.timeout_kill_event_source);
    }

    let is_failure = if si.code == libc::CLD_EXITED {
        if si.status == 0 {
            log_device_debug!(dev.as_ref(), "Worker [{}] exited.", si.pid);
        } else {
            log_device_warning!(
                dev.as_ref(),
                "Worker [{}] exited with return code {}.",
                si.pid,
                si.status
            );
            if let Some(dev) = &dev {
                let _ = device_add_exit_status(dev, si.status);
            }
        }
        si.status != 0
    } else {
        log_device_warning!(
            dev.as_ref(),
            "Worker [{}] terminated by signal {} ({}).",
            si.pid,
            si.status,
            signal_to_string(si.status)
        );
        if let Some(dev) = &dev {
            let _ = device_add_signal(dev, si.status);
        }
        true
    };
    if is_failure && let (Some(dev), Some(monitor)) = (&dev, &manager.monitor) {
        let _ = device_broadcast_on_error(dev, monitor);
    }
    if let Some(seqnum) = seqnum {
        event_enter_processed(manager, seqnum);
    }
}

fn worker_new(
    manager: &mut Manager,
    address: NetlinkAddress,
    pidref: PidRef,
) -> Result<libc::pid_t> {
    let pid = pidref.pid;
    let child = pidref.clone();
    let source = add_child(manager, child, Rc::new(|m, _, si| on_worker_exit(m, si)))?;
    manager
        .daemon
        .event
        .set_priority(source, EVENT_PRIORITY_WORKER_EXIT)?;
    let worker = Worker {
        pidref,
        timeout_warning_event_source: None,
        timeout_kill_event_source: None,
        address,
        state: WorkerState::Idle,
        event: None,
    };
    manager.workers.insert(pid, worker);
    Ok(pid)
}

fn worker_main(
    manager: &mut Manager,
    monitor: DeviceMonitor,
    manager_pid: libc::pid_t,
    dev: &Device,
) -> Result {
    if let Some(cgroup) = &manager.workers_cgroup {
        cg_attach(cgroup, 0)
            .map_err(|e| log_error_errno!(e, "Failed to move worker into cgroup '{cgroup}'"))?;
    }
    // SAFETY: the process has one thread only.
    unsafe { std::env::set_var("NOTIFY_SOCKET", &manager.worker_notify_socket_path) };
    let worker = UdevWorker::new(
        monitor,
        std::mem::take(&mut manager.properties),
        manager.rules.clone().ok_or(Errno::EINVAL)?,
        manager.config.clone(),
        manager_pid,
    );
    udev_worker_main(&Rc::new(worker), dev)
}

fn worker_spawn(manager: &mut Manager, seqnum: u64) -> Result {
    let mut worker_monitor = DeviceMonitor::new_full(MonitorNetlinkGroup::None, None)?;
    worker_monitor.set_description(Some("worker"));
    if let Some(monitor) = &manager.monitor {
        worker_monitor.allow_unicast_sender(monitor);
    }
    let Some(dev) = manager.events.get(&seqnum).map(|e| e.dev.clone()) else {
        return Ok(());
    };

    let manager_pid = getpid_cached();
    let r = pidref_safe_fork("(udev-worker)", ForkFlags::DEATHSIG_SIGTERM)
        .map_err(|e| log_error_errno!(e, "Failed to fork() worker"))?;
    let pidref = match r {
        ForkResult::Child(_) => {
            let r = worker_main(manager, worker_monitor, manager_pid, &dev);
            log_close();
            // The event loop of the manager must not be touched, as both share its epoll instance.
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

    let pid = worker_new(manager, worker_monitor.address(), pidref)
        .map_err(|e| log_error_errno!(e, "Failed to create worker object"))?;
    worker_attach_event(manager, pid, seqnum);
    log_device_debug!(
        &dev,
        "Worker [{pid}] is forked for processing SEQNUM={seqnum}."
    );
    Ok(())
}

fn event_run(manager: &mut Manager, seqnum: u64) -> Result {
    let Some(dev) = manager.events.get(&seqnum).map(|e| e.dev.clone()) else {
        return Ok(());
    };
    log_device_uevent(&dev, "Device ready for processing");

    let idle: Vec<_> = manager
        .workers
        .values()
        .filter(|w| w.state == WorkerState::Idle)
        .map(|w| (w.pidref.pid, w.address))
        .collect();
    for (pid, address) in idle {
        let Some(monitor) = &manager.monitor else {
            break;
        };
        if let Err(e) = monitor.send(Some(address), &dev) {
            log_device_error_errno!(
                &dev,
                e,
                "Worker [{pid}] did not accept message, killing the worker"
            );
            if let Some(worker) = manager.workers.get_mut(&pid) {
                let _ = pidref_kill(&worker.pidref, libc::SIGKILL);
                worker.state = WorkerState::Killed;
            }
            continue;
        }
        worker_attach_event(manager, pid, seqnum);
        return Ok(());
    }

    // E.g. because we just killed the only idle worker. Then on_post() tries again after it is gone.
    if manager.workers.len() >= manager.config.children_max as usize {
        return Ok(());
    }
    worker_spawn(manager, seqnum)
}

/// Whether the paths are the same, or one is below the other.
pub fn devpath_conflict(a: Option<&str>, b: Option<&str>) -> bool {
    let (Some(a), Some(b)) = (a, b) else {
        return false;
    };
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    long.strip_prefix(short)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Finds the latest event before this one that is about the same device, a parent or a child.
fn event_find_blocker(manager: &mut Manager, seqnum: u64) {
    let Some(event) = manager.events.get(&seqnum) else {
        return;
    };
    if event
        .blocker
        .is_some_and(|b| manager.events.contains_key(&b))
    {
        return;
    }
    // There was nothing between the previous blocker and this event, so continue from there.
    let found = manager
        .events
        .range(..event.blocker.unwrap_or(seqnum))
        .rev()
        .find(|(_, e)| {
            let old = (event.devpath_old.as_deref(), e.devpath_old.as_deref());
            event.id == e.id
                || devpath_conflict(Some(&event.devpath), Some(&e.devpath))
                || devpath_conflict(Some(&event.devpath), old.1)
                || devpath_conflict(old.0, Some(&e.devpath))
                || (event.devnode.is_some() && event.devnode == e.devnode)
        });
    let blocker = found.map(|(s, _)| *s);
    if let Some(blocker) = blocker {
        log_device_debug!(&event.dev, "SEQNUM={seqnum} blocked by SEQNUM={blocker}");
    }
    if let Some(event) = manager.events.get_mut(&seqnum) {
        event.blocker = blocker;
    }
}

fn manager_can_process_event(manager: &mut Manager) -> bool {
    let n = manager.workers.len();
    if n < manager.config.children_max as usize
        || manager
            .workers
            .values()
            .any(|w| w.state == WorkerState::Idle)
    {
        manager.children_max_reached_logged = false;
        return true;
    }
    // Once is enough, however many events are waiting.
    if !manager.children_max_reached_logged {
        log_debug!("Maximum number ({n}) of children reached.");
        manager.children_max_reached_logged = true;
    }
    false
}

fn event_queue_start(manager: &mut Manager) -> Result {
    if manager.events.is_empty() || manager.stop_exec_queue {
        return Ok(());
    }
    if let Err(e) = event_source_disable(&mut manager.daemon.event, manager.kill_workers_event) {
        log_warning_errno!(
            e,
            "Failed to disable event source for cleaning up idle workers, ignoring"
        );
    }

    // This may kill idle workers.
    manager_reload(manager, false);
    if !manager_can_process_event(manager) {
        return Ok(());
    }

    let queued: Vec<u64> = manager
        .events
        .iter()
        .filter(|(_, e)| e.state == EventState::Queued)
        .map(|(s, _)| *s)
        .collect();
    for seqnum in queued {
        event_find_blocker(manager, seqnum);
        if manager
            .events
            .get(&seqnum)
            .is_none_or(|e| e.blocker.is_some())
        {
            continue;
        }
        event_run(manager, seqnum)?;
        if !manager_can_process_event(manager) {
            break;
        }
    }
    Ok(())
}

fn manager_requeue_locked_events(manager: &mut Manager) -> Result {
    let now_usec = manager.daemon.event.now(libc::CLOCK_MONOTONIC);
    while let Some(&(next_usec, seqnum)) = manager.locked_events_by_time.first() {
        if next_usec > now_usec {
            // The handler has nothing to do, as on_post() follows.
            return event_reset_time_relative(
                &mut manager.daemon.event,
                &mut manager.requeue_locked_events_timer_event_source,
                next_usec - now_usec,
                USEC_PER_SEC,
                Rc::new(|_, _, _| Ok(())),
                EVENT_PRIORITY_REQUEUE_EVENT,
                "requeue-locked-events",
                true,
            );
        }
        manager.locked_events_by_time.pop_first();
        event_unlock(manager, seqnum);
        if let Some(event) = manager.events.get_mut(&seqnum) {
            event.state = EventState::Queued;
        }
    }
    event_source_disable(
        &mut manager.daemon.event,
        manager.requeue_locked_events_timer_event_source,
    )
}

/// After a new event for the device, or when it was closed, it is likely not to be locked any more. If it still is the
/// events will be back soon.
pub(crate) fn manager_requeue_locked_events_by_device(
    manager: &mut Manager,
    dev: &Device,
) -> Result {
    if manager.locked_events_by_disk.is_empty() {
        return Ok(());
    }
    let Some((_, devname)) = udev_get_whole_disk(dev)? else {
        return Ok(());
    };
    for seqnum in manager
        .locked_events_by_disk
        .remove(&devname)
        .unwrap_or_default()
    {
        event_unlock(manager, seqnum);
        if let Some(event) = manager.events.get_mut(&seqnum) {
            event.state = EventState::Queued;
        }
    }
    Ok(())
}

/// An error means that the event is not to be processed.
fn event_enter_locked(manager: &mut Manager, seqnum: u64, whole_disk: Option<&str>) -> Result {
    let now_usec = manager.daemon.event.now(libc::CLOCK_MONOTONIC);
    let event = manager.events.get_mut(&seqnum).ok_or(Errno::ESTALE)?;
    let action = event.action;

    if event.requeue_timeout_usec > 0 && event.requeue_timeout_usec <= now_usec {
        log_device_warning!(
            &event.dev,
            "The underlying block device is locked by a process more than {}, skipping event (SEQNUM={seqnum}, ACTION={action}).",
            format_timespan(EVENT_REQUEUE_TIMEOUT_USEC, USEC_PER_MINUTE)
        );
        return Err(Errno::ETIMEDOUT);
    }

    // The delay keeps us from being busy with nothing else.
    event.requeue_next_usec = usec_add(now_usec, EVENT_REQUEUE_INTERVAL_USEC);
    if event.requeue_timeout_usec == 0 {
        event.requeue_timeout_usec = usec_add(now_usec, EVENT_REQUEUE_TIMEOUT_USEC);
    }

    let Some(disk) = whole_disk.filter(|d| !d.is_empty()) else {
        log_device_warning!(
            &event.dev,
            "Unexpected notify message received, skipping event (SEQNUM={seqnum}, ACTION={action})."
        );
        return Err(Errno::EBADMSG);
    };
    event.whole_disk = Some(disk.to_owned());
    event.state = EventState::Locked;
    manager
        .locked_events_by_time
        .insert((event.requeue_next_usec, seqnum));
    manager
        .locked_events_by_disk
        .entry(disk.to_owned())
        .or_default()
        .push(seqnum);
    Ok(())
}

fn event_queue_insert(manager: &mut Manager, dev: &Device) -> Result {
    let optional = |r: Result<String>| match r {
        Err(Errno::ENOENT) => Ok(None),
        r => r.map(Some),
    };
    if let Ok(uuid) = dev.trigger_uuid() {
        manager.synthesized_events.shift_remove(&uuid);
    }

    // Only a monitor provides devices with these.
    let seqnum = dev.seqnum()?;
    let event = Event {
        worker: None,
        state: EventState::Queued,
        dev: dev.clone(),
        action: dev.action()?,
        id: optional(dev.device_id())?,
        devpath: dev.devpath(),
        devpath_old: optional(dev.property_value("DEVPATH_OLD"))?,
        devnode: optional(dev.devname())?,
        requeue_next_usec: 0,
        requeue_timeout_usec: 0,
        whole_disk: None,
        blocker: None,
    };

    if manager.events.contains_key(&seqnum) {
        log_device_warning!(dev, "The event (SEQNUM={seqnum}) has been already queued.");
        return Err(Errno::EALREADY);
    }
    // The kernel sometimes sends events in the wrong order. Then this one may block some that are queued already.
    for (_, e) in manager.events.range_mut(seqnum..) {
        e.blocker = None;
    }
    if let Some((last, _)) = manager
        .events
        .last_key_value()
        .filter(|(last, _)| **last > seqnum)
    {
        log_device_debug!(
            dev,
            "Unordered event is received (last queued event seqnum={last}, newly received event seqnum={seqnum}), reordering."
        );
    }
    manager.events.insert(seqnum, event);
    log_device_uevent(dev, "Device is queued");
    Ok(())
}

/// Leaves events that nobody processes any more in the buffer of a socket, which the service manager keeps for the
/// next udevd.
fn manager_serialize_events(manager: &Manager) -> Result {
    let storage = DeviceMonitor::new_full(MonitorNetlinkGroup::None, None)
        .map_err(|e| log_warning_errno!(e, "Failed to create new device monitor instance"))?;
    let mut n = 0;
    for event in manager
        .events
        .values()
        .filter(|e| e.state == EventState::Queued)
    {
        if let Err(e) = storage.send(Some(storage.address()), &event.dev) {
            log_device_warning_errno!(
                &event.dev,
                e,
                "Failed to save event to socket storage, ignoring"
            );
            continue;
        }
        n += 1;
    }
    if n == 0 {
        return Ok(());
    }
    notify_push_fd(storage.fd(), "event-serialization").map_err(|e| {
        log_warning_errno!(
            e,
            "Failed to push event serialization fd to service manager"
        )
    })?;
    log_debug!("Serialized {n} events.");
    Ok(())
}

/// Makes sure that a descriptor from the service manager is a netlink socket.
fn verify_netlink_socket(fd: &OwnedFd, name: &str) -> Result {
    let n = fd.as_raw_fd();
    let is_netlink = sd_is_socket(fd.as_fd(), libc::AF_NETLINK, libc::SOCK_RAW, None)
        .map_err(|e| log_warning_errno!(e, "Failed to verify type of {name} ({n})"))?;
    if !is_netlink {
        log_warning!("Received invalid {name} ({n}), ignoring.");
        return Err(Errno::EINVAL);
    }
    Ok(())
}

fn manager_deserialize_events(manager: &mut Manager, fd: OwnedFd) -> Result {
    // The kernel did not get to tell us anything yet.
    if !manager.events.is_empty() {
        log_warning!(
            "Received multiple event storage socket ({}).",
            fd.as_raw_fd()
        );
        return Err(Errno::EALREADY);
    }
    verify_netlink_socket(&fd, "event storage socket")?;

    let mut storage = DeviceMonitor::new_full(MonitorNetlinkGroup::None, Some(fd))
        .map_err(|e| log_warning_errno!(e, "Failed to initialize event storage"))?;
    let address = storage.address();
    storage.allow_unicast_address(address);

    let mut n = 0;
    loop {
        match fd_wait_for_event(storage.fd(), libc::POLLIN, 0) {
            Err(Errno::EINTR) => continue,
            Err(e) => {
                return Err(log_warning_errno!(
                    e,
                    "Failed to wait for event from event storage"
                ));
            }
            Ok(0) => break,
            Ok(_) => {}
        }
        let dev = match storage.receive() {
            Err(e) => {
                log_warning_errno!(e, "Failed to receive device from event storage, ignoring");
                continue;
            }
            Ok(None) => continue,
            Ok(Some(dev)) => dev,
        };
        if let Err(e) = event_queue_insert(manager, &dev) {
            log_device_warning_errno!(
                &dev,
                e,
                "Failed to insert device into event queue, ignoring"
            );
            continue;
        }
        n += 1;
    }
    if n > 0 {
        let _ = manager_create_queue_file(manager);
    }
    log_debug!("Deserialized {n} events.");
    Ok(())
}

fn on_uevent(manager: &mut Manager, dev: &Device) {
    device_trace_point!(kernel_uevent_received, dev);

    let _ = manager_create_queue_file(manager);
    let _ = dev.ensure_usec_initialized(None);
    if let Err(e) = event_queue_insert(manager, dev) {
        log_device_error_errno!(dev, e, "Failed to insert device into event queue");
        return;
    }
    let _ = manager_requeue_locked_events_by_device(manager, dev);
}

/// Uses the socket from the service manager, or a new one if there was none.
fn manager_init_device_monitor(manager: &mut Manager, fd: Option<OwnedFd>) -> Result {
    if let Some(fd) = &fd {
        if manager.monitor.is_some() {
            log_warning!(
                "Received multiple netlink socket ({}), ignoring.",
                fd.as_raw_fd()
            );
            return Err(Errno::EALREADY);
        }
        verify_netlink_socket(fd, "netlink socket")?;
    } else if manager.monitor.is_some() {
        return Ok(());
    }
    let monitor = DeviceMonitor::new_full(MonitorNetlinkGroup::Kernel, fd)
        .map_err(|e| log_error_errno!(e, "Failed to initialize device monitor"))?;
    manager.monitor = Some(monitor);
    Ok(())
}

fn manager_start_device_monitor(manager: &mut Manager) -> Result {
    manager_init_device_monitor(manager, None)?;
    let Some(monitor) = &mut manager.monitor else {
        return Ok(());
    };
    monitor.set_description(Some("manager"));
    monitor
        .start()
        .map_err(|e| log_error_errno!(e, "Failed to start device monitor"))?;
    let source = manager
        .daemon
        .event
        .add_io(
            monitor.fd().as_raw_fd(),
            libc::EPOLLIN as u32,
            Rc::new(|m: &mut Manager, _, _| {
                if let Some(Ok(Some(dev))) = m.monitor.as_mut().map(DeviceMonitor::receive) {
                    on_uevent(m, &dev);
                }
                Ok(())
            }),
        )
        .map_err(|e| log_error_errno!(e, "Failed to attach event to device monitor"))?;
    manager
        .daemon
        .event
        .set_priority(source, EVENT_PRIORITY_DEVICE_MONITOR)
        .map_err(|e| log_error_errno!(e, "Failed to set priority to device monitor"))?;
    manager
        .daemon
        .event
        .set_description(source, "sd-device-monitor");
    manager.monitor_event_source = Some(source);
    Ok(())
}

/// Adds or removes the inotify watch a worker asked for, and tells it that this was done.
fn on_worker_watch_request(manager: &mut Manager, sender: &PidRef, dev: &Device, add: bool) {
    let mut r = if add {
        manager_add_watch(manager, dev)
    } else {
        manager_remove_watch(manager, dev)
    };
    if add && r.is_err_and(errno_is_device_absent) {
        r = Ok(());
    }
    if let Err(e) = r {
        let what = if add { "add" } else { "remove" };
        log_device_warning_errno!(dev, e, "Failed to {what} inotify watch, ignoring");
    }

    let value = r.map_or_else(|e| -(e as i32), |()| 0);
    if let Err(e) = pidref_sigqueue(sender, libc::SIGUSR1, value) {
        log_device_warning_errno!(
            dev,
            e,
            "Failed to send signal to worker process [{}], killing the worker process",
            sender.pid
        );
        let _ = pidref_kill(sender, libc::SIGTERM);
        if let Some(worker) = manager.workers.get_mut(&sender.pid) {
            worker.state = WorkerState::Killed;
        }
    }
}

fn on_worker_notify(manager: &mut Manager, fd: &OwnedFd) -> Result {
    let message = match notify_recv_with_fds_strv(fd.as_fd()) {
        Err(Errno::EAGAIN) => return Ok(()),
        r => r?,
    };
    let (sender, tags) = (&message.pidref, &message.tags);

    let Some(worker) = manager
        .workers
        .get(&sender.pid)
        .filter(|w| pidref_equal(&w.pidref, sender))
    else {
        log_warning!(
            "Received notify datagram of unknown process [{}], ignoring.",
            sender.pid
        );
        return Ok(());
    };

    for (tag, add) in [
        ("INOTIFY_WATCH_ADD=1", true),
        ("INOTIFY_WATCH_REMOVE=1", false),
    ] {
        if strv_contains(tags, tag) {
            if let Some(dev) = worker
                .event
                .and_then(|s| manager.events.get(&s))
                .map(|e| e.dev.clone())
            {
                on_worker_watch_request(manager, sender, &dev, add);
            }
            return Ok(());
        }
    }

    let Some(seqnum) = worker_detach_event(manager, sender.pid) else {
        return Ok(());
    };
    if strv_contains(tags, "TRY_AGAIN=1") {
        match event_enter_locked(manager, seqnum, strv_find_startswith(tags, "WHOLE_DISK=")) {
            Ok(()) => return Ok(()),
            Err(e) => {
                if let (Some(event), Some(monitor)) =
                    (manager.events.get(&seqnum), &manager.monitor)
                {
                    let _ = device_add_errno(&event.dev, e);
                    let _ = device_broadcast_on_error(&event.dev, monitor);
                }
            }
        }
    }
    event_enter_processed(manager, seqnum);
    Ok(())
}

fn manager_start_worker_notify(manager: &mut Manager) -> Result {
    let failed = |e| log_error_errno!(e, "Failed to prepare worker notification socket");
    let (fd, path) = notify_socket_prepare().map_err(failed)?;
    manager.worker_notify_socket_path = path;
    let raw = fd.as_raw_fd();
    let handler: Handler<Manager> = Rc::new(move |m, _, _| on_worker_notify(m, &fd));
    let event = &mut manager.daemon.event;
    let source = event
        .add_io(raw, libc::EPOLLIN as u32, handler)
        .map_err(failed)?;
    event
        .set_priority(source, EVENT_PRIORITY_WORKER_NOTIFY)
        .map_err(failed)?;
    event.set_description(source, "notify-socket");
    Ok(())
}

pub(crate) fn manager_create_queue_file(manager: &mut Manager) -> Result {
    if manager.queue_file_created {
        return Ok(());
    }
    touch("/run/udev/queue")
        .map_err(|e| log_warning_errno!(e, "Failed to touch /run/udev/queue"))?;
    manager.queue_file_created = true;
    Ok(())
}

/// Tells everybody who waits for it that there is nothing to do, if that is the case.
fn manager_unlink_queue_file(manager: &mut Manager) -> Result {
    // Children and uevents we caused will lead to more events soon.
    if !manager.events.is_empty()
        || !manager.synthesize_change_children.is_empty()
        || !manager.synthesized_events.is_empty()
    {
        return Ok(());
    }
    match unlink("/run/udev/queue") {
        Err(Errno::ENOENT) => {}
        r => {
            r.map_err(|e| log_warning_errno!(e, "Failed to unlink /run/udev/queue"))?;
            log_debug!("No events are queued, removed /run/udev/queue.");
        }
    }
    manager.queue_file_created = false;
    Ok(())
}

fn on_post_exit(manager: &mut Manager) {
    if manager
        .events
        .values()
        .any(|e| e.state == EventState::Running)
    {
        return;
    }
    let _ = manager_unlink_queue_file(manager);
    if !manager.workers.is_empty() {
        return;
    }
    let _ = manager_serialize_events(manager);
    udev_watch_dump();
    manager.daemon.exit(0);
}

fn on_post(manager: &mut Manager) {
    if manager.exit {
        return on_post_exit(manager);
    }

    if !manager.events.is_empty() {
        let _ = manager_requeue_locked_events(manager);
        // There may be events that had to wait for another one, or for a device that was locked.
        let _ = event_queue_start(manager);
        return;
    }

    // More is coming.
    let is_pending =
        |m: &DeviceMonitor| fd_wait_for_event(m.fd(), libc::POLLIN, 0).is_ok_and(|r| r != 0);
    if manager.monitor.as_ref().is_some_and(is_pending)
        || !manager.synthesize_change_children.is_empty()
    {
        return;
    }

    let _ = manager_unlink_queue_file(manager);
    let _ = manager_reset_kill_workers_timer(manager);

    if manager.workers.is_empty()
        && let Some(cgroup) = &manager.workers_cgroup
        && cg_kill_kernel_sigkill(cgroup) == Err(Errno::EOPNOTSUPP)
    {
        let _ = cg_kill(cgroup, libc::SIGKILL, CGroupFlags::IGNORE_SELF, None, None);
    }
}

fn manager_setup_event(manager: &mut Manager) -> Result {
    let event = &mut manager.daemon.event;
    let mut setup_signal = |signo, name, priority, description, handler: fn(&mut Manager)| {
        add_signal(event, signo, Rc::new(move |m, _| handler(m)))
            .and_then(|source| {
                event.set_description(source, description);
                event.set_priority(source, priority)
            })
            .map_err(|e| log_error_errno!(e, "Failed to create {name} event source"))
    };
    setup_signal(
        libc::SIGINT,
        "SIGINT",
        EVENT_PRIORITY_SIGTERM,
        "sigint-event-source",
        manager_exit,
    )?;
    setup_signal(
        libc::SIGTERM,
        "SIGTERM",
        EVENT_PRIORITY_SIGTERM,
        "sigterm-event-source",
        manager_exit,
    )?;
    setup_signal(
        libc::SIGHUP,
        "SIGHUP",
        EVENT_PRIORITY_SIGHUP,
        "sighup-event-source",
        |m| {
            manager_reload(m, true);
        },
    )?;

    let source = event
        .add_post(Rc::new(|m, _, _| {
            on_post(m);
            Ok(())
        }))
        .map_err(|e| log_error_errno!(e, "Failed to create post event source"))?;
    event
        .set_priority(source, EVENT_PRIORITY_POST)
        .map_err(|e| log_error_errno!(e, "Failed to set priority to post event source"))?;
    event.set_description(source, "post-event-source");

    if let Err(e) = add_memory_pressure(event) {
        let is_expected =
            errno_is_not_supported(e) || errno_is_privilege(e) || e == Errno::EHOSTDOWN;
        log_full_errno!(
            if is_expected { LOG_DEBUG } else { LOG_WARNING },
            e,
            "Failed to allocate memory pressure watch, ignoring"
        );
    }
    add_sigrtmin18(event).map_err(|e| {
        log_error_errno!(e, "Failed to allocate SIGRTMIN+18 event source, ignoring")
    })?;

    manager.daemon.set_watchdog();
    Ok(())
}

/// Returns the Varlink socket.
fn manager_listen_fds(manager: &mut Manager) -> Result<Option<OwnedFd>> {
    let names = sd_listen_fds_with_names(true)
        .map_err(|e| log_error_errno!(e, "Failed to listen on fds"))?;
    let mut varlink_fd = None;
    for (fd, name) in (3..).zip(&names) {
        // SAFETY: the service manager passed it to us, and nobody else in here uses it.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let r = match name.as_str() {
            "varlink" => {
                varlink_fd = Some(fd);
                Ok(())
            }
            "systemd-udevd-kernel.socket" => manager_init_device_monitor(manager, Some(fd)),
            "inotify" => manager_init_inotify(manager, Some(fd)),
            "config-serialization" => manager_deserialize_config(manager, fd),
            "event-serialization" => manager_deserialize_events(manager, fd),
            _ => {
                log_debug!("Received unexpected fd ({name}), ignoring.");
                Err(Errno::EINVAL)
            }
        };
        if r.is_err() {
            let _ = notify_remove_fd_warn(name);
        }
    }
    Ok(varlink_fd)
}

/// If we are in a cgroup /udev that was delegated to us, the workers get one next to it, where all of them can be
/// killed at once.
fn setup_workers_cgroup(manager: &mut Manager) -> Result {
    let cgroup = match cg_pid_get_path(0) {
        Err(e) => {
            log_debug_errno!(e, "Failed to get cgroup, ignoring");
            return Ok(());
        }
        Ok(cgroup) if !cgroup.ends_with("/udev") => return Ok(()),
        Ok(cgroup) => cgroup,
    };
    log_debug!("Running in delegated subcgroup '{cgroup}'.");
    let parent = path_extract_directory(&cgroup)
        .map_err(|e| log_warning_errno!(e, "Failed to extract parent of cgroup '{cgroup}'"))?;
    let workers_cgroup = path_join(&[&parent, "workers"]);
    if let Err(e) = cg_create(&workers_cgroup) {
        log_warning_errno!(
            e,
            "Failed to create workers cgroup '{workers_cgroup}', ignoring"
        );
        return Ok(());
    }
    log_debug!("Running workers in delegated subcgroup '{workers_cgroup}'.");
    manager.workers_cgroup = Some(workers_cgroup);
    Ok(())
}

pub fn manager_main(manager: &mut Manager) -> Result {
    setup_workers_cgroup(manager)?;
    manager_setup_event(manager)?;
    let varlink_fd = manager_listen_fds(manager)?;
    manager_start_varlink_server(manager, varlink_fd)?;
    manager_start_device_monitor(manager)?;
    manager_start_inotify(manager)?;
    manager_start_worker_notify(manager)?;

    manager.last_usec = now(libc::CLOCK_MONOTONIC);

    udev_builtin_init();

    let rules = udev_rules_load(resolve_name_timing(manager), &[])
        .map_err(|e| log_error_errno!(e, "Failed to read udev rules"))?;
    if let Err(e) = udev_rules_apply_static_dev_perms(&rules) {
        log_warning_errno!(
            e,
            "Failed to apply permissions on static device nodes, ignoring"
        );
    }
    manager.rules = Some(Rc::new(rules));

    let _stopping = notify_start(NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE);

    // The events in there are processed from here on, so another udevd must not get them again.
    let _ = notify_remove_fd_warn("event-serialization");

    event_loop(manager)
        .map(drop)
        .map_err(|e| log_error_errno!(e, "Event loop failed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `src/udev/test-udev-manager.c`
    #[test]
    fn devpath_conflicts() {
        let conflict = |a, b| {
            let r = devpath_conflict(a, b);
            assert_eq!(r, devpath_conflict(b, a));
            r
        };
        assert!(!conflict(None, None));
        assert!(!conflict(None, Some("/devices/pci0000:00/0000:00:1c.4")));
        assert!(!conflict(
            Some("/devices/pci0000:00/0000:00:1c.4"),
            Some("/devices/pci0000:00/0000:00:00.0")
        ));
        assert!(!conflict(
            Some("/devices/virtual/net/veth99"),
            Some("/devices/virtual/net/veth999")
        ));

        assert!(conflict(
            Some("/devices/pci0000:00/0000:00:1c.4"),
            Some("/devices/pci0000:00/0000:00:1c.4")
        ));
        assert!(conflict(
            Some("/devices/pci0000:00/0000:00:1c.4"),
            Some("/devices/pci0000:00/0000:00:1c.4/0000:3c:00.0")
        ));
        assert!(conflict(
            Some("/devices/pci0000:00/0000:00:1c.4/0000:3c:00.0/nvme/nvme0/nvme0n1"),
            Some("/devices/pci0000:00/0000:00:1c.4/0000:3c:00.0/nvme/nvme0/nvme0n1/nvme0n1p1")
        ));
    }
}
