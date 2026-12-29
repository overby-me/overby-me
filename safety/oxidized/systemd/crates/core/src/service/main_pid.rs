//! Finding out which process is the main one, and whether what is there still runs.

use std::io::BufReader;
use std::rc::Rc;

use nix::fcntl::OFlag;
use sd_basic::cgroup_util::cg_is_empty;
use sd_basic::chase::{ChaseFlags, chase_and_open};
use sd_basic::fileio::read_line;
use sd_basic::log::{LOG_DEBUG, LOG_INFO};
use sd_basic::path_util::path_simplify;
use sd_basic::pidref::{PidRef, pidref_equal, pidref_is_self, pidref_is_set, pidref_set_pidstr};
use sd_basic::process_util::{pidref_get_start_time, pidref_is_alive, pidref_is_my_child};
use sd_basic::time::DualTimestamp;
use sd_basic::unit_def::ServiceState;
use sd_basic::{Errno, Result};
use sd_event::{Fired, SourceId};

use super::*;
use crate::cgroup::{manager_get_unit_by_pidref, unit_search_main_pid};
use crate::execute::exec_status_start;
use crate::manager::Manager;
use crate::path::{PathSpec, PathType, path_spec_fd_event, path_spec_unwatch, path_spec_watch};
use crate::unit::{UnitIdx, unit_watch_pidref};

const LINE_MAX: usize = 2048;

/// Without `start_timestamp` the kernel is asked when the process was started.
pub(super) fn service_set_main_pidref(
    m: &mut Manager,
    u: UnitIdx,
    pidref: PidRef,
    start_timestamp: Option<DualTimestamp>,
) -> Result {
    if !pidref_is_set(&pidref) {
        return Err(Errno::ESRCH);
    }
    if pidref.pid <= 1 || pidref_is_self(&pidref) {
        return Err(Errno::EINVAL);
    }

    let s = m[u].service();
    let is_same = pidref_equal(&s.main_pid, &pidref);
    if s.main_pid_known && is_same {
        return Ok(());
    }
    if !is_same {
        service_unwatch_main_pid(m, u);
        let start = start_timestamp.or_else(|| {
            pidref_get_start_time(&pidref)
                .ok()
                .map(DualTimestamp::from_boottime)
        });
        exec_status_start(
            &mut m[u].service_mut().main_exec_status,
            pidref.pid,
            start.as_ref(),
        );
    }

    let pid = pidref.pid;
    let is_my_child = pidref_is_my_child(&pidref);
    let s = m[u].service_mut();
    s.main_pid = pidref;
    s.main_pid_known = true;
    s.main_pid_alien = is_my_child != Ok(true);
    match is_my_child {
        Ok(true) => {}
        Ok(false) => {
            log_unit_warning!(
                m,
                u,
                "Supervising process {pid} which is not our child. We'll most likely not notice when it exits."
            );
        }
        Err(e) => {
            log_unit_warning_errno!(
                m,
                u,
                e,
                "Can't determine if process {pid} is our child, assuming it is not"
            );
        }
    }
    Ok(())
}

/// Returns true if the process certainly belongs to the service, and false if it is good enough coming
/// from a source that is trusted.
pub(super) fn service_is_suitable_main_pid(
    m: &Manager,
    u: UnitIdx,
    pid: &PidRef,
    prio: i32,
) -> Result<bool> {
    let nr = pid.pid;
    if pidref_is_self(pid) || nr == 1 {
        log_unit_full!(m, u, prio, "New main PID {nr} is the manager, refusing.");
        return Err(Errno::EPERM);
    }
    if pidref_equal(pid, &m[u].service().control_pid) {
        log_unit_full!(
            m,
            u,
            prio,
            "New main PID {nr} is the control process, refusing."
        );
        return Err(Errno::EPERM);
    }
    let is_alive = pidref_is_alive(pid).map_err(|e| {
        log_unit_full_errno!(
            m,
            u,
            prio,
            e,
            "Failed to check if main PID {nr} exists or is a zombie"
        )
    })?;
    if !is_alive {
        log_unit_full!(
            m,
            u,
            prio,
            "New main PID {nr} does not exist or is a zombie."
        );
        return Err(Errno::ESRCH);
    }

    if manager_get_unit_by_pidref(m, pid) == Some(u) {
        log_unit_debug!(m, u, "New main PID {nr} belongs to service, we are happy.");
        return Ok(true);
    }
    Ok(false)
}

