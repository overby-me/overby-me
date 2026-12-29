//! Creating a manager, starting it up, and reloading it.

use std::collections::BTreeMap;
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::rc::Rc;

use nix::fcntl::OFlag;
use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
use sd_basic::boot_timestamps::boot_timestamps;
use sd_basic::build_path::pin_callout_binary;
use sd_basic::config::{
    FIRST_BOOT_FULL_PRESET, STATUS_UNIT_FORMAT_DEFAULT, SYSTEMD_EXECUTOR_BINARY_PATH,
};
use sd_basic::creds_util::{get_credentials_dir, get_encrypted_credentials_dir};
use sd_basic::errno::{errno_is_not_supported, errno_is_privilege};
use sd_basic::fd_util::fd_nonblock;
use sd_basic::fdset::FdSet;
use sd_basic::fs_util::touch_file;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::inotify_util::{inotify_add_watch, inotify_init1};
use sd_basic::install::{
    InstallChange, UnitFileFlags, UnitFilePresetMode, install_changes_dump, unit_file_preset_all,
};
use sd_basic::io_util::flush_fd;
use sd_basic::log::{
    LOG_DEBUG, LOG_ERR, LOG_NOTICE, LOG_WARNING, LogTarget, log_open, log_set_prohibit_ipc,
};
use sd_basic::mkdir::mkdir_label;
use sd_basic::path_lookup::{
    LookupPaths, LookupPathsFlags, lookup_paths_init_or_warn, lookup_paths_log,
    xdg_user_runtime_dir,
};
use sd_basic::path_util::{path_extract_directory, path_join};
use sd_basic::process_util::getpid_cached;
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::sd_daemon::sd_notify;
use sd_basic::sd_path::{SdPath, sd_path_lookup};
use sd_basic::selinux_util::mac_selinux_bind;
use sd_basic::signal_util::signalfd_new;
use sd_basic::socket_address::{setsockopt_int, sockaddr_un_set_path, sockaddr_un_unlink};
use sd_basic::socket_util::{fd_increase_rxbuf, socket, socketpair};
use sd_basic::special::{
    SPECIAL_DBUS_SERVICE, SPECIAL_DBUS_SOCKET, SPECIAL_JOURNALD_SERVICE, SPECIAL_JOURNALD_SOCKET,
};
use sd_basic::terminal_util::open_terminal;
use sd_basic::time::{
    DualTimestamp, RateLimit, USEC_INFINITY, USEC_PER_MINUTE, USEC_PER_SEC, etc_localtime, now,
    time_change_fd, timespec_load,
};
use sd_basic::unit_def::{ExecDirectoryType, ServiceState, SocketState, UnitType};
use sd_basic::unit_name::{UnitNameFlags, unit_name_is_valid};
use sd_basic::user_util::{GID_INVALID, UID_INVALID};
use sd_basic::virt::detect_container;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno,
    log_full_errno_field, log_info, log_warning, log_warning_errno,
};
use sd_event::pressure::{PRESSURE_DEFAULT_WINDOW_USEC, PressureWatch};
use sd_event::{Enabled, EventLoop, Fired, SourceId};

use super::environment::{
    manager_default_environment, manager_run_environment_generators, manager_run_generators,
};
use super::events::{
    manager_dispatch_handoff_timestamp_fd, manager_dispatch_notify_fd,
    manager_dispatch_pidref_transport_fd, manager_dispatch_sigchld, manager_dispatch_signal_fd,
    manager_dispatch_time_change_fd, manager_dispatch_timezone_change,
    manager_dispatch_user_lookup_fd,
};
use super::jobs::manager_dispatch_run_queue;
use super::queues::{manager_dispatch_cleanup_queue, manager_dispatch_load_queue};
use super::settings::{
    manager_timestamp_initrd_mangle, manager_vacuum_uid_gid_refs, unit_defaults_new,
};
use super::status::{
    manager_close_ask_password, manager_close_idle_pipe, manager_set_switching_root,
};
use super::units::manager_dispatch_external_fd_to_unit;
use super::{
    EVENT_PRIORITY_HANDOFF_TIMESTAMP, EVENT_PRIORITY_NOTIFY, EVENT_PRIORITY_PIDREF,
    EVENT_PRIORITY_RUN_QUEUE, EVENT_PRIORITY_SIGCHLD, EVENT_PRIORITY_SIGNALS,
    EVENT_PRIORITY_TIME_CHANGE, EVENT_PRIORITY_TIME_ZONE, EVENT_PRIORITY_USER_LOOKUP, ListenFdsTag,
    Manager, ManagerObjective, ManagerTestRunFlags, ManagerTimestamp, ShowStatus, StatusUnitFormat,
    WATCHDOG_TYPES,
};
use crate::bpf::{bpf_restrict_fs_setup, bpf_restrict_fsaccess_setup};
use crate::cgroup::{PressureResource, manager_setup_cgroup, manager_shutdown_cgroup};
use crate::dbus::{
    BusState, bus_done, bus_done_api, bus_done_system, bus_init_api, bus_init_private,
    bus_init_system,
};
use crate::dbus_manager::bus_manager_send_reloading;
use crate::dynamic_user::dynamic_user_vacuum;
use crate::emergency_action::EmergencyAction;
use crate::execute::exec_shared_runtime_vacuum;
use crate::generator_setup::lookup_paths_flush_generator;
use crate::luo::manager_luo_restore_fd_stores;
use crate::manager_serialize::{
    manager_deserialize, manager_open_serialization, manager_serialize,
};
use crate::service::service_propagate_fd_store_mapping_upstream;
use crate::unit::{
    unit_active_state, unit_catchup, unit_coldplug, unit_free, unit_type_supported,
    unit_type_vtable,
};
use crate::varlink::{VarlinkState, manager_varlink_done, manager_varlink_init};

/// Clients that notify us must not block.
const MANAGER_SOCKET_RCVBUF_SIZE: usize = 8 * 1024 * 1024;

const SO_PASSPIDFD: i32 = 76;
const SO_PASSRIGHTS: i32 = 83;
const KDSIGACCEPT: libc::Ioctl = 0x4b4e;

const EPOLLIN: u32 = libc::EPOLLIN as u32;

fn timestamp_now(m: &mut Manager, t: ManagerTimestamp) {
    m.timestamps[t as usize] = DualTimestamp::now();
}

