//! What the manager says about its state: on the console, to its supervisor, and in the log.

use std::os::fd::AsFd;
use std::rc::Rc;
use std::sync::atomic::{AtomicI32, Ordering};

use nix::unistd::unlink;
use sd_basic::fs_util::touch;
use sd_basic::initrd_util::in_initrd;
use sd_basic::inotify_util::{inotify_add_watch_and_warn, inotify_init1};
use sd_basic::io_util::flush_fd;
use sd_basic::log::{LOG_DEBUG, LOG_INFO, LOG_NOTICE, LOG_WARNING};
use sd_basic::mkdir::mkdir_label;
use sd_basic::path_util::path_equal;
use sd_basic::pidref::{PidRef, pidref_is_set};
use sd_basic::plymouth_util::{errno_is_no_plymouth, plymouth_send_raw};
use sd_basic::process_util::pidref_get_comm;
use sd_basic::sd_daemon::sd_notify;
use sd_basic::sd_messages::{
    SD_MESSAGE_STARTUP_FINISHED, SD_MESSAGE_TAINTED, SD_MESSAGE_USER_STARTUP_FINISHED,
};
use sd_basic::special::{
    SPECIAL_BASIC_TARGET, SPECIAL_EMERGENCY_TARGET, SPECIAL_RESCUE_TARGET, SPECIAL_SHUTDOWN_TARGET,
};
use sd_basic::stat_util::stat_verify_char;
use sd_basic::time::{
    DualTimestamp, USEC_PER_MSEC, USEC_PER_SEC, Usec, format_timespan, now, usec_add,
    usec_sub_unsigned,
};
use sd_basic::unit_name::unit_name_to_prefix_and_instance;
use sd_basic::virt::in_container;
use sd_basic::watchdog::watchdog_report_if_missing;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno, log_notice,
    log_struct, log_warning_errno,
};
use sd_event::Enabled;

use super::events::manager_dispatch_idle_pipe_fd;
use super::{Manager, ManagerState, ManagerTimestamp, ShowStatus, StatusUnitFormat};
use crate::audit_fd::{close_core_audit_fd, get_core_audit_fd};
use crate::cgroup::{manager_get_unit_by_pidref, manager_invalidate_startup_units};
use crate::dbus_manager::{bus_manager_send_change_signal, bus_manager_send_finished};
use crate::job::{JobState, job_get_timeout};
use crate::show_status::{ShowStatusFlags, draw_cylon, show_status_on, status_printf};
use crate::taint::taint_string;
use crate::unit::{
    StatusType, UnitIdx, unit_active_or_pending, unit_active_state, unit_status_string_short,
    unit_status_text, unit_vtable,
};

/// Until the first message about running jobs, and between two of them.
const JOBS_IN_PROGRESS_WAIT_USEC: Usec = 2 * USEC_PER_SEC;
const JOBS_IN_PROGRESS_QUIET_WAIT_USEC: Usec = 25 * USEC_PER_SEC;
const JOBS_IN_PROGRESS_PERIOD_USEC: Usec = USEC_PER_SEC / 3;
const JOBS_IN_PROGRESS_PERIOD_DIVISOR: u32 = 3;

const ASK_PASSWORD_DIRECTORY: &str = "/run/systemd/ask-password";

fn manager_watch_jobs_next_time(m: &Manager) -> Usec {
    let timeout = if m.is_user() {
        // So that the system manager can still make use of our status.
        JOBS_IN_PROGRESS_WAIT_USEC * 2 / 3
    } else if manager_get_show_status_on(m) {
        JOBS_IN_PROGRESS_WAIT_USEC
    } else {
        JOBS_IN_PROGRESS_QUIET_WAIT_USEC
    };
    usec_add(now(libc::CLOCK_MONOTONIC), timeout)
}

fn exists(path: &str) -> bool {
    nix::unistd::access(path, nix::unistd::AccessFlags::F_OK).is_ok()
}

fn manager_is_confirm_spawn_disabled(m: &Manager) -> bool {
    m.confirm_spawn.is_none() || exists("/run/systemd/confirm_spawn_disabled")
}