/// Returns true if this changed the main process.
pub(super) fn service_load_pid_file(m: &mut Manager, u: UnitIdx, may_warn: bool) -> Result<bool> {
    let prio = if may_warn { LOG_INFO } else { LOG_DEBUG };
    let Some(pid_file) = m[u].service().pid_file.clone() else {
        return Err(Errno::ENOENT);
    };

    let open = |flags| chase_and_open(&pid_file, None, flags, OFlag::O_RDONLY | OFlag::O_CLOEXEC);
    let mut questionable_pid_file = false;
    let mut r = open(ChaseFlags::SAFE);
    if r.as_ref().is_err_and(|e| *e == Errno::ENOLINK) {
        log_unit_debug_errno_field!(
            m,
            u,
            Errno::ENOLINK,
            "Potentially unsafe symlink chain, will now retry with relaxed checks: {pid_file}"
        );
        questionable_pid_file = true;
        r = open(ChaseFlags::empty());
    }
    let file = r.map_err(|e| {
        let state = m[u].service().state;
        log_unit_full_errno!(
            m,
            u,
            prio,
            e,
            "Can't open PID file '{pid_file}' (yet?) after {state}"
        )
    })?;
    let file = std::fs::File::from(file);

    let k = read_line(&mut BufReader::new(&file), LINE_MAX)
        .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to read PID file '{pid_file}'"))?
        .unwrap_or_default();
    let pidref = pidref_set_pidstr(&k).map_err(|e| {
        log_unit_full_errno!(
            m,
            u,
            prio,
            e,
            "Failed to create reference to PID {k} from file '{pid_file}'"
        )
    })?;
    let nr = pidref.pid;

    let s = m[u].service();
    if s.main_pid_known && pidref_equal(&pidref, &s.main_pid) {
        return Ok(false);
    }

    if !service_is_suitable_main_pid(m, u, &pidref, prio)? {
        if questionable_pid_file {
            log_unit_error!(
                m,
                u,
                "Refusing to accept PID outside of service control group, acquired through unsafe symlink chain: {pid_file}"
            );
            return Err(Errno::EPERM);
        }

        // Only somebody as privileged as we are may choose any process at all.
        let owner = nix::sys::stat::fstat(&file)
            .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to fstat() PID file '{pid_file}'"))?
            .st_uid;
        let uid = nix::unistd::getuid().as_raw();
        if owner != uid {
            log_unit_error!(
                m,
                u,
                "New main PID {nr} from PID file does not belong to service, and PID file is owned by {owner} (must be owned by {uid}). Refusing."
            );
            return Err(Errno::EPERM);
        }
        log_unit_debug!(
            m,
            u,
            "New main PID {nr} does not belong to service, accepting anyway since PID file is owned by {owner}."
        );
    }

    if m[u].service().main_pid_known {
        log_unit_debug!(
            m,
            u,
            "Main PID changing: {} -> {nr}",
            m[u].service().main_pid.pid
        );
        service_unwatch_main_pid(m, u);
        m[u].service_mut().main_pid_known = false;
    } else {
        log_unit_debug!(m, u, "Main PID loaded: {nr}");
    }

    service_set_main_pidref(m, u, pidref, None)?;
    service_watch_main_pid(m, u, false)
        .map_err(|e| log_unit_warning_errno!(m, u, e, "Failed to watch PID {nr} for service"))?;
    Ok(true)
}

pub(super) fn service_watch_main_pid(m: &mut Manager, u: UnitIdx, exclusive: bool) -> Result {
    let pid = m[u].service().main_pid.clone();
    unit_watch_pidref(m, u, &pid, exclusive)
}

