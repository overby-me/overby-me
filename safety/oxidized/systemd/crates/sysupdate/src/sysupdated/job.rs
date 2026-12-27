//! Children that work on a target. Clients can watch and cancel them.

use std::fs::File;
use std::io::Seek;
use std::os::fd::{AsRawFd, OwnedFd};
use std::rc::Rc;

use nix::sys::stat::fstat;

use sd_basic::build_path::invoke_callout_binary;
use sd_basic::env_util::{getenv_bool, secure_getenv, set_unset_env, setenv_systemd_exec_pid};
use sd_basic::escape::{ShellEscapeFlags, quote_command_line};
use sd_basic::log::{LOG_DEBUG, log_enabled};
use sd_basic::memfd_util::memfd_new;
use sd_basic::parse_util::{parse_errno, safe_atou, safe_atou64};
use sd_basic::pidref::{KillOnDrop, PidRef, pidref_kill};
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork_full};
use sd_basic::signal_util::signal_to_string;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_info, log_notice, log_warning,
    log_warning_errno, string_table,
};
use sd_bus::bus_objects::{
    ObjectContext, SD_BUS_VTABLE_PROPERTY_CONST, SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE,
    SD_BUS_VTABLE_UNPRIVILEGED,
};
use sd_bus::names::SD_BUS_ERROR_FAILED;
use sd_bus::{BusResult, Error, Message, ObjectPath, Vtable};
use sd_daemon_shared::bus_event::bus_emit_properties_changed;
use sd_daemon_shared::bus_object::BusObjectImplementation;
use sd_daemon_shared::bus_polkit::bus_verify_polkit_async;
use sd_daemon_shared::event_source::{ChildStatus, add_child};
use sd_varlink::json::{self, ParseFlags, Value};

use super::target::{Target, target_get_argument};
use super::{Manager, Object, manager_check_idle};

const SYSTEMD_SYSUPDATE_PATH: &str = "/usr/lib/systemd/systemd-sysupdate";

string_table! {
    pub enum JobType {
        List = "list",
        Describe = "describe",
        CheckNew = "check-new",
        Acquire = "acquire",
        Install = "install",
        Vacuum = "vacuum",
        DescribeFeature = "describe-feature",
    }
}

/// Replies to the call that started the job, with what the child has printed.
pub type JobComplete = fn(&Message, Option<&Value>) -> BusResult;

/// What a method call says about a job.
pub struct JobParameters {
    pub job_type: JobType,
    pub offline: bool,
    /// For `Describe`, `Acquire` and `Install`, may be empty for the last two.
    pub version: Option<String>,
    /// For `DescribeFeature`.
    pub feature: Option<String>,
    pub complete: JobComplete,
    /// Reply as soon as the child says that it will really do something.
    pub detach: bool,
}

pub struct Job {
    target: Rc<Target>,
    pub id: u64,
    pub object_path: String,
    pub job_type: JobType,
    offline: bool,
    version: Option<String>,
    pub progress_percent: u32,
    child: KillOnDrop,
    stdout: File,
    /// 0 if the child has not reported any.
    status_errno: i32,
    n_cancelled: u32,
    detach: bool,
    /// The call, until it has its reply, and who makes that.
    dbus_msg: Option<(Message, JobComplete)>,
}

/// Jobs that have a target for themselves.
fn job_requires_busy(t: JobType) -> bool {
    matches!(t, JobType::Acquire | JobType::Install | JobType::Vacuum)
}

/// `None` if there was no output.
fn job_parse_child_output(stdout: &mut File) -> Result<Option<Value>> {
    let st = fstat(&*stdout).map_err(|e| log_debug_errno!(e, "Failed to stat stdout fd"))?;
    if st.st_size == 0 {
        log_warning!("No output from child job, ignoring");
        return Ok(None);
    }
    stdout
        .rewind()
        .map_err(|e| log_debug_errno!(e, "Failed to stat stdout fd"))?;
    json::parse_file(stdout, ParseFlags::empty())
        .map(Some)
        .map_err(|e| log_debug_errno!(e.errno, "Failed to parse child output as JSON"))
}

/// The child has checked everything and will work now. So the client gets the job, and does not have to wait.
fn job_on_ready(j: &mut Job) {
    if !j.detach {
        return;
    }
    log_debug!("Got READY=1 from job {}, detaching.", j.id);
    let Some((msg, _)) = j.dbus_msg.take() else {
        return;
    };
    let version = j.version.clone().unwrap_or_default();
    let reply = (version, j.id, ObjectPath(j.object_path.as_str().into()));
    if let Err(e) = msg.reply_method_return(&reply) {
        log_warning_errno!(e, "Failed to detach job {}, ignoring", j.id);
    }
}