/// Watches the change of the clock, for a manager that is not just a test.
pub(super) fn manager_setup_time_change(m: &mut Manager) -> Result {
    if m.is_test_run() {
        return Ok(());
    }
    m.event.drop_source(&mut m.time_change_event_source);

    let fd = time_change_fd()
        .map_err(|e| log_error_errno!(e, "Failed to create time change event source"))?;
    let source = m
        .event
        .add_io_owned(
            fd,
            EPOLLIN,
            Rc::new(|m: &mut Manager, _, _| manager_dispatch_time_change_fd(m)),
        )
        .map_err(|e| log_error_errno!(e, "Failed to create time change event source"))?;
    m.time_change_event_source = Some(source);
    // Slightly earlier than the timer units.
    m.event
        .set_priority(source, EVENT_PRIORITY_TIME_CHANGE)
        .map_err(|e| log_error_errno!(e, "Failed to set priority of time change event sources"))?;
    m.event.set_description(source, "time-change");
    log_debug!("Set up TFD_TIMER_CANCEL_ON_SET timerfd.");
    Ok(())
}

/// Returns whether /etc/localtime is another one than the last time.
pub(super) fn manager_read_timezone_stat(m: &mut Manager) -> bool {
    match nix::sys::stat::lstat(etc_localtime()) {
        Err(e) => {
            log_debug_errno!(e, "Failed to stat /etc/localtime, ignoring");
            std::mem::replace(&mut m.etc_localtime_accessible, false)
        }
        Ok(st) => {
            let mtime = timespec_load(&libc::timespec {
                tv_sec: st.st_mtime,
                tv_nsec: st.st_mtime_nsec,
            });
            let changed = !m.etc_localtime_accessible || mtime != m.etc_localtime_mtime;
            m.etc_localtime_mtime = mtime;
            m.etc_localtime_accessible = true;
            changed
        }
    }
}

/// Watches for changes of the link count, which may be a removal although there
/// is another link, for renames and for writes. Symlinks are not followed. If
/// there is no such file the directory is watched for its creation.
fn watch_etc_localtime() -> Result<OwnedFd> {
    let fd = inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC)?;
    let mask = libc::IN_ATTRIB | libc::IN_MOVE_SELF | libc::IN_CLOSE_WRITE | libc::IN_DONT_FOLLOW;
    match inotify_add_watch(fd.as_fd(), etc_localtime(), mask) {
        Err(e @ Errno::ENOENT) => {
            let dir = path_extract_directory(etc_localtime()).map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to extract directory from path '{}'",
                    etc_localtime()
                )
            })?;
            log_full_errno_field!(
                LOG_DEBUG,
                e,
                "{} doesn't exist yet, watching {dir} instead.",
                etc_localtime()
            );
            inotify_add_watch(
                fd.as_fd(),
                &dir,
                libc::IN_CREATE | libc::IN_MOVED_TO | libc::IN_ONLYDIR,
            )?;
        }
        r => drop(r?),
    }
    Ok(fd)
}

/// On failure the previous watch stays in place.
pub(super) fn manager_setup_timezone_change(m: &mut Manager) -> Result {
    if m.is_test_run() {
        return Ok(());
    }
    let handler = Rc::new(|m: &mut Manager, _, fired| {
        if let Fired::Io { fd, .. } = fired {
            // SAFETY: the source that is being dispatched keeps its descriptor open.
            let _ = flush_fd(unsafe { sd_basic::fd_util::borrow_fd(fd) });
        }
        manager_dispatch_timezone_change(m)
    });
    let source = watch_etc_localtime()
        .and_then(|fd| m.event.add_io_owned(fd, EPOLLIN, handler))
        .map_err(|e| log_error_errno!(e, "Failed to create timezone change event source"))?;
    // Slightly earlier than the timer units.
    if let Err(e) = m.event.set_priority(source, EVENT_PRIORITY_TIME_ZONE) {
        m.event.remove(source);
        return Err(log_error_errno!(
            e,
            "Failed to set priority of timezone change event sources"
        ));
    }
    m.event.drop_source(&mut m.timezone_change_event_source);
    m.timezone_change_event_source = Some(source);
    Ok(())
}