pub(super) fn manager_watch_jobs_in_progress(m: &mut Manager) {
    // The animation would garble the questions.
    if !manager_is_confirm_spawn_disabled(m) || m.jobs_in_progress_event_source.is_some() {
        return;
    }
    let next = manager_watch_jobs_next_time(m);
    let handler = Rc::new(|m: &mut Manager, source, _| {
        manager_print_jobs_in_progress(m);
        m.event
            .set_time_relative(source, JOBS_IN_PROGRESS_PERIOD_USEC)?;
        m.event.set_enabled(source, Enabled::OneShot)
    });
    if let Ok(source) = m.event.add_time(libc::CLOCK_MONOTONIC, next, 0, handler) {
        m.event.set_description(source, "manager-jobs-in-progress");
        m.jobs_in_progress_event_source = Some(source);
    }
}

fn manager_flip_auto_status(m: &mut Manager, enable: bool, reason: &str) {
    match (enable, m.show_status) {
        (true, ShowStatus::Auto) => manager_set_show_status(m, ShowStatus::Temporary, reason),
        (false, ShowStatus::Temporary) => manager_set_show_status(m, ShowStatus::Auto, reason),
        _ => {}
    }
}

#[expect(clippy::expect_used, reason = "C asserts this as well")]
fn manager_print_jobs_in_progress(m: &mut Manager) {
    debug_assert!(m.n_running_jobs > 0, "no job to print");
    manager_flip_auto_status(m, true, "delay");

    // Every job has its turn.
    let print_nr =
        (m.jobs_in_progress_iteration / JOBS_IN_PROGRESS_PERIOD_DIVISOR) % m.n_running_jobs;
    let j = m
        .jobs
        .values()
        .copied()
        .filter(|j| m[*j].state == JobState::Running)
        .nth(print_nr as usize);
    let j = j.expect("number of running jobs is wrong");

    let cylon_pos = match m.jobs_in_progress_iteration % 14 {
        pos @ 8.. => 14 - pos,
        pos => pos,
    };
    m.jobs_in_progress_iteration = m.jobs_in_progress_iteration.wrapping_add(1);
    let cylon = draw_cylon(6, cylon_pos as usize);

    let job_of_n = match m.n_running_jobs {
        1 => String::new(),
        n => format!("({} of {n}) ", print_nr + 1),
    };

    let (u, kind, begin) = (m[j].unit, m[j].job_type(), m[j].begin_usec);
    let ident = unit_status_string_short(m, u).to_owned();
    let time = format_timespan(now(libc::CLOCK_MONOTONIC).wrapping_sub(begin), USEC_PER_SEC);
    let limit = match job_get_timeout(m, j) {
        Ok(timeout) if timeout > 0 => format_timespan(timeout.wrapping_sub(begin), USEC_PER_SEC),
        _ => "no limit".to_owned(),
    };

    let message = if m.status_unit_format == StatusUnitFormat::Description {
        // No space left for the status of the service here.
        format!("{job_of_n}A {kind} job is running for {ident} ({time} / {limit})")
    } else {
        let status_text = unit_status_text(m, u)
            .map(|t| format!(": {t}"))
            .unwrap_or_default();
        format!("{job_of_n}Job {ident}/{kind} running ({time} / {limit}){status_text}")
    };
    manager_status_printf(m, StatusType::Ephemeral, Some(&cylon), &message);

    let _ = sd_notify(
        false,
        &format!("STATUS={job_of_n}User job {ident}/{kind} running ({time} / {limit})..."),
    );
    m.status_ready = false;
}