fn job_on_errno(j: &mut Job, buf: &str) {
    match parse_errno(buf) {
        Err(e) => {
            log_warning_errno!(e, "Got invalid errno value from job {}, ignoring", j.id);
        }
        Ok(e) => {
            j.status_errno = e;
            log_debug!(
                "Got errno from job {}: {e} ({})",
                j.id,
                sd_basic::errno::errno_to_string(e)
            );
        }
    }
}

fn job_on_progress(m: &mut Manager, id: u64, buf: &str) {
    let Some(progress) = safe_atou(buf).ok().filter(|p| *p <= 100) else {
        log_warning!("Got invalid percent value, ignoring.");
        return;
    };
    let Some(j) = m.jobs.get_mut(&id) else {
        return;
    };
    j.progress_percent = progress;
    let path = j.object_path.clone();
    if let Some(bus) = m.daemon.bus() {
        bus_emit_properties_changed(
            m,
            &bus,
            &path,
            "org.freedesktop.sysupdate1.Job",
            &["Progress"],
        );
    }
    log_debug!("Got percentage from job {id}: {progress}%");
}

/// What the child has told us with a notification.
pub struct JobNotification<'a> {
    pub version: Option<&'a str>,
    pub progress: Option<&'a str>,
    pub errno: Option<&'a str>,
    pub ready: bool,
}

/// `None` if no child of ours has this PID.
pub fn job_find_by_child(m: &Manager, sender: &PidRef) -> Option<u64> {
    m.jobs
        .values()
        .find(|j| j.child.pidref == *sender)
        .map(|j| j.id)
}

pub fn job_on_notify(m: &mut Manager, id: u64, n: &JobNotification<'_>) {
    if let (Some(version), Some(j)) = (n.version, m.jobs.get_mut(&id)) {
        j.version = Some(version.to_string());
        log_debug!("Got version from job {id}: {version} ");
    }
    if let Some(progress) = n.progress {
        job_on_progress(m, id, progress);
    }
    let Some(j) = m.jobs.get_mut(&id) else {
        return;
    };
    if let Some(errno) = n.errno {
        job_on_errno(j, errno);
    }
    // The reply has the version, so this comes last.
    if n.ready {
        job_on_ready(j);
    }
}

/// What the child has printed, or why it failed.
fn job_result(j: &mut Job, si: ChildStatus) -> BusResult<Option<Value>> {
    if si.code != libc::CLD_EXITED {
        return Err(Error::new(
            SD_BUS_ERROR_FAILED,
            format!(
                "Job terminated abnormally with signal {}.",
                signal_to_string(si.status)
            ),
        ));
    }
    if si.status == libc::EXIT_SUCCESS {
        return job_parse_child_output(&mut j.stdout).map_err(|e| {
            Error::from_errno(
                e,
                format!(
                    "Failed to parse job worker output: {}",
                    sd_basic::errno::strerror(e)
                ),
            )
        });
    }
    // That there is no new version is a failure for the child, but not for us.
    if j.job_type == JobType::CheckNew
        && si.status == libc::EXIT_FAILURE
        && let Ok(Some(v)) = job_parse_child_output(&mut j.stdout)
        && v.get("available").is_some_and(Value::is_null)
    {
        return Ok(Some(v));
    }
    if j.status_errno != 0 {
        return Err(Errno::from_raw(j.status_errno).into());
    }
    Err(Error::new(
        SD_BUS_ERROR_FAILED,
        format!("Job failed with exit code {}.", si.status),
    ))
}

fn job_on_exit(m: &mut Manager, id: u64, si: ChildStatus) {
    let Some(j) = m.jobs.get_mut(&id) else {
        return;
    };
    // It is reaped.
    j.child.pidref.take();
    if job_requires_busy(j.job_type) {
        j.target.busy.set(false);
    }
    let result = job_result(j, si);

    if j.detach {
        let status = if j.status_errno == 0 {
            si.status
        } else {
            -j.status_errno
        };
        let args = (id, ObjectPath(j.object_path.as_str().into()), status);
        let r = m.daemon.bus().ok_or(Errno::ENOTCONN).and_then(|bus| {
            bus.emit_signal(
                "/org/freedesktop/sysupdate1",
                "org.freedesktop.sysupdate1.Manager",
                "JobRemoved",
                &args,
            )
        });
        if let Err(e) = r {
            log_warning_errno!(e, "Cannot emit JobRemoved message for job {id}, ignoring");
        }
    }

    if let Some((msg, complete)) = j.dbus_msg.take() {
        match result {
            Err(e) => {
                log_warning!(
                    "Job {id} failed with bus error, ignoring callback: {}",
                    e.message
                );
                let _ = msg.reply_method_error(&e);
            }
            Ok(v) => {
                if let Err(e) = complete(&msg, v.as_ref()) {
                    log_warning!(
                        "Error during execution of job callback for job {id}: {}",
                        e.bus_error_message()
                    );
                    let _ = msg.reply_method_error(&e);
                }
            }
        }
    }
    m.jobs.remove(&id);
    manager_check_idle(m);
}