/// Has the kernel send SIGINT on Ctrl-Alt-Del, and SIGWINCH on a console
/// keyboard request.
fn manager_enable_special_signals(m: &Manager) {
    if !m.is_system() || m.is_test_run() {
        return;
    }
    // Containers refuse this.
    match nix::sys::reboot::set_cad_enabled(false) {
        Ok(()) | Err(Errno::EPERM | Errno::EINVAL) => {}
        Err(e) => drop(log_warning_errno!(
            e,
            "Failed to enable ctrl-alt-del handling, ignoring"
        )),
    }

    match open_terminal(
        "/dev/tty0",
        OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC,
    ) {
        Err(e) => {
            // There are systems without virtual consoles.
            let level = if e == Errno::ENOENT {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_full_errno!(level, e, "Failed to open /dev/tty0, ignoring");
        }
        Ok(fd) => {
            // SAFETY: the argument is a plain integer.
            let r = unsafe { libc::ioctl(fd.as_raw_fd(), KDSIGACCEPT, libc::SIGWINCH) };
            if let Err(e) = Errno::result(r) {
                log_warning_errno!(e, "Failed to enable kbrequest handling, ignoring");
            }
        }
    }
}

fn manager_setup_signals(m: &mut Manager) -> Result {
    let flags = SaFlags::SA_NOCLDSTOP | SaFlags::SA_RESTART;
    let action = SigAction::new(SigHandler::SigDfl, flags, SigSet::empty());
    // SAFETY: there is no handler that could do anything wrong.
    unsafe { sigaction(Signal::SIGCHLD, &action) }?;

    // What each one does is in events.rs.
    let mut signals = vec![
        libc::SIGCHLD,
        libc::SIGTERM,
        libc::SIGHUP,
        libc::SIGUSR1,
        libc::SIGUSR2,
        libc::SIGINT,
        libc::SIGWINCH,
        libc::SIGPWR,
    ];
    signals.extend(
        (0..=7)
            .chain(13..=18)
            .chain(20..=29)
            .map(|n| libc::SIGRTMIN() + n),
    );
    let mask = sd_basic::signal_util::sigset_new(&signals)?;
    sd_basic::signal_util::sigprocmask(libc::SIG_SETMASK, Some(&mask))?;

    let fd = signalfd_new(&signals, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC)?;
    let raw = fd.as_raw_fd();
    m.signal_fd = Some(fd);
    let source = m.event.add_io(
        raw,
        EPOLLIN,
        Rc::new(|m: &mut Manager, _, fired| manager_dispatch_signal_fd(m, fired)),
    )?;
    m.signal_event_source = Some(source);
    m.event.set_description(source, "manager-signal");
    // After notifications, which can only be assigned to a unit as long as their
    // sender is there, and before a cgroup being empty is noticed, so that exit
    // statuses are known by then.
    m.event.set_priority(source, EVENT_PRIORITY_SIGNALS)?;

    // Level 2 is the set of signals of v256, including SIGRTMIN+18.
    let _ = sd_notify(false, "X_SYSTEMD_SIGNALS_LEVEL=2");
    manager_enable_special_signals(m);
    Ok(())
}

fn manager_setup_prefix(m: &mut Manager) -> Result {
    use ExecDirectoryType as T;

    for t in T::ALL {
        let (path, suffix) = match (t, m.is_system()) {
            (T::Runtime, true) => (SdPath::SystemRuntime, None),
            (T::State, true) => (SdPath::SystemStatePrivate, None),
            (T::Cache, true) => (SdPath::SystemStateCache, None),
            (T::Logs, true) => (SdPath::SystemStateLogs, None),
            (T::Configuration, true) => (SdPath::SystemConfiguration, None),
            (T::Runtime, false) => (SdPath::UserRuntime, None),
            (T::State, false) => (SdPath::UserStatePrivate, None),
            (T::Cache, false) => (SdPath::UserStateCache, None),
            (T::Logs, false) => (SdPath::UserStatePrivate, Some("log")),
            (T::Configuration, false) => (SdPath::UserConfiguration, None),
        };
        let prefix = sd_path_lookup(path, suffix)
            .map_err(|e| log_warning_errno!(e, "Failed to lookup {t} path"))?;
        m.prefix[*t as usize] = Some(prefix);
    }
    Ok(())
}

fn add_deferred(
    m: &mut Manager,
    priority: i64,
    description: &'static str,
    handler: fn(&mut Manager) -> Result,
) -> Result<SourceId> {
    let source = m
        .event
        .add_defer(Rc::new(move |m: &mut Manager, _, _| handler(m)))?;
    m.event.set_priority(source, priority)?;
    m.event.set_enabled(source, Enabled::Off)?;
    m.event.set_description(source, description);
    Ok(source)
}

/// Replaces a watch that is there already. Failures are logged and ignored.
pub fn manager_setup_pressure_event_source(m: &mut Manager, t: PressureResource) -> Result {
    m.event
        .drop_source(&mut m.pressure_event_source[t as usize]);

    let mut watch = match PressureWatch::new(t.as_str()) {
        Ok(watch) => watch,
        Err(e) => {
            let expected =
                errno_is_not_supported(e) || errno_is_privilege(e) || e == Errno::EHOSTDOWN;
            let level = if expected { LOG_DEBUG } else { LOG_NOTICE };
            log_full_errno!(
                level,
                e,
                "Failed to establish {t} pressure event source, ignoring"
            );
            return Ok(());
        }
    };
    let threshold = m.defaults.pressure[t as usize].threshold_usec;
    if threshold != USEC_INFINITY
        && let Err(e) = watch.set_period(threshold, PRESSURE_DEFAULT_WINDOW_USEC)
    {
        log_warning_errno!(e, "Failed to adjust {t} pressure threshold, ignoring");
    }
    match m.event.add_pressure(watch, None) {
        Ok(source) => m.pressure_event_source[t as usize] = Some(source),
        Err(e) => drop(log_full_errno!(
            LOG_NOTICE,
            e,
            "Failed to establish {t} pressure event source, ignoring"
        )),
    }
    Ok(())
}

fn manager_find_credentials_dirs(m: &mut Manager) {
    let found = |r: Result<String>, what: &str| match r {
        Ok(dir) => Some(dir),
        Err(Errno::ENXIO) => None,
        Err(e) => {
            log_debug_errno!(e, "Failed to determine {what} directory, ignoring");
            None
        }
    };
    m.received_credentials_directory = found(get_credentials_dir(), "credentials");
    m.received_encrypted_credentials_directory =
        found(get_encrypted_credentials_dir(), "encrypted credentials");
}

/// The executor has to fit this very manager, even after an upgrade.
fn pin_executor_binary() -> Result<OwnedFd> {
    let (path, fd) = pin_callout_binary(SYSTEMD_EXECUTOR_BINARY_PATH).map_err(|e| {
        log_debug_errno!(
            e,
            "Failed to pin executor binary {SYSTEMD_EXECUTOR_BINARY_PATH}"
        )
    })?;
    log_debug!("Using systemd-executor binary {path}.");
    Ok(fd)
}

fn manager_alloc(scope: RuntimeScope, flags: ManagerTestRunFlags) -> Result<Box<Manager>> {
    Ok(Box::new(Manager {
        unit_arena: Default::default(),
        job_arena: Default::default(),
        units: Default::default(),
        units_by_invocation_id: Default::default(),
        jobs: Default::default(),
        units_by_type: Default::default(),
        load_queue: Default::default(),
        run_queue: Default::default(),
        dbus_unit_queue: Default::default(),
        dbus_job_queue: Default::default(),
        cleanup_queue: Default::default(),
        gc_unit_queue: Default::default(),
        gc_job_queue: Default::default(),
        cgroup_realize_queue: Default::default(),
        cgroup_empty_queue: Default::default(),
        cgroup_oom_queue: Default::default(),
        target_deps_queue: Default::default(),
        stop_when_unneeded_queue: Default::default(),
        start_when_upheld_queue: Default::default(),
        stop_when_bound_queue: Default::default(),
        release_resources_queue: Default::default(),
        stop_notify_queue: Default::default(),
        event: EventLoop::new()?,
        watch_pids: Default::default(),
        startup_units: Default::default(),
        failed_units: Default::default(),
        last_transaction_id: 0,
        transactions_with_cycle: Default::default(),
        run_queue_event_source: None,
        notify_socket: None,
        notify_fd: None,
        notify_event_source: None,
        signal_fd: None,
        signal_event_source: None,
        sigchld_event_source: None,
        time_change_event_source: None,
        timezone_change_event_source: None,
        jobs_in_progress_event_source: None,
        user_lookup_fds: None,
        user_lookup_event_source: None,
        handoff_timestamp_fds: None,
        handoff_timestamp_event_source: None,
        pidref_transport_fds: None,
        pidref_event_source: None,
        runtime_scope: scope,
        lookup_paths: LookupPaths::default(),
        unit_id_map: None,
        unit_name_map: None,
        unit_path_cache: None,
        unit_cache_timestamp_hash: 0,
        unit_file_state_outdated: false,
        transient_environment: Vec::new(),
        client_environment: Vec::new(),
        watchdog: [0; WATCHDOG_TYPES],
        watchdog_overridden: [USEC_INFINITY; WATCHDOG_TYPES],
        watchdog_pretimeout_governor: None,
        watchdog_pretimeout_governor_overridden: None,
        timestamps: [DualTimestamp::NULL; ManagerTimestamp::COUNT],
        device_monitor: None,
        devices_by_sysfs: Default::default(),
        mount_monitor: None,
        mount_event_source: None,
        proc_swaps: None,
        swap_event_source: None,
        swaps_by_devnode: Default::default(),
        bus: BusState::default(),
        watch_bus: Default::default(),
        // 0 stands for no job.
        current_job_id: 1,
        dev_autofs_fd: None,
        cgroup_unit: Default::default(),
        cgroup_root: String::new(),
        cgroup_supported: sd_basic::cgroup_util::CGroupMask::empty(),
        cgroup_inotify_fd: None,
        cgroup_inotify_event_source: None,
        cgroup_control_inotify_wd_unit: Default::default(),
        cgroup_memory_inotify_wd_unit: Default::default(),
        cgroup_empty_event_source: None,
        cgroup_oom_event_source: None,
        pin_cgroupfs_fd: None,
        nfnl: None,
        gc_marker: 0,
        etc_localtime_mtime: 0,
        etc_localtime_accessible: false,
        objective: ManagerObjective::Ok,
        started: false,
        previous_objective: None,
        dispatching_load_queue: false,
        may_dispatch_stop_notify_queue: Some(false),
        send_reloading_done: false,
        ready_sent: false,
        status_ready: false,
        taint_logged: false,
        sysctl_pid_max_changed: false,
        test_run_flags: flags,
        return_value: 0,
        show_status: ShowStatus::No,
        show_status_overridden: None,
        status_unit_format: StatusUnitFormat::from_string(STATUS_UNIT_FORMAT_DEFAULT)
            .unwrap_or(StatusUnitFormat::Description),
        confirm_spawn: None,
        no_console_output: false,
        service_watchdogs: false,
        defaults: unit_defaults_new(scope),
        original_log_level: -1,
        original_log_target: LogTarget::Auto,
        log_level_overridden: false,
        log_target_overridden: false,
        n_reloading: 0,
        n_installed_jobs: 0,
        n_failed_jobs: 0,
        n_running_jobs: 0,
        n_on_console: 0,
        jobs_in_progress_iteration: 0,
        have_ask_password: None,
        ask_password_event_source: None,
        idle_pipe: [const { None }; 4],
        idle_pipe_event_source: None,
        switch_root: None,
        switch_root_init: None,
        switching_root: false,
        units_needing_mounts_for: Default::default(),
        dynamic_users: Default::default(),
        dynamic_users_unclaimed: Vec::new(),
        uid_refs: Default::default(),
        gid_refs: Default::default(),
        exec_shared_runtime_by_id: Default::default(),
        exec_shared_runtime_unclaimed: Vec::new(),
        ctrl_alt_del_ratelimit: RateLimit::new(2 * USEC_PER_SEC, 7),
        cad_burst_action: EmergencyAction::None,
        first_boot: None,
        prefix: Default::default(),
        received_credentials_directory: None,
        received_encrypted_credentials_directory: None,
        sigchldgen: 0,
        notifygen: 0,
        varlink: VarlinkState::default(),
        bpf: Default::default(),
        reload_reexec_ratelimit: RateLimit::default(),
        dump_ratelimit: RateLimit::new(10 * USEC_PER_MINUTE, 10),
        event_loop_ratelimit: RateLimit::default(),
        pressure_event_source: [None; PressureResource::COUNT],
        executor_fd: None,
        soft_reboots_count: 0,
        kexec_count: 0,
        reload_count: 0,
        fd_store_upstream_next_index: 0,
        saved_ambient_set: 0,
    }))
}

fn manager_init(m: &mut Manager) -> Result {
    if m.is_system() && !detect_container().is_ok_and(|v| v.is_container()) {
        let userspace = m.timestamps[ManagerTimestamp::Userspace as usize];
        if let Ok((firmware, loader)) = boot_timestamps(Some(userspace)) {
            m.timestamps[ManagerTimestamp::Firmware as usize] = firmware;
            m.timestamps[ManagerTimestamp::Loader as usize] = loader;
        }
    }
    manager_default_environment(m);
    manager_setup_prefix(m)?;
    manager_find_credentials_dirs(m);

    let source = add_deferred(
        m,
        EVENT_PRIORITY_RUN_QUEUE,
        "manager-run-queue",
        manager_dispatch_run_queue,
    )?;
    m.run_queue_event_source = Some(source);

    if !m.test_run_flags.contains(ManagerTestRunFlags::MINIMAL) {
        manager_setup_signals(m)?;
        manager_setup_cgroup(m)?;
        manager_setup_time_change(m)?;
        manager_read_timezone_stat(m);
        let _ = manager_setup_timezone_change(m);
        let source = add_deferred(
            m,
            EVENT_PRIORITY_SIGCHLD,
            "manager-sigchld",
            manager_dispatch_sigchld,
        )?;
        m.sigchld_event_source = Some(source);
        for t in PressureResource::ALL {
            manager_setup_pressure_event_source(m, *t)?;
        }
        let _ = bpf_restrict_fs_setup(m);
    }

    if m.test_run_flags.is_empty() {
        let units_path = if m.is_system() {
            "/run/systemd/units".to_owned()
        } else {
            xdg_user_runtime_dir(Some("/systemd/units"))?
        };
        mkdir_label_idempotent(&units_path)?;
    }
    if !m
        .test_run_flags
        .contains(ManagerTestRunFlags::DONT_OPEN_EXECUTOR)
    {
        m.executor_fd = Some(pin_executor_binary()?);
    }
    // The notification socket is not set up yet, since it may be deserialized.
    Ok(())
}

fn mkdir_label_idempotent(path: &str) -> Result {
    match mkdir_label(path, 0o755) {
        Err(Errno::EEXIST) => Ok(()),
        r => r,
    }
}

pub fn manager_new(scope: RuntimeScope, flags: ManagerTestRunFlags) -> Result<Box<Manager>> {
    let mut m = manager_alloc(scope, flags)?;
    match manager_init(&mut m) {
        Ok(()) => Ok(m),
        Err(e) => {
            manager_free(m);
            Err(e)
        }
    }
}

fn add_io_source(
    m: &mut Manager,
    fd: i32,
    priority: i64,
    description: &'static str,
    what: &str,
    handler: sd_event::Handler<Manager>,
) -> Result<SourceId> {
    let source = m
        .event
        .add_io(fd, EPOLLIN, handler)
        .map_err(|e| log_error_errno!(e, "Failed to allocate {what} event source"))?;
    if let Err(e) = m.event.set_priority(source, priority) {
        m.event.remove(source);
        return Err(log_error_errno!(
            e,
            "Failed to set priority of {what} event source"
        ));
    }
    m.event.set_description(source, description);
    Ok(source)
}

fn open_notify_socket(path: &str) -> Result<OwnedFd> {
    let fd = socket(
        libc::AF_UNIX,
        libc::SOCK_DGRAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
        0,
    )
    .map_err(|e| log_error_errno!(e, "Failed to allocate notification socket"))?;
    let _ = fd_increase_rxbuf(fd.as_fd(), MANAGER_SOCKET_RCVBUF_SIZE);

    let sa = sockaddr_un_set_path(path).map_err(|e| {
        log_full_errno_field!(
            LOG_ERR,
            e,
            "Notify socket '{path}' not valid for AF_UNIX socket address, refusing."
        )
    })?;
    let _ = sockaddr_un_unlink(&sa);
    mac_selinux_bind(fd.as_fd(), &sa)
        .map_err(|e| log_error_errno!(e, "Failed to bind notify fd to '{path}'"))?;

    setsockopt_int(fd.as_fd(), libc::SOL_SOCKET, libc::SO_PASSCRED, 1)
        .map_err(|e| log_error_errno!(e, "Failed to enable SO_PASSCRED for notify socket"))?;
    match setsockopt_int(fd.as_fd(), libc::SOL_SOCKET, SO_PASSPIDFD, 1) {
        Ok(()) | Err(Errno::ENOPROTOOPT) => {}
        Err(e) => drop(log_warning_errno!(
            e,
            "Failed to enable SO_PASSPIDFD for notify socket, ignoring"
        )),
    }
    Ok(fd)
}

/// This and the following ones only create what was not deserialized.
fn manager_setup_notify(m: &mut Manager) -> Result {
    if m.is_test_run() {
        return Ok(());
    }
    let fd = match &m.notify_fd {
        Some(fd) => fd.as_raw_fd(),
        None => {
            m.event.drop_source(&mut m.notify_event_source);
            let runtime = m.prefix[ExecDirectoryType::Runtime as usize]
                .as_deref()
                .unwrap_or("/run");
            let path = path_join(&[runtime, "systemd/notify"]);
            let fd = open_notify_socket(&path)?;
            log_debug!("Using notification socket {path}");
            m.notify_socket = Some(path);
            m.notify_fd.insert(fd).as_raw_fd()
        }
    };
    if m.notify_event_source.is_none() {
        // Before SIGCHLD, as long as the sender can be assigned to a service.
        let handler = Rc::new(|m: &mut Manager, _, fired| manager_dispatch_notify_fd(m, fired));
        let source = add_io_source(
            m,
            fd,
            EVENT_PRIORITY_NOTIFY,
            "manager-notify",
            "notify",
            handler,
        )?;
        m.notify_event_source = Some(source);
    }
    Ok(())
}

/// A pair of datagram sockets, the first one being ours. The buffer is large
/// so that our children never block.
fn socket_pair_from_children(what: &str, passcred: bool, nonblock: bool) -> Result<[OwnedFd; 2]> {
    let (ours, theirs) = socketpair(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0)
        .map_err(|e| log_error_errno!(e, "Failed to allocate {what} socket"))?;
    let _ = fd_increase_rxbuf(ours.as_fd(), MANAGER_SOCKET_RCVBUF_SIZE);
    if passcred {
        setsockopt_int(ours.as_fd(), libc::SOL_SOCKET, libc::SO_PASSCRED, 1)
            .map_err(|e| log_error_errno!(e, "Failed to enable SO_PASSCRED on {what} socket"))?;
    }
    if nonblock {
        fd_nonblock(ours.as_fd(), true)
            .map_err(|e| log_error_errno!(e, "Failed to make {what} socket O_NONBLOCK"))?;
    }
    Ok([ours, theirs])
}

fn turn_off_passrights(fd: &OwnedFd, what: &str) {
    if let Err(e) = setsockopt_int(fd.as_fd(), libc::SOL_SOCKET, SO_PASSRIGHTS, 0)
        && !errno_is_not_supported(e)
    {
        log_warning_errno!(
            e,
            "Failed to turn off SO_PASSRIGHTS on {what} socket, ignoring"
        );
    }
}

/// See [`manager_dispatch_user_lookup_fd`]. Unlike with $NOTIFY_SOCKET, what
/// comes from here can be trusted: only we and our children before they execute
/// something have it.
fn manager_setup_user_lookup_fd(m: &mut Manager) -> Result {
    if m.user_lookup_fds.is_none() {
        m.event.drop_source(&mut m.user_lookup_event_source);
        let fds = socket_pair_from_children("user lookup", false, false)?;
        turn_off_passrights(&fds[0], "user lookup");
        m.user_lookup_fds = Some(fds);
    }
    if let (None, Some([fd, _])) = (m.user_lookup_event_source, &m.user_lookup_fds) {
        // Even before notifications, so that the IDs are known first.
        let fd = fd.as_raw_fd();
        let handler = Rc::new(|m: &mut Manager, _, _| manager_dispatch_user_lookup_fd(m));
        let source = add_io_source(
            m,
            fd,
            EVENT_PRIORITY_USER_LOOKUP,
            "user-lookup",
            "user lookup",
            handler,
        )?;
        m.user_lookup_event_source = Some(source);
    }
    Ok(())
}

fn manager_setup_handoff_timestamp_fd(m: &mut Manager) -> Result {
    if m.handoff_timestamp_fds.is_none() {
        m.event.drop_source(&mut m.handoff_timestamp_event_source);
        let fds = socket_pair_from_children("handoff timestamp", true, true)?;
        turn_off_passrights(&fds[0], "handoff timestamp");
        m.handoff_timestamp_fds = Some(fds);
    }
    if let (None, Some([fd, _])) = (m.handoff_timestamp_event_source, &m.handoff_timestamp_fds) {
        let fd = fd.as_raw_fd();
        let handler = Rc::new(|m: &mut Manager, _, _| manager_dispatch_handoff_timestamp_fd(m));
        let priority = EVENT_PRIORITY_HANDOFF_TIMESTAMP;
        let source = add_io_source(
            m,
            fd,
            priority,
            "handoff-timestamp",
            "handoff timestamp",
            handler,
        )?;
        m.handoff_timestamp_event_source = Some(source);
    }
    Ok(())
}

fn manager_setup_pidref_transport_fd(m: &mut Manager) -> Result {
    if m.pidref_transport_fds.is_none() {
        m.event.drop_source(&mut m.pidref_event_source);
        let fds = socket_pair_from_children("pidref", true, true)?;
        match setsockopt_int(fds[0].as_fd(), libc::SOL_SOCKET, SO_PASSPIDFD, 1) {
            Ok(()) => {}
            Err(e) if errno_is_not_supported(e) => {
                log_full_errno_field!(
                    LOG_DEBUG,
                    e,
                    "SO_PASSPIDFD is not supported for pidref socket, ignoring."
                );
            }
            Err(e) => drop(log_warning_errno!(
                e,
                "Failed to enable SO_PASSPIDFD for pidref socket, ignoring"
            )),
        }
        m.pidref_transport_fds = Some(fds);
    }
    if let (None, Some([fd, _])) = (m.pidref_event_source, &m.pidref_transport_fds) {
        let fd = fd.as_raw_fd();
        let handler = Rc::new(|m: &mut Manager, _, _| manager_dispatch_pidref_transport_fd(m));
        let source = add_io_source(m, fd, EVENT_PRIORITY_PIDREF, "pidref", "pidref", handler)?;
        m.pidref_event_source = Some(source);
    }
    Ok(())
}

/// Discards the graph of dependencies in one go. Freeing each unit would remove
/// every edge from both ends, which takes long with thousands of mounts.
fn manager_clear_unit_dependencies(m: &mut Manager) {
    for u in m.all_units() {
        m[u].dependencies.clear();
        m[u].dependency_generation += 1;
    }
}

fn manager_clear_jobs_and_units(m: &mut Manager) {
    manager_clear_unit_dependencies(m);
    while let Some(u) = m.units.values().next().copied() {
        unit_free(m, u);
    }
    manager_dispatch_cleanup_queue(m);

    let unit_queues = [
        &m.load_queue,
        &m.dbus_unit_queue,
        &m.cleanup_queue,
        &m.gc_unit_queue,
        &m.cgroup_realize_queue,
        &m.cgroup_empty_queue,
        &m.cgroup_oom_queue,
        &m.target_deps_queue,
        &m.stop_when_unneeded_queue,
        &m.start_when_upheld_queue,
        &m.stop_when_bound_queue,
        &m.release_resources_queue,
        &m.stop_notify_queue,
    ];
    assert!(
        unit_queues.into_iter().all(|q| q.is_empty()),
        "a freed unit is still queued"
    );
    assert!(
        m.run_queue.is_empty() && m.dbus_job_queue.is_empty() && m.gc_job_queue.is_empty(),
        "a freed job is still queued"
    );
    assert!(
        m.jobs.is_empty() && m.units.is_empty() && m.units_by_invocation_id.is_empty(),
        "a freed job or unit can still be found"
    );

    m.n_on_console = 0;
    m.n_running_jobs = 0;
    m.n_installed_jobs = 0;
    m.n_failed_jobs = 0;
    m.transactions_with_cycle.clear();
}

pub fn manager_free(mut m: Box<Manager>) {
    use ManagerObjective as O;

    let m = &mut *m;
    manager_clear_jobs_and_units(m);
    for t in UnitType::ALL {
        if let Some(shutdown) = unit_type_vtable(*t).shutdown {
            shutdown(m);
        }
    }

    // Unless we go down for good somebody will take over the cgroups.
    let delete = matches!(
        m.objective,
        O::Exit | O::Reboot | O::Poweroff | O::Halt | O::Kexec
    );
    manager_shutdown_cgroup(m, delete);
    lookup_paths_flush_generator(&m.lookup_paths);

    bus_done(m);
    manager_varlink_done(m);
    exec_shared_runtime_vacuum(m);
    dynamic_user_vacuum(m, false);
    manager_close_ask_password(m);
    manager_close_idle_pipe(m);
    debug_assert!(
        m.units_needing_mounts_for.iter().all(|map| map.is_empty()),
        "a freed unit still needs mounts"
    );
}

fn for_supported_types(m: &mut Manager, f: impl Fn(&mut Manager, UnitType)) {
    if m.test_run_flags.contains(ManagerTestRunFlags::MINIMAL) {
        return;
    }
    for t in UnitType::ALL {
        if unit_type_supported(*t) {
            f(m, *t);
        } else {
            log_debug!("Unit type .{t} is not supported on this system.");
        }
    }
}

fn manager_enumerate_perpetual(m: &mut Manager) {
    for_supported_types(m, |m, t| {
        if let Some(enumerate_perpetual) = unit_type_vtable(t).enumerate_perpetual {
            enumerate_perpetual(m);
        }
    });
}

fn manager_enumerate(m: &mut Manager) {
    for_supported_types(m, |m, t| {
        if let Some(enumerate) = unit_type_vtable(t).enumerate {
            enumerate(m);
        }
    });
    if !m.test_run_flags.contains(ManagerTestRunFlags::MINIMAL) {
        manager_dispatch_load_queue(m);
    }
}

/// Puts the units back into their deserialized state.
fn manager_coldplug(m: &mut Manager) {
    log_debug!(
        "Invoking unit coldplug() handlers{}",
        glyph(Glyph::Ellipsis)
    );
    for u in m.all_units() {
        if let Err(e) = unit_coldplug(m, u) {
            log_warning_errno!(e, "We couldn't coldplug {}, proceeding anyway", m[u].id);
        }
    }
}

/// Deals with what happened while we were reloading or reexecuting.
fn manager_catchup(m: &mut Manager) {
    log_debug!("Invoking unit catchup() handlers{}", glyph(Glyph::Ellipsis));
    for u in m.all_units() {
        unit_catchup(m, u);
    }
}

/// Puts descriptors that the supervisor keeps for us, tagged with a unit, back
/// into the stores of the services. Consumes all descriptors.
fn manager_distribute_listen_fds_named(
    m: &mut Manager,
    named_listen_fds: BTreeMap<i32, ListenFdsTag>,
) {
    for (fd, tag) in named_listen_fds {
        // SAFETY: the caller hands over the ownership of these descriptors.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        if !m.is_test_run() && unit_name_is_valid(&tag.unit_id, UnitNameFlags::ANY) {
            let _ = manager_dispatch_external_fd_to_unit(
                m,
                &tag.unit_id,
                &tag.fdname,
                tag.index,
                fd,
                "LISTEN_FDS",
            );
        }
    }
}