/// Guesses the main process, unless it is known or this is not wanted.
pub(super) fn service_search_main_pid(m: &mut Manager, u: UnitIdx) {
    let s = m[u].service();
    if s.main_pid_known || !s.guess_main_pid {
        return;
    }
    debug_assert!(
        !pidref_is_set(&s.main_pid),
        "the main process is set, but not known"
    );

    let Ok(pid) = unit_search_main_pid(m, u) else {
        return;
    };
    let nr = pid.pid;
    log_unit_debug!(m, u, "Main PID guessed: {nr}");
    if service_set_main_pidref(m, u, pid, None).is_err() {
        return;
    }
    if let Err(e) = service_watch_main_pid(m, u, false) {
        log_unit_warning_errno!(m, u, e, "Failed to watch main PID {nr}");
    }
}

/// Whether the main process runs, `EAGAIN` if we do not know it.
pub(super) fn main_pid_good(m: &Manager, u: UnitIdx) -> Result<bool> {
    let s = m[u].service();
    if !s.main_pid_known {
        return Err(Errno::EAGAIN);
    }
    // Nobody tells us about the end of a process that is not our child. For all others wait for SIGCHLD,
    // which has the exit status.
    if s.main_pid_alien && pidref_is_set(&s.main_pid) {
        return pidref_is_alive(&s.main_pid);
    }
    Ok(pidref_is_set(&s.main_pid))
}

pub(super) fn control_pid_good(m: &Manager, u: UnitIdx) -> bool {
    pidref_is_set(&m[u].service().control_pid)
}

/// Whether there is a cgroup with processes in it.
pub(super) fn cgroup_good(m: &Manager, u: UnitIdx) -> Result<bool> {
    match m[u]
        .cgroup_runtime
        .as_ref()
        .and_then(|crt| crt.cgroup_path.as_deref())
    {
        Some(path) => Ok(!cg_is_empty(path)?),
        None => Ok(false),
    }
}

pub(super) fn service_unwatch_pid_file(m: &mut Manager, u: UnitIdx) {
    let Some(mut spec) = m[u].service_mut().pid_file_pathspec.take() else {
        return;
    };
    log_unit_debug!(m, u, "Stopping watch for PID file {}", spec.path);
    path_spec_unwatch(m, &mut spec);
}

/// Goes on with the start once the PID file is good.
fn service_retry_pid_file(m: &mut Manager, u: UnitIdx) -> Result {
    debug_assert!(
        matches!(
            m[u].service().state,
            ServiceState::Start | ServiceState::StartPost
        ),
        "PID file read again while the service is {}",
        m[u].service().state
    );
    service_load_pid_file(m, u, false)?;
    service_unwatch_pid_file(m, u);
    service_enter_running(m, u, ServiceResult::Success);
    Ok(())
}

fn service_watch_pid_file(m: &mut Manager, u: UnitIdx) -> Result {
    let Some(mut spec) = m[u].service_mut().pid_file_pathspec.take() else {
        return Err(Errno::EINVAL);
    };
    let path = spec.path.clone();
    log_unit_debug!(m, u, "Setting watch for PID file {path}");

    let handler = Rc::new(move |m: &mut Manager, _: SourceId, fired: Fired| {
        if let Fired::Io { revents, .. } = fired {
            service_dispatch_inotify_io(m, u, revents);
        }
        Ok(())
    });
    let r = path_spec_watch(m, &mut spec, handler);
    m[u].service_mut().pid_file_pathspec = Some(spec);
    if let Err(e) = r {
        log_unit_error_errno!(m, u, e, "Failed to set a watch for PID file {path}");
        service_unwatch_pid_file(m, u);
        return Err(e);
    }

    // It might have appeared right before that.
    log_unit_debug!(m, u, "Trying to read PID file {path} in case it changed");
    let _ = service_retry_pid_file(m, u);
    Ok(())
}