fn have_ask_password() -> Result<bool> {
    let entries = match std::fs::read_dir(ASK_PASSWORD_DIRECTORY) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        r => r.map_err(|e| sd_basic::errno::errno_of(&e))?,
    };
    for entry in entries {
        let entry = entry.map_err(|e| sd_basic::errno::errno_of(&e))?;
        if entry.file_type().is_ok_and(|t| t.is_file())
            && entry.file_name().as_encoded_bytes().starts_with(b"ask.")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn manager_update_ask_password(m: &mut Manager) {
    m.have_ask_password = have_ask_password()
        .inspect_err(|e| {
            log_warning_errno!(*e, "Failed to list {ASK_PASSWORD_DIRECTORY}/, ignoring");
        })
        .ok();
}

pub(super) fn manager_close_ask_password(m: &mut Manager) {
    m.event.drop_source(&mut m.ask_password_event_source);
    m.have_ask_password = None;
}

fn manager_watch_ask_password(m: &mut Manager) -> Result {
    let inotify_fd = inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC)
        .map_err(|e| log_error_errno!(e, "Failed to create inotify object"))?;
    let _ = mkdir_label(ASK_PASSWORD_DIRECTORY, 0o755);
    inotify_add_watch_and_warn(
        inotify_fd.as_fd(),
        ASK_PASSWORD_DIRECTORY,
        libc::IN_CLOSE_WRITE | libc::IN_DELETE | libc::IN_MOVED_TO | libc::IN_ONLYDIR,
    )?;
    let handler = Rc::new(|m: &mut Manager, _, fired| {
        if let sd_event::Fired::Io { fd, .. } = fired {
            // SAFETY: the source that is being dispatched keeps its descriptor open.
            let _ = flush_fd(unsafe { sd_basic::fd_util::borrow_fd(fd) });
        }
        manager_update_ask_password(m);
        Ok(())
    });
    let source = m
        .event
        .add_io_owned(inotify_fd, libc::EPOLLIN as u32, handler)
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to add event source for {ASK_PASSWORD_DIRECTORY}/"
            )
        })?;
    m.event.set_description(source, "manager-ask-password");
    m.ask_password_event_source = Some(source);

    // Queries might have been added meanwhile.
    manager_update_ask_password(m);
    Ok(())
}

/// Whether somebody is asked for a password. Only the system manager has a
/// console on which its messages could disturb that.
fn manager_check_ask_password(m: &mut Manager) -> bool {
    if !m.is_system() {
        return false;
    }
    if m.ask_password_event_source.is_none() && manager_watch_ask_password(m).is_err() {
        return false;
    }
    m.have_ask_password == Some(true)
}

pub(super) fn manager_watch_idle_pipe(m: &mut Manager) -> Result {
    if m.idle_pipe_event_source.is_some() {
        return Ok(());
    }
    let Some(fd) = &m.idle_pipe[2] else {
        return Ok(());
    };
    let fd = std::os::fd::AsRawFd::as_raw_fd(fd);
    let handler = Rc::new(|m: &mut Manager, _, _| manager_dispatch_idle_pipe_fd(m));
    let source = m
        .event
        .add_io(fd, libc::EPOLLIN as u32, handler)
        .map_err(|e| log_error_errno!(e, "Failed to watch idle pipe"))?;
    m.event.set_description(source, "manager-idle-pipe");
    m.idle_pipe_event_source = Some(source);
    Ok(())
}

pub(super) fn manager_close_idle_pipe(m: &mut Manager) {
    m.event.drop_source(&mut m.idle_pipe_event_source);
    m.idle_pipe = [const { None }; 4];
}

pub fn manager_set_switching_root(m: &mut Manager, switching_root: bool) {
    m.switching_root = m.is_system() && switching_root;
}

/// Between 0 and 1.
pub fn manager_get_progress(m: &Manager) -> f64 {
    if m.is_finished() || m.n_installed_jobs == 0 {
        return 1.0;
    }
    1.0 - f64::from(m.jobs.len() as u32) / f64::from(m.n_installed_jobs)
}

fn manager_get_show_status(m: &Manager) -> Option<ShowStatus> {
    m.is_system()
        .then(|| m.show_status_overridden.unwrap_or(m.show_status))
}

pub fn manager_get_show_status_on(m: &Manager) -> bool {
    manager_get_show_status(m).is_some_and(show_status_on)
}

/// Generators and services can look at this file.
fn set_show_status_marker(b: bool) {
    let _ = if b {
        touch("/run/systemd/show-status")
    } else {
        unlink("/run/systemd/show-status")
    };
}

pub fn manager_set_show_status(m: &mut Manager, mode: ShowStatus, reason: &str) {
    if m.is_user() || mode == m.show_status {
        return;
    }
    if m.show_status_overridden.is_none() {
        let enabled = show_status_on(mode);
        log_debug!(
            "{} ({mode}) showing of status ({reason}).",
            if enabled { "Enabling" } else { "Disabling" }
        );
        set_show_status_marker(enabled);
    }
    m.show_status = mode;
}