/// Hands descriptors we were started with to units that want them, which makes
/// socket activation of whole containers work.
fn manager_distribute_fds(m: &mut Manager, fds: &mut FdSet) {
    for u in m.all_units() {
        if fds.is_empty() {
            break;
        }
        if let Some(distribute_fds) = crate::unit::unit_vtable(m, u).distribute_fds {
            distribute_fds(m, u, fds);
        }
    }
}

/// Whether the message bus is there to offer our API on, both its socket and
/// its service. Looks at the state from before a reload if `deserialized`.
pub(super) fn manager_dbus_is_running(m: &Manager, deserialized: bool) -> bool {
    use ServiceState as S;

    if m.is_test_run() {
        return false;
    }
    let Some(u) = m.unit(SPECIAL_DBUS_SOCKET) else {
        return false;
    };
    let s = m[u].socket();
    if (if deserialized {
        s.deserialized_state
    } else {
        s.state
    }) != SocketState::Running
    {
        return false;
    }
    let Some(u) = m.unit(SPECIAL_DBUS_SERVICE) else {
        return false;
    };
    let s = m[u].service();
    matches!(
        if deserialized {
            s.deserialized_state
        } else {
            s.state
        },
        S::Running
            | S::RunningRevalidating
            | S::RefreshExtensions
            | S::RefreshCredentials
            | S::Reload
            | S::ReloadSignal
            | S::ReloadNotify
            | S::ReloadPost
            | S::Mounting
    )
}