/// Replaces the child by systemd-sysupdate.
pub(super) fn exec_sysupdate(cmd: &[String]) -> ! {
    let path = secure_getenv("SYSTEMD_SYSUPDATE_PATH");
    let e = invoke_callout_binary(path.as_deref().unwrap_or(SYSTEMD_SYSUPDATE_PATH), cmd);
    log_error_errno!(e, "Failed to execute systemd-sysupdate");
    // SAFETY: the parent does not expect anything of the child but its exit status.
    unsafe { libc::_exit(libc::EXIT_FAILURE) }
}

pub(super) const FORK_FLAGS: ForkFlags = ForkFlags::RESET_SIGNALS
    .union(ForkFlags::CLOSE_ALL_FDS)
    .union(ForkFlags::DEATHSIG_SIGTERM)
    .union(ForkFlags::REARRANGE_STDIO)
    .union(ForkFlags::LOG)
    .union(ForkFlags::REOPEN_LOG);

fn job_child(p: &JobParameters, target: &Target, id: u64, notify_socket_path: &str) -> ! {
    if let Err(e) = set_unset_env("NOTIFY_SOCKET", Some(notify_socket_path), true) {
        log_error_errno!(e, "setenv() failed");
        // SAFETY: the parent does not expect anything of the child but its exit status.
        unsafe { libc::_exit(libc::EXIT_FAILURE) }
    }

    let mut cmd = vec!["systemd-sysupdate".to_string(), "--json=short".to_string()];
    // For testing.
    if getenv_bool("SYSTEMD_SYSUPDATE_NO_VERIFY") == Ok(true) {
        cmd.push("--verify=no".to_string());
    }
    if let Err(e) = setenv_systemd_exec_pid(true) {
        log_warning_errno!(e, "Failed to update $SYSTEMD_EXEC_PID, ignoring");
    }
    cmd.extend(target_get_argument(target));
    // Installing without acquiring is an update without the network.
    if p.offline || p.job_type == JobType::Install {
        cmd.push("--offline".to_string());
    }
    let verb = match p.job_type {
        JobType::List | JobType::Describe => "list",
        JobType::CheckNew => "check-new",
        JobType::Acquire => "acquire",
        JobType::Install => "update",
        JobType::Vacuum => "vacuum",
        JobType::DescribeFeature => "features",
    };
    cmd.push(verb.to_string());
    let argument = p.version.as_ref().or(p.feature.as_ref());
    cmd.extend(argument.filter(|a| !a.is_empty()).cloned());

    if log_enabled(LOG_DEBUG) {
        log_debug!(
            "Spawning worker for job {id}: {}",
            quote_command_line(&cmd, ShellEscapeFlags::EMPTY)
        );
    }
    exec_sysupdate(&cmd)
}

/// `job_new()` and `job_start()`. The reply to the message comes from the job.
pub fn job_start(m: &mut Manager, target: &Rc<Target>, msg: &Message, p: JobParameters) -> Result {
    let id = m.last_job_id + 1;
    m.last_job_id = id;

    let requires_busy = job_requires_busy(p.job_type);
    if requires_busy && target.busy.get() {
        log_notice!("Target {} busy, ignoring job.", target.name);
        return Err(Errno::EBUSY);
    }
    let stdout: OwnedFd = memfd_new(Some("sysupdate-stdout"))
        .map_err(|e| log_error_errno!(e, "Failed to create memfd"))?;
    let stdio = [-1, stdout.as_raw_fd(), libc::STDERR_FILENO];
    let pid = match pidref_safe_fork_full("(sd-sysupdate)", Some(stdio), &mut [], FORK_FLAGS)? {
        ForkResult::Parent(pid) => pid,
        ForkResult::Child(_) => job_child(&p, target, id, &m.notify_socket_path),
    };
    let child = KillOnDrop {
        pidref: pid.clone(),
        signal: libc::SIGKILL,
    };
    log_info!("Started job {id} with worker PID {}", pid.pid);
    add_child(m, pid, Rc::new(move |m, _, si| job_on_exit(m, id, si)))
        .map_err(|e| log_error_errno!(e, "Failed to add child process to event loop"))?;

    if requires_busy {
        target.busy.set(true);
    }
    let j = Job {
        target: Rc::clone(target),
        id,
        object_path: format!("{PATH}/_{id}"),
        job_type: p.job_type,
        offline: p.offline,
        version: p.version,
        progress_percent: 0,
        child,
        stdout: stdout.into(),
        status_errno: 0,
        n_cancelled: 0,
        detach: p.detach,
        dbus_msg: Some((msg.clone(), p.complete)),
    };
    m.jobs.insert(id, j);
    Ok(())
}