/// `None` goes back to what was configured.
pub fn manager_override_show_status(m: &mut Manager, mode: Option<ShowStatus>, reason: &str) {
    if m.is_user() || mode == m.show_status_overridden {
        return;
    }
    m.show_status_overridden = mode;
    let what = if mode.is_some() {
        "Overriding"
    } else {
        "Restoring"
    };
    let mode = mode.unwrap_or(m.show_status);
    log_debug!("{what} ({mode}) showing of status ({reason}).");
    set_show_status_marker(show_status_on(mode));
}

fn manager_should_show_status(m: &mut Manager, status_type: StatusType) -> bool {
    if !m.is_system() || m.no_console_output {
        return false;
    }
    if !matches!(
        manager_state(m),
        ManagerState::Initializing | ManagerState::Starting | ManagerState::Stopping
    ) {
        return false;
    }
    if status_type < StatusType::Emergency && manager_check_ask_password(m) {
        return false;
    }
    if status_type >= StatusType::Notice && manager_get_show_status(m) != Some(ShowStatus::No) {
        return true;
    }
    manager_get_show_status_on(m)
}

/// Prints `[status] message` on the console, if the settings allow it. Use
/// [`status_printf`] once there is no manager anymore.
pub fn manager_status_printf(
    m: &mut Manager,
    status_type: StatusType,
    status: Option<&str>,
    message: &str,
) {
    if !manager_should_show_status(m, status_type) {
        return;
    }
    // Do not overwrite the output of a service.
    if status_type == StatusType::Ephemeral && m.n_on_console > 0 {
        return;
    }
    let mut flags = ShowStatusFlags::ELLIPSIZE;
    flags.set(
        ShowStatusFlags::EPHEMERAL,
        status_type == StatusType::Ephemeral,
    );
    let _ = status_printf(status, flags, message);
}

/// Where to ask for confirmation. Only does basic checks of the terminal, since
/// PID 1 must not block, and warns once per problem. If it vanishes later the
/// child falls back to /dev/console, too.
pub fn manager_get_confirm_spawn(m: &Manager) -> Option<String> {
    static LAST_ERRNO: AtomicI32 = AtomicI32::new(0);

    let console = m.confirm_spawn.as_ref()?;
    if path_equal(console, "/dev/console") {
        return Some(console.clone());
    }
    match nix::sys::stat::stat(console.as_str()).and_then(|st| stat_verify_char(&st)) {
        Ok(()) => {
            LAST_ERRNO.store(0, Ordering::Relaxed);
            Some(console.clone())
        }
        Err(e) => {
            if LAST_ERRNO.swap(e as i32, Ordering::Relaxed) != e as i32 {
                log_warning_errno!(e, "Failed to open {console}, using default console");
            }
            Some("/dev/console".to_owned())
        }
    }
}

/// For all managers from now on, since the executor calls this.
pub fn manager_disable_confirm_spawn() {
    let _ = touch("/run/systemd/confirm_spawn_disabled");
}

pub fn update_first_boot_file(b: bool) -> Result {
    if b {
        return touch("/run/systemd/first-boot");
    }
    match unlink("/run/systemd/first-boot") {
        Err(Errno::ENOENT) => Ok(()),
        r => r,
    }
}

pub fn manager_set_first_boot(m: &mut Manager, b: bool) {
    if !m.is_system() {
        return;
    }
    if m.first_boot != Some(b)
        && let Err(e) = update_first_boot_file(b)
    {
        log_warning_errno!(e, "Failed to update the first-boot file, ignoring");
    }
    m.first_boot = Some(b);
}

pub fn manager_update_failed_units(m: &mut Manager, u: UnitIdx, failed: bool) {
    let changed = if failed {
        m.failed_units.insert(u)
    } else {
        m.failed_units.shift_remove(&u)
    };
    if changed {
        bus_manager_send_change_signal(m);
    }
}

pub fn manager_state(m: &Manager) -> ManagerState {
    let active_or_pending = |name: &str| m.unit(name).is_some_and(|u| unit_active_or_pending(m, u));

    if active_or_pending(SPECIAL_SHUTDOWN_TARGET) {
        return ManagerState::Stopping;
    }
    if !m.is_finished() {
        return if is_basic_target_active(m) {
            ManagerState::Starting
        } else {
            ManagerState::Initializing
        };
    }
    if m.is_system()
        && (active_or_pending(SPECIAL_RESCUE_TARGET) || active_or_pending(SPECIAL_EMERGENCY_TARGET))
    {
        return ManagerState::Maintenance;
    }
    if !m.failed_units.is_empty() || !m.transactions_with_cycle.is_empty() {
        return ManagerState::Degraded;
    }
    ManagerState::Running
}