fn manager_setup_bus(m: &mut Manager) {
    if m.is_test_run() {
        return;
    }
    let _ = bus_init_private(m);
    if m.is_user() {
        let _ = bus_init_system(m);
    }
    if manager_dbus_is_running(m, m.is_reloading()) {
        let _ = bus_init_api(m);
        if m.is_system() {
            let _ = bus_init_system(m);
        }
    }
}

fn manager_preset_all(m: &Manager) {
    if m.first_boot != Some(true) || !m.is_system() || m.is_test_run() {
        return;
    }
    log_info!("Applying preset policy.");
    let mut changes: Vec<InstallChange> = Vec::new();
    let r = unit_file_preset_all(
        RuntimeScope::System,
        UnitFileFlags::empty(),
        None,
        if FIRST_BOOT_FULL_PRESET {
            UnitFilePresetMode::Full
        } else {
            UnitFilePresetMode::EnableOnly
        },
        &mut changes,
    );
    if install_changes_dump(r.map(drop), "preset all", &changes, false).is_ok() {
        log_info!("Populated /etc with preset unit settings.");
    }
}

fn manager_ready(m: &mut Manager) {
    m.objective = ManagerObjective::Ok;
    m.started = true;

    manager_recheck_journal(m);
    manager_recheck_dbus(m);
    manager_catchup(m);

    // Says when units were loaded the last time.
    if m.is_system() {
        let stamp = match m.timestamps[ManagerTimestamp::UnitsLoad as usize].realtime {
            0 => now(libc::CLOCK_REALTIME),
            realtime => realtime,
        };
        let _ = touch_file(
            "/run/systemd/systemd-units-load",
            false,
            stamp,
            UID_INVALID,
            GID_INVALID,
            0o444,
        );
    }
}