/// Waits for the PID file to appear.
pub(super) fn service_demand_pid_file(m: &mut Manager, u: UnitIdx) -> Result {
    let s = m[u].service_mut();
    debug_assert!(
        s.pid_file_pathspec.is_none(),
        "the PID file is watched already"
    );
    let Some(path) = &s.pid_file else {
        return Err(Errno::EINVAL);
    };
    // `Changed` would not do: there are daemons (sendmail) that never close their PID file.
    s.pid_file_pathspec = Some(PathSpec::new(PathType::Modified, path_simplify(path)));
    service_watch_pid_file(m, u)
}

fn service_dispatch_inotify_io(m: &mut Manager, u: UnitIdx, revents: u32) {
    debug_assert!(
        matches!(
            m[u].service().state,
            ServiceState::Start | ServiceState::StartPost
        ),
        "PID file watched while the service is {}",
        m[u].service().state
    );
    log_unit_debug!(m, u, "inotify event");

    let Some(spec) = &mut m[u].service_mut().pid_file_pathspec else {
        return;
    };
    let is_ok = path_spec_fd_event(spec, revents).is_ok()
        && (service_retry_pid_file(m, u).is_ok() || service_watch_pid_file(m, u).is_ok());
    if !is_ok {
        service_unwatch_pid_file(m, u);
        service_enter_signal(
            m,
            u,
            ServiceState::StopSigterm,
            ServiceResult::FailureResources,
        );
    }
}

pub(super) fn service_allocate_exec_fd_event_source(
    m: &mut Manager,
    u: UnitIdx,
    fd: std::os::fd::OwnedFd,
) -> Result<SourceId> {
    let handler = Rc::new(
        move |m: &mut Manager, _: SourceId, fired: Fired| match fired {
            Fired::Io { fd, .. } => service_dispatch_exec_io(m, u, fd),
            _ => Ok(()),
        },
    );
    let source = m
        .event
        .add_io_owned(fd, 0, handler)
        .map_err(|e| log_unit_error_errno!(m, u, e, "Failed to allocate exec_fd event source"))?;

    // Before SIGCHLD, so that "failed right after the start" is not taken for "failed to start".
    if let Err(e) = m
        .event
        .set_priority(source, crate::manager::EVENT_PRIORITY_EXEC_FD)
    {
        m.event.remove(source);
        return Err(log_unit_error_errno!(
            m,
            u,
            e,
            "Failed to adjust priority of exec_fd event source"
        ));
    }
    m.event.set_description(source, "service exec_fd");
    Ok(source)
}

/// For Type=exec: a service is started once execve() succeeded, which closes the other end of a pipe.
/// Since other things close it, too, this only counts after the child announced it with a byte that is
/// not zero. It takes that back with a zero byte if execve() failed.
fn service_dispatch_exec_io(m: &mut Manager, u: UnitIdx, fd: i32) -> Result {
    log_unit_debug!(m, u, "got exec-fd event");
    loop {
        let mut x = [0u8];
        // SAFETY: the event source owns the descriptor, and has just told us about it.
        let fd = unsafe { sd_basic::fd_util::borrow_fd(fd) };
        match nix::unistd::read(fd, &mut x) {
            Err(Errno::EAGAIN) => return Ok(()),
            Err(e) => {
                return Err(log_unit_error_errno!(
                    m,
                    u,
                    e,
                    "Failed to read from exec_fd"
                ));
            }
            Ok(0) => break,
            Ok(_) => m[u].service_mut().exec_fd_hot = x[0] != 0,
        }
    }

    service_drop_source(m, u, |s| &mut s.exec_fd_event_source);
    if m[u].service().exec_fd_hot {
        log_unit_debug!(m, u, "Got EOF on exec-fd");
        m[u].service_mut().exec_fd_hot = false;
        let s = m[u].service();
        if s.kind == Some(ServiceType::Exec) && s.state == ServiceState::Start {
            service_enter_start_post(m, u);
        }
    } else {
        log_unit_debug!(m, u, "Got EOF on exec-fd while it was disabled, ignoring.");
    }
    Ok(())
}