fn job_id(o: &Object) -> Result<u64> {
    match o {
        Object::Job(id) => Ok(*id),
        // Never happens, since the table is only used for jobs.
        Object::Manager | Object::Target(_) => Err(Errno::ENXIO),
    }
}

fn job_method_cancel(m: &mut Manager, o: &Object, msg: &Message) -> BusResult {
    let id = job_id(o)?;
    let j = m.jobs.get(&id).ok_or(Errno::ENXIO)?;
    let action = match j.job_type {
        JobType::List | JobType::Describe | JobType::CheckNew => {
            Some("org.freedesktop.sysupdate1.cancel-check")
        }
        JobType::Acquire | JobType::Install if j.version.is_some() => {
            Some("org.freedesktop.sysupdate1.cancel-update-to-version")
        }
        JobType::Acquire | JobType::Install => Some("org.freedesktop.sysupdate1.cancel-update"),
        JobType::Vacuum => Some("org.freedesktop.sysupdate1.cancel-vacuum"),
        JobType::DescribeFeature => None,
    };
    if let Some(action) = action
        && !bus_verify_polkit_async(m, msg, action, &[])?
    {
        // Polkit will call us back.
        return Ok(());
    }

    let j = m.jobs.get_mut(&id).ok_or(Errno::ENXIO)?;
    let signal = if j.n_cancelled < 3 {
        libc::SIGTERM
    } else {
        libc::SIGKILL
    };
    pidref_kill(&j.child.pidref, signal)?;
    j.n_cancelled += 1;
    Ok(msg.reply_method_return(&())?)
}

const PATH: &str = "/org/freedesktop/sysupdate1/job";

fn job_object_find(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Option<Object>> {
    Ok(c.path
        .strip_prefix(PATH)
        .and_then(|p| p.strip_prefix("/_"))
        .and_then(|p| safe_atou64(p).ok())
        .filter(|id| m.jobs.contains_key(id))
        .map(Object::Job))
}

fn job_node_enumerator(m: &mut Manager, _: &ObjectContext<'_>) -> BusResult<Vec<String>> {
    Ok(m.jobs.values().map(|j| j.object_path.clone()).collect())
}

macro_rules! property {
    ($name:literal, $signature:literal, |$j:ident| $value:expr, $flags:expr) => {
        Vtable::property(
            $name,
            $signature,
            |m, o, reply| {
                let $j = m.jobs.get(&job_id(o)?).ok_or(Errno::ENXIO)?;
                Ok(reply.append(&$value)?)
            },
            $flags,
        )
    };
}

static JOB_VTABLE: Vtable<Manager, Object> = Vtable::new(
    0,
    &[
        property!("Id", "t", |j| j.id, SD_BUS_VTABLE_PROPERTY_CONST),
        property!(
            "Type",
            "s",
            |j| j.job_type.as_str(),
            SD_BUS_VTABLE_PROPERTY_CONST
        ),
        property!("Offline", "b", |j| j.offline, SD_BUS_VTABLE_PROPERTY_CONST),
        property!(
            "Progress",
            "u",
            |j| j.progress_percent,
            SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE
        ),
        Vtable::method(
            "Cancel",
            &[],
            &[],
            job_method_cancel,
            SD_BUS_VTABLE_UNPRIVILEGED,
        ),
    ],
);

pub const JOB_OBJECT: BusObjectImplementation<Manager, Object> = BusObjectImplementation {
    fallback_vtables: &[(&JOB_VTABLE, job_object_find)],
    node_enumerator: Some(job_node_enumerator),
    ..BusObjectImplementation::new(PATH, "org.freedesktop.sysupdate1.Job")
};