/// Has to be paired with [`manager_reloading_stop`], also on failure. Nests.
pub fn manager_reloading_start(m: &mut Manager) {
    m.n_reloading += 1;
    timestamp_now(m, ManagerTimestamp::UnitsLoad);
}

/// # Panics
///
/// If nothing is being reloaded, like upstream.
pub fn manager_reloading_stop(m: &mut Manager) {
    assert!(m.n_reloading > 0, "not reloading");
    m.n_reloading -= 1;
}

fn manager_make_runtime_dir(m: &Manager) -> Result {
    let runtime = m.prefix[ExecDirectoryType::Runtime as usize]
        .as_deref()
        .unwrap_or("/run");
    let d = path_join(&[runtime, "systemd"]);
    mkdir_label_idempotent(&d).map_err(|e| log_error_errno!(e, "Failed to create directory '{d}/'"))
}

/// Releases what nothing refers to anymore after deserializing.
fn manager_vacuum(m: &mut Manager) {
    dynamic_user_vacuum(m, true);
    manager_vacuum_uid_gid_refs(m);
    exec_shared_runtime_vacuum(m);
}

/// The part of the startup during which we count as reloading if there is a
/// serialization.
fn manager_startup_units(
    m: &mut Manager,
    serialization: Option<File>,
    fds: &mut FdSet,
    named_listen_fds: BTreeMap<i32, ListenFdsTag>,
) -> Result {
    timestamp_now(
        m,
        manager_timestamp_initrd_mangle(ManagerTimestamp::UnitsLoadStart),
    );
    manager_enumerate_perpetual(m);
    manager_enumerate(m);
    timestamp_now(
        m,
        manager_timestamp_initrd_mangle(ManagerTimestamp::UnitsLoadFinish),
    );

    let deserializing = serialization.is_some();
    if let Some(mut f) = serialization {
        manager_deserialize(m, &mut f, fds)
            .map_err(|e| log_error_errno!(e, "Deserialization failed"))?;
    }

    match m.previous_objective {
        None => {}
        Some(
            o @ (ManagerObjective::Reexecute
            | ManagerObjective::SoftReboot
            | ManagerObjective::SwitchRoot),
        ) => log_debug!("Launching as effect of a '{o}' operation."),
        Some(o) => log_warning!("Got unexpected previous objective '{o}', ignoring."),
    }
    // Units have to see the new value.
    if m.previous_objective == Some(ManagerObjective::SoftReboot) {
        m.soft_reboots_count += 1;
    }

    // Only on boot. The kernel may have kept descriptors for us across a kexec.
    if m.previous_objective.is_none() {
        let _ = manager_luo_restore_fd_stores(m);
    }
    manager_distribute_listen_fds_named(m, named_listen_fds);
    manager_distribute_fds(m, fds);

    manager_setup_notify(m)?;
    manager_setup_user_lookup_fd(m)?;
    manager_setup_handoff_timestamp_fd(m)?;
    manager_setup_pidref_transport_fd(m)?;

    manager_setup_bus(m);
    if let Err(e) = manager_varlink_init(m) {
        log_warning_errno!(e, "Failed to set up Varlink, ignoring");
    }

    manager_coldplug(m);
    manager_vacuum(m);

    // The supervisor's view of our stores has to match the restored indices.
    let _ = service_propagate_fd_store_mapping_upstream(m);

    if deserializing {
        // Announced after the messages about new units and jobs.
        m.send_reloading_done = true;
    }
    Ok(())
}