fn is_basic_target_active(m: &Manager) -> bool {
    m.unit(SPECIAL_BASIC_TARGET)
        .is_some_and(|u| unit_active_state(m, u).is_active_or_reloading())
}

fn log_taint_string(m: &mut Manager) {
    if m.is_user() || m.taint_logged {
        return;
    }
    m.taint_logged = true;

    let taint = taint_string();
    if !taint.is_empty() {
        log_struct!(LOG_NOTICE, ["TAINT" => taint, "MESSAGE_ID" => SD_MESSAGE_TAINTED], "System is tainted: {taint}");
    }
}

/// How long the phases of the boot took, 0 for those that did not happen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct StartupTimes {
    firmware: Usec,
    loader: Usec,
    kernel: Usec,
    initrd: Usec,
    userspace: Usec,
    total: Usec,
}

impl StartupTimes {
    /// The monotonic clock starts with the kernel, so the timestamps of
    /// firmware and loader are how long before that they were, i.e. negative.
    fn of_boot(timestamps: &[DualTimestamp; ManagerTimestamp::COUNT]) -> Self {
        use ManagerTimestamp as T;

        let at = |t: T| timestamps[t as usize].monotonic;
        let has_initrd = timestamps[T::Initrd as usize].is_set();
        let kernel_end = if has_initrd {
            at(T::Initrd)
        } else {
            at(T::Userspace)
        };
        Self {
            firmware: at(T::Firmware).wrapping_sub(at(T::Loader)),
            loader: at(T::Loader).wrapping_sub(at(T::Kernel)),
            kernel: kernel_end.wrapping_sub(at(T::Kernel)),
            initrd: if has_initrd {
                at(T::Userspace).wrapping_sub(at(T::Initrd))
            } else {
                0
            },
            userspace: at(T::Finish).wrapping_sub(at(T::Userspace)),
            total: at(T::Firmware).wrapping_add(at(T::Finish)),
        }
    }

    fn of_userspace(userspace: Usec) -> Self {
        Self {
            userspace,
            total: userspace,
            ..Self::default()
        }
    }

    /// E.g. `Startup finished in 1.5s (kernel) + 3s (userspace) = 4.5s.`
    fn message(&self, has_initrd: bool) -> String {
        let phases = [
            ("firmware", self.firmware, self.firmware > 0),
            ("loader", self.loader, self.loader > 0),
            ("kernel", self.kernel, true),
            ("initrd", self.initrd, has_initrd),
            ("userspace", self.userspace, true),
        ];
        let phases: Vec<_> = phases
            .into_iter()
            .filter(|(.., shown)| *shown)
            .map(|(name, usec, _)| format!("{} ({name})", format_timespan(usec, USEC_PER_MSEC)))
            .collect();
        format!(
            "Startup finished in {} = {}.",
            phases.join(" + "),
            format_timespan(self.total, USEC_PER_MSEC)
        )
    }
}