/// Descriptors that nobody claims are closed.
pub fn manager_startup(
    m: &mut Manager,
    serialization: Option<File>,
    fds: Option<FdSet>,
    named_listen_fds: BTreeMap<i32, ListenFdsTag>,
    root: Option<&str>,
) -> Result {
    let mut fds = fds.unwrap_or_default();
    manager_make_runtime_dir(m)?;

    // A test runs the generators, but leaves the real directories alone.
    let flags = if m.is_test_run() {
        LookupPathsFlags::TEMPORARY_GENERATED
    } else {
        LookupPathsFlags::empty()
    };
    m.lookup_paths = lookup_paths_init_or_warn(m.runtime_scope, flags, root)?;

    timestamp_now(
        m,
        manager_timestamp_initrd_mangle(ManagerTimestamp::GeneratorsStart),
    );
    let r = manager_run_environment_generators(m).and_then(|()| manager_run_generators(m));
    timestamp_now(
        m,
        manager_timestamp_initrd_mangle(ManagerTimestamp::GeneratorsFinish),
    );
    r?;

    manager_preset_all(m);
    lookup_paths_log(&m.lookup_paths);

    let reloading = serialization.is_some();
    if reloading {
        manager_reloading_start(m);
    } else if let Some(transient) = &m.lookup_paths.transient {
        // Left over by a previous run.
        let _ = rm_rf(transient, RemoveFlags::empty());
    }
    let r = manager_startup_units(m, serialization, &mut fds, named_listen_fds);
    if reloading {
        manager_reloading_stop(m);
    }
    r?;

    // Has to know the links that were deserialized, and whether we just switched
    // root, since files from the initrd are not trusted from then on.
    bpf_restrict_fsaccess_setup(m)?;

    manager_ready(m);
    manager_set_switching_root(m, false);
    Ok(())
}