fn manager_notify_finished(m: &mut Manager) {
    if m.is_test_run() {
        return;
    }

    let monotonic = |t: ManagerTimestamp| m.timestamps[t as usize].monotonic;
    let finish = monotonic(ManagerTimestamp::Finish);
    let t;
    if m.is_system() && m.soft_reboots_count > 0 {
        t = StartupTimes::of_userspace(usec_sub_unsigned(
            finish,
            monotonic(ManagerTimestamp::PreviousShutdownStart),
        ));
        log_struct!(
            LOG_INFO,
            ["MESSAGE_ID" => SD_MESSAGE_STARTUP_FINISHED, "USERSPACE_USEC" => t.userspace],
            "Soft-reboot finished in {}, counter is now at {}.",
            format_timespan(t.total, USEC_PER_MSEC),
            m.soft_reboots_count
        );
    } else if m.is_system() && !in_container() {
        t = StartupTimes::of_boot(&m.timestamps);
        if m.timestamps[ManagerTimestamp::Initrd as usize].is_set() {
            log_struct!(
                LOG_INFO,
                [
                    "MESSAGE_ID" => SD_MESSAGE_STARTUP_FINISHED,
                    "KERNEL_USEC" => t.kernel,
                    "INITRD_USEC" => t.initrd,
                    "USERSPACE_USEC" => t.userspace,
                ],
                "{}",
                t.message(true)
            );
        } else {
            log_struct!(
                LOG_INFO,
                [
                    "MESSAGE_ID" => SD_MESSAGE_STARTUP_FINISHED,
                    "KERNEL_USEC" => t.kernel,
                    "USERSPACE_USEC" => t.userspace,
                ],
                "{}",
                t.message(false)
            );
        }
    } else {
        t = StartupTimes::of_userspace(finish.wrapping_sub(monotonic(ManagerTimestamp::Userspace)));
        log_struct!(
            LOG_INFO,
            ["MESSAGE_ID" => SD_MESSAGE_USER_STARTUP_FINISHED, "USERSPACE_USEC" => t.userspace],
            "Startup finished in {}.",
            format_timespan(t.total, USEC_PER_MSEC)
        );
    }

    bus_manager_send_finished(
        m,
        t.firmware,
        t.loader,
        t.kernel,
        t.initrd,
        t.userspace,
        t.total,
    );

    if m.is_system() && !in_container() {
        watchdog_report_if_missing();
    }
    log_taint_string(m);
}

/// User managers are ready with basic.target already.
fn manager_send_ready_on_basic_target(m: &mut Manager) {
    if !m.is_user() || m.ready_sent {
        return;
    }
    if let Err(e) = sd_notify(
        false,
        &format!("READY=1\nSTATUS=Reached {SPECIAL_BASIC_TARGET}."),
    ) {
        log_warning_errno!(e, "Failed to send readiness notification, ignoring");
    }
    m.ready_sent = true;
    m.status_ready = false;
}

fn manager_send_ready_on_idle(m: &mut Manager) {
    if m.ready_sent && m.status_ready {
        return;
    }
    // READY=1 may have been sent before, which does not hurt.
    if let Err(e) = sd_notify(false, "READY=1\nSTATUS=Ready.") {
        let level = if m.ready_sent { LOG_DEBUG } else { LOG_WARNING };
        log_full_errno!(level, e, "Failed to send readiness notification, ignoring");
    }
    m.ready_sent = true;
    m.status_ready = true;
}

fn manager_check_basic_target(m: &mut Manager) {
    if (m.ready_sent && m.taint_logged) || !is_basic_target_active(m) {
        return;
    }
    manager_send_ready_on_basic_target(m);
    log_taint_string(m);
}

/// Called whenever a job is done. Without any left the startup is over.
pub fn manager_check_finished(m: &mut Manager) {
    if m.is_reloading() || !m.is_running() {
        return;
    }
    manager_check_basic_target(m);

    if !m.jobs.is_empty() {
        if let Some(source) = m.jobs_in_progress_event_source {
            let next = manager_watch_jobs_next_time(m);
            let _ = m.event.set_time(source, next);
        }
        return;
    }
    // Grows a lot during boot, and is not needed again until shutdown.
    if m.jobs.capacity() > m.units.len() / 10 {
        m.jobs = Default::default();
    }

    manager_send_ready_on_idle(m);
    manager_close_idle_pipe(m);
    if m.is_finished() {
        return;
    }

    manager_flip_auto_status(m, false, "boot finished");
    m.confirm_spawn = None;
    manager_close_ask_password(m);
    manager_set_first_boot(m, false);

    m.timestamps[ManagerTimestamp::Finish as usize] = DualTimestamp::now();
    manager_notify_finished(m);
    manager_invalidate_startup_units(m);
}

/// Tells the supervisor that we are reloading. It hears from us again as soon
/// as we are ready.
pub fn manager_send_reloading(m: &mut Manager) {
    if let Err(e) = sd_notify(
        false,
        &format!("RELOADING=1\nMONOTONIC_USEC={}", now(libc::CLOCK_MONOTONIC)),
    ) {
        log_debug_errno!(e, "Failed to notify service manager for reloading status");
    }
    m.ready_sent = false;
}

/// `kind` is one of `AUDIT_SERVICE_START` and `AUDIT_SERVICE_STOP`.
pub fn manager_send_unit_audit(m: &mut Manager, u: UnitIdx, kind: i32, success: bool) {
    // During a reload the service was started before already.
    if !m.is_system() || m.is_reloading() || get_core_audit_fd().is_err() {
        return;
    }
    let name = match unit_name_to_prefix_and_instance(&m[u].id) {
        Ok(name) => name,
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to extract prefix and instance of unit name, ignoring"
            );
            return;
        }
    };
    if let Err(e) = crate::audit_fd::audit_log_user_comm_message(
        kind,
        &format!("unit={name}"),
        "systemd",
        success,
    ) {
        if sd_basic::errno::errno_is_privilege(e) {
            log_debug_errno!(e, "Failed to send audit message, closing audit socket");
            close_core_audit_fd();
        } else {
            log_warning_errno!(e, "Failed to send audit message, ignoring");
        }
    }
}

pub fn manager_send_unit_plymouth(m: &mut Manager, u: UnitIdx) {
    if !m.is_system() || m.is_reloading() || in_container() || !unit_vtable(m, u).notify_plymouth {
        return;
    }
    let id = &m[u].id;
    let mut message = b"U\x02".to_vec();
    message.push((id.len() + 1) as u8);
    message.extend_from_slice(id.as_bytes());
    message.push(0);

    // Rather drop the message than wait for plymouth.
    if let Err(e) = plymouth_send_raw(&message, libc::SOCK_NONBLOCK) {
        let level = if errno_is_no_plymouth(e) {
            LOG_DEBUG
        } else {
            LOG_WARNING
        };
        log_full_errno!(level, e, "Failed to communicate with plymouth");
    }
}

/// Tells the container manager, hypervisor or service manager around us, once
/// we have left the initrd.
pub fn manager_send_unit_supervisor(m: &mut Manager, u: UnitIdx, active: bool) {
    if m.is_reloading() || !unit_vtable(m, u).notify_supervisor || in_initrd() {
        return;
    }
    let field = if active {
        "X_SYSTEMD_UNIT_ACTIVE"
    } else {
        "X_SYSTEMD_UNIT_INACTIVE"
    };
    let _ = sd_notify(false, &format!("{field}={}", m[u].id));
}

/// Logs who asked for `method`.
pub fn manager_log_caller(m: &Manager, caller: &PidRef, method: &str) {
    if !pidref_is_set(caller) {
        log_notice!("{method} requested from unknown client PID...");
        return;
    }
    let comm = pidref_get_comm(caller)
        .map(|c| format!(" ('{c}')"))
        .unwrap_or_default();
    let unit = manager_get_unit_by_pidref(m, caller)
        .map(|u| format!(" (unit {})", m[u].id))
        .unwrap_or_default();
    log_notice!(
        "{method} requested from client PID {}{comm}{unit}...",
        caller.pid
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn timestamps(
        monotonic: &[(ManagerTimestamp, Usec)],
    ) -> [DualTimestamp; ManagerTimestamp::COUNT] {
        let mut t = [DualTimestamp::NULL; ManagerTimestamp::COUNT];
        for (which, usec) in monotonic {
            t[*which as usize] = DualTimestamp {
                realtime: 1,
                monotonic: *usec,
            };
        }
        t
    }

    #[test]
    fn startup_message_lists_the_phases_that_happened() {
        use ManagerTimestamp as T;

        let t = StartupTimes::of_boot(&timestamps(&[
            (T::Userspace, 1_500_000),
            (T::Finish, 4_500_000),
        ]));
        assert_eq!(
            t.message(false),
            "Startup finished in 1.500s (kernel) + 3s (userspace) = 4.500s."
        );

        let t = StartupTimes::of_boot(&timestamps(&[
            (T::Firmware, 5_000_000),
            (T::Loader, 2_000_000),
            (T::Initrd, 1_000_000),
            (T::Userspace, 1_500_000),
            (T::Finish, 4_500_000),
        ]));
        assert_eq!(
            t.message(true),
            "Startup finished in 3s (firmware) + 2s (loader) + 1s (kernel) + 500ms (initrd) + 3s (userspace) = 9.500s."
        );
    }
}