pub fn manager_reload(m: &mut Manager) -> Result {
    let mut f = manager_open_serialization(m)
        .map_err(|e| log_error_errno!(e, "Failed to create serialization file"))?;
    let mut fds = FdSet::new();

    manager_reloading_start(m);
    let r = manager_serialize(m, &mut f, &mut fds, false).and_then(|()| {
        sd_basic::serialize::finish_serialization_fd(f.as_fd())
            .map_err(|e| log_error_errno!(e, "Failed to finish serialization"))
    });
    if let Err(e) = r {
        manager_reloading_stop(m);
        return Err(e);
    }

    // From here on there is no way back. The counter goes first, for clients
    // that read it when they get the signal.
    m.reload_count = m.reload_count.saturating_add(1);
    bus_manager_send_reloading(m, true);

    // Forget everything. What is still needed is in the serialization.
    manager_clear_jobs_and_units(m);
    lookup_paths_flush_generator(&m.lookup_paths);
    exec_shared_runtime_vacuum(m);
    dynamic_user_vacuum(m, false);
    m.uid_refs.clear();
    m.gid_refs.clear();

    let _ = manager_run_environment_generators(m);
    let _ = manager_run_generators(m);

    // Generated files are not covered by the timestamps.
    m.unit_id_map = None;
    m.unit_name_map = None;
    m.unit_path_cache = None;
    m.unit_cache_timestamp_hash = 0;
    m.unit_file_state_outdated = false;

    manager_enumerate_perpetual(m);
    manager_enumerate(m);

    // We stay connected to the bus, so the subscriptions in the serialization
    // are of no use. But there may be some from before that are not verified
    // yet, for which a reply with the ID of the bus is still to come.
    let subscribed_as_strv = std::mem::take(&mut m.bus.subscribed_as_strv);
    let deserialized_bus_id = std::mem::take(&mut m.bus.deserialized_bus_id);
    if let Err(e) = manager_deserialize(m, &mut f, &mut fds) {
        log_warning_errno!(e, "Deserialization failed, proceeding anyway");
    }
    drop(f);

    let _ = manager_setup_notify(m);
    let _ = manager_setup_user_lookup_fd(m);
    let _ = manager_setup_handoff_timestamp_fd(m);
    let _ = manager_setup_pidref_transport_fd(m);

    m.bus.subscribed_as_strv = subscribed_as_strv;
    m.bus.deserialized_bus_id = deserialized_bus_id;

    manager_coldplug(m);
    manager_vacuum(m);

    manager_reloading_stop(m);
    manager_ready(m);
    m.send_reloading_done = true;
    Ok(())
}

/// Connects to the message bus if it is running, and disconnects otherwise. The
/// system bus is a service of the system manager; for a user manager it is
/// there already.
pub fn manager_recheck_dbus(m: &mut Manager) {
    if m.is_reloading() {
        return;
    }
    if manager_dbus_is_running(m, false) {
        let _ = bus_init_api(m);
        if m.is_system() {
            let _ = bus_init_system(m);
        }
    } else {
        bus_done_api(m);
        if m.is_system() {
            bus_done_system(m);
        }
    }
}

pub(super) fn manager_journal_is_running(m: &Manager) -> bool {
    if m.is_test_run() {
        return false;
    }
    if !m.is_system() {
        return true;
    }
    // Being up is not enough for the socket.
    let socket_running = m
        .unit(SPECIAL_JOURNALD_SOCKET)
        .is_some_and(|u| m[u].socket().state == SocketState::Running);
    socket_running
        && m.unit(SPECIAL_JOURNALD_SERVICE).is_some_and(|u| {
            unit_active_state(m, u).is_active_or_reloading()
                && m[u].service().state != ServiceState::Exited
        })
}

/// PID 1 must not log to the journal while that is down: this might trigger its
/// activation, which we could not do while waiting for it.
pub fn manager_recheck_journal(m: &mut Manager) {
    if getpid_cached() != 1 || m.is_reloading() {
        return;
    }
    log_set_prohibit_ipc(!manager_journal_is_running(m));
    let _ = log_open();
}

pub fn manager_allocate_idle_pipe(m: &mut Manager) -> Result {
    if m.idle_pipe[0].is_some() {
        return Ok(());
    }
    let pipe = || nix::unistd::pipe2(OFlag::O_NONBLOCK | OFlag::O_CLOEXEC);
    let ((r0, w0), (r1, w1)) = (pipe()?, pipe()?);
    m.idle_pipe = [Some(r0), Some(w0), Some(r1), Some(w1)];
    Ok(())
}
