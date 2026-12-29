//! `src/systemctl/systemctl-start-unit.c`: everything that is a job for units.

use sd_basic::ansi_color::{ansi_highlight_red, ansi_normal};
use sd_basic::fork_notify::journal_fork;
use sd_basic::special::*;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno_field, log_error, log_error_errno,
    log_error_errno_field, log_info, log_notice, log_warning,
};
use sd_bus::names::*;
use sd_bus::{Bus, Error, Message, ObjectPath};
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_bus_shared::bus_util::{BusTransport, bus_log_parse_error};
use sd_bus_shared::bus_wait_for_jobs::*;
use sd_bus_shared::bus_wait_for_units::*;
use sd_shared::log_error_synthetic;

use crate::systemctl::{Action, Context};
use crate::util::*;

/// Verbs, the methods for a single unit, and the job types for EnqueueUnitJob().
const UNIT_ACTIONS: &[(&str, &str, &str)] = &[
    ("start", "StartUnit", "start"),
    ("stop", "StopUnit", "stop"),
    ("condstop", "StopUnit", "stop"),
    ("reload", "ReloadUnit", "reload"),
    ("restart", "RestartUnit", "restart"),
    ("try-restart", "TryRestartUnit", "try-restart"),
    ("condrestart", "TryRestartUnit", "try-restart"),
    (
        "reload-or-restart",
        "ReloadOrRestartUnit",
        "reload-or-restart",
    ),
    (
        "try-reload-or-restart",
        "ReloadOrTryRestartUnit",
        "reload-or-try-restart",
    ),
    (
        "reload-or-try-restart",
        "ReloadOrTryRestartUnit",
        "reload-or-try-restart",
    ),
    (
        "condreload",
        "ReloadOrTryRestartUnit",
        "reload-or-try-restart",
    ),
    (
        "force-reload",
        "ReloadOrTryRestartUnit",
        "reload-or-try-restart",
    ),
];

pub struct ActionMetadata {
    /// `None` if only logind can do it.
    pub target: Option<&'static str>,
    pub verb: &'static str,
    pub mode: &'static str,
}

const ACTION_TABLE: &[(Action, Option<&str>, &str, &str)] = &[
    (
        Action::Halt,
        Some(SPECIAL_HALT_TARGET),
        "halt",
        "replace-irreversibly",
    ),
    (
        Action::Poweroff,
        Some(SPECIAL_POWEROFF_TARGET),
        "poweroff",
        "replace-irreversibly",
    ),
    (
        Action::Reboot,
        Some(SPECIAL_REBOOT_TARGET),
        "reboot",
        "replace-irreversibly",
    ),
    (
        Action::Kexec,
        Some(SPECIAL_KEXEC_TARGET),
        "kexec",
        "replace-irreversibly",
    ),
    (
        Action::SoftReboot,
        Some(SPECIAL_SOFT_REBOOT_TARGET),
        "soft-reboot",
        "replace-irreversibly",
    ),
    (
        Action::Rescue,
        Some(SPECIAL_RESCUE_TARGET),
        "rescue",
        "isolate",
    ),
    (
        Action::Emergency,
        Some(SPECIAL_EMERGENCY_TARGET),
        "emergency",
        "isolate",
    ),
    (
        Action::Default,
        Some(SPECIAL_DEFAULT_TARGET),
        "default",
        "isolate",
    ),
    (
        Action::Exit,
        Some(SPECIAL_EXIT_TARGET),
        "exit",
        "replace-irreversibly",
    ),
    (
        Action::Suspend,
        Some(SPECIAL_SUSPEND_TARGET),
        "suspend",
        "replace-irreversibly",
    ),
    (
        Action::Hibernate,
        Some(SPECIAL_HIBERNATE_TARGET),
        "hibernate",
        "replace-irreversibly",
    ),
    (
        Action::HybridSleep,
        Some(SPECIAL_HYBRID_SLEEP_TARGET),
        "hybrid-sleep",
        "replace-irreversibly",
    ),
    (
        Action::SuspendThenHibernate,
        Some(SPECIAL_SUSPEND_THEN_HIBERNATE_TARGET),
        "suspend-then-hibernate",
        "replace-irreversibly",
    ),
    (Action::Sleep, None, "sleep", ""),
];

/// `None` for actions that are not about the state of the system.
pub fn action_metadata(action: Action) -> Option<ActionMetadata> {
    let (_, target, verb, mode) = ACTION_TABLE.iter().find(|(a, ..)| *a == action)?;
    Some(ActionMetadata {
        target: *target,
        verb,
        mode,
    })
}

pub fn verb_to_action(verb: &str) -> Option<Action> {
    ACTION_TABLE
        .iter()
        .find(|(_, _, v, _)| *v == verb)
        .map(|(a, ..)| *a)
}

/// What to wait for.
struct Waiters {
    jobs: Option<BusWaitForJobs>,
    units: Option<BusWaitForUnits>,
}

impl Waiters {
    fn add(&mut self, bus: &Bus, c: &Context, name: &str, path: &str) -> Result {
        if need_daemon_reload(bus, name) {
            warn_unit_file_changed(c, name);
        }
        if let Some(w) = &mut self.jobs {
            log_debug!("Adding {path} to the set");
            bus_wait_for_jobs_add(w, path);
        }
        if let Some(wu) = &mut self.units {
            let flags = BusWaitForUnitsFlags::INACTIVE | BusWaitForUnitsFlags::NO_JOB;
            bus_wait_for_units_add_unit(wu, name, flags, None)
                .map_err(|e| log_error_errno!(e, "Failed to watch unit {name}"))?;
        }
        Ok(())
    }
}

type Job<'a> = (u32, ObjectPath<'a>, &'a str, ObjectPath<'a>, &'a str);

/// Logs the jobs that EnqueueUnitJob() replies, and returns the path of the one for the unit.
fn show_transaction(reply: &Message) -> Result<String> {
    let (id, path, u, _, jt) = reply.read_args::<Job>().map_err(bus_log_parse_error)?;
    log_info!("Enqueued anchor job {id} {u}/{jt}.");
    for (id, _, u, _, jt) in reply.read::<Vec<Job>>().map_err(bus_log_parse_error)? {
        log_info!("Enqueued auxiliary job {id} {u}/{jt}.");
    }
    Ok(path.into())
}

/// What went wrong, after it was logged.
enum StartError {
    Bus(Error),
    Other(Errno),
}

impl From<Errno> for StartError {
    fn from(e: Errno) -> Self {
        Self::Other(e)
    }
}

/// How to have a unit started, or whatever else is to happen.
#[derive(Clone, Copy)]
struct JobSpec<'a> {
    method: &'a str,
    job_type: &'a str,
    mode: &'a str,
}

fn start_unit_one(
    c: &Context,
    bus: &Bus,
    job: JobSpec<'_>,
    name: &str,
    w: &mut Waiters,
) -> std::result::Result<(), StartError> {
    let JobSpec {
        method,
        job_type,
        mode,
    } = job;
    log_debug!(
        "{} dbus call org.freedesktop.systemd1.Manager {method}({name}, {mode})",
        if c.dry_run {
            "Would execute"
        } else {
            "Executing"
        }
    );
    if c.dry_run {
        return Ok(());
    }

    let mut path = None;
    if c.show_transaction {
        match bus_call_method(
            bus,
            &BUS_SYSTEMD_MGR,
            "EnqueueUnitJob",
            &(name, job_type, mode),
        ) {
            Ok(reply) => path = Some(show_transaction(&reply)?),
            Err(e) if e.has_name(SD_BUS_ERROR_UNKNOWN_METHOD) => {
                log_notice!(
                    "--show-transaction not supported by this service manager, proceeding without."
                );
            }
            Err(e) => return start_unit_failed(c, job, name, e),
        }
    }
    let path = match path {
        Some(path) => path,
        None => match bus_call_method(bus, &BUS_SYSTEMD_MGR, method, &(name, mode)) {
            Ok(reply) => reply
                .read::<ObjectPath>()
                .map_err(bus_log_parse_error)?
                .into(),
            Err(e) => return start_unit_failed(c, job, name, e),
        },
    };
    Ok(w.add(bus, c, name, &path)?)
}

fn start_unit_failed(
    c: &Context,
    job: JobSpec<'_>,
    name: &str,
    e: Error,
) -> std::result::Result<(), StartError> {
    // The legacy commands can always do it in another way.
    if c.action != Action::Systemctl {
        return Err(StartError::Bus(e));
    }

    let job_type = job.job_type;
    if e.has_name(BUS_ERROR_UNIT_MASKED) && ignores_masked(job.method) {
        log_debug_errno_field!(e, "Failed to {job_type} {name}, ignoring: {e}");
        return Ok(());
    }

    log_error_errno_field!(e, "Failed to {job_type} {name}: {e}");
    if !e.has_names(&[
        BUS_ERROR_NO_SUCH_UNIT,
        BUS_ERROR_UNIT_MASKED,
        BUS_ERROR_JOB_TYPE_NOT_APPLICABLE,
    ]) {
        log_error!(
            "See {} logs and 'systemctl{} status{} {name}' for details.",
            c.runtime_scope,
            c.user_option(),
            if name.starts_with('-') { " --" } else { "" }
        );
    }
    Err(StartError::Bus(e))
}

/// The try-* verbs have nothing to do for masked units.
fn ignores_masked(method: &str) -> bool {
    matches!(method, "TryRestartUnit" | "ReloadOrTryRestartUnit")
}

/// A single transaction for all units, so that they are ordered no matter how the command line is.
/// Returns those that are being stopped. Errors of the call itself are not logged.
fn start_units_one_transaction(
    c: &Context,
    bus: &Bus,
    names: &[String],
    job: JobSpec<'_>,
    w: &mut Waiters,
) -> std::result::Result<Vec<String>, StartError> {
    let JobSpec { job_type, mode, .. } = job;
    log_debug!(
        "Executing dbus call org.freedesktop.systemd1.Manager EnqueueUnitJobMany({job_type}, {mode}) for {} units",
        names.len()
    );
    let reply = bus_call_method(
        bus,
        &BUS_SYSTEMD_MGR,
        "EnqueueUnitJobMany",
        &(names, job_type, mode, 0u64),
    )
    .map_err(StartError::Bus)?;

    let mut stopped_units = vec![];
    for (id, path, unit_id, _, jt) in reply.read::<Vec<Job>>().map_err(bus_log_parse_error)? {
        log_debug!("Enqueued job {id} for {unit_id}/{jt} as {path}");
        w.add(bus, c, unit_id, &path)?;
        // Units that are inactive already do not get a stop job, and need no warning later.
        if jt == "stop" {
            stopped_units.push(unit_id.to_owned());
        }
    }
    Ok(stopped_units)
}

fn enqueue_marked_jobs(c: &Context, bus: &Bus, w: &mut Waiters) -> Result {
    log_debug!(
        "{} dbus call org.freedesktop.systemd1.Manager EnqueueMarkedJobs()",
        if c.dry_run {
            "Would execute"
        } else {
            "Executing"
        }
    );
    if c.dry_run {
        return Ok(());
    }
    let reply = bus_call_method(bus, &BUS_SYSTEMD_MGR, "EnqueueMarkedJobs", &())
        .map_err(|e| log_error_errno_field!(e.errno(), "Failed to start jobs: {e}"))?;
    let paths = reply.read_strv().map_err(bus_log_parse_error)?;
    if let Some(w) = &mut w.jobs {
        for path in paths {
            log_debug!("Adding {path} to the set");
            bus_wait_for_jobs_add(w, path);
        }
    }
    Ok(())
}

/// The options that lead to the same manager, for hints.
fn make_extra_args(c: &Context) -> Vec<&str> {
    let mut extra_args = vec![];
    if !c.is_system() {
        extra_args.push("--user");
    }
    let option = match c.transport {
        BusTransport::Remote => "-H",
        BusTransport::Machine => "-M",
        BusTransport::Capsule => "-C",
        BusTransport::Local => return extra_args,
    };
    extra_args.push(option);
    extra_args.extend(c.host.as_deref());
    extra_args
}

/// Starts all units. Returns the first failure, and the units that were stopped.
fn start_units(
    c: &Context,
    bus: &Bus,
    names: &[String],
    job: JobSpec<'_>,
    w: &mut Waiters,
) -> (Result<i32>, Vec<String>) {
    let is_stop = job.method == "StopUnit";

    if c.action == Action::Systemctl
        && names.len() > 1
        && !c.show_transaction
        && !c.dry_run
        && job.mode != "isolate"
    {
        match start_units_one_transaction(c, bus, names, job, w) {
            Ok(stopped_units) => {
                return (
                    Ok(libc::EXIT_SUCCESS),
                    if is_stop { stopped_units } else { vec![] },
                );
            }
            Err(StartError::Bus(e))
                if e.has_names(&[SD_BUS_ERROR_UNKNOWN_METHOD, SD_BUS_ERROR_INVALID_ARGS]) =>
            {
                log_debug_errno_field!(
                    e,
                    "EnqueueUnitJobMany() unavailable or unsupported ({e}), falling back to per-unit calls."
                );
            }
            Err(StartError::Bus(e))
                if e.has_name(BUS_ERROR_UNIT_MASKED) && ignores_masked(job.method) =>
            {
                log_debug_errno_field!(
                    e,
                    "Batched {} aborted due to masked unit ({e}), falling back to per-unit calls.",
                    job.method
                );
            }
            Err(StartError::Bus(e)) => {
                log_error_errno_field!(e, "Failed to enqueue jobs: {e}");
                return (translate_bus_error_to_exit_status(&e), vec![]);
            }
            Err(StartError::Other(e)) => {
                log_error_errno!(e, "Failed to enqueue jobs");
                return (Err(e), vec![]);
            }
        }
    }

    let (mut ret, mut stopped_units) = (Ok(libc::EXIT_SUCCESS), vec![]);
    for name in names {
        match start_unit_one(c, bus, job, name, w) {
            Ok(()) if is_stop => stopped_units.push(name.clone()),
            Ok(()) => {}
            Err(e) if ret == Ok(libc::EXIT_SUCCESS) => {
                ret = match e {
                    StartError::Bus(e) => translate_bus_error_to_exit_status(&e),
                    StartError::Other(e) => Err(e),
                };
            }
            Err(_) => {}
        }
    }
    (ret, stopped_units)
}

/// For the legacy commands `args` may be empty.
pub fn verb_start(args: &[String], _data: usize, c: &mut Context) -> Result<i32> {
    let verb = args.first().map_or("", String::as_str);
    if c.wait && !matches!(verb, "start" | "restart") {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "--wait may only be used with the 'start' or 'restart' commands."
        ));
    }

    // Units can only be referenced on the bus, since the manager has to notice when we are gone.
    let bus = c.acquire_bus(if c.wait {
        BusFocus::Full
    } else {
        BusFocus::Manager
    })?;
    c.ask_password_agent_open_maybe();
    c.polkit_agent_open_maybe();

    // Either something like "reboot", or a verb for units.
    let action = if c.action == Action::Systemctl {
        verb_to_action(verb)
    } else {
        Some(c.action)
    };
    let mut marked = false;
    let (job, names) = if let Some(metadata) = action.and_then(action_metadata) {
        let job = JobSpec {
            method: "StartUnit",
            job_type: "start",
            mode: metadata.mode,
        };
        (
            job,
            vec![metadata.target.ok_or(Errno::EOPNOTSUPP)?.to_owned()],
        )
    } else if verb == "enqueue-marked" || c.marked {
        if c.show_transaction {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "--show-transaction is not supported for enqueue-marked."
            ));
        }
        if c.marked {
            log_warning!("--marked is deprecated. Please use 'systemctl enqueue-marked' instead.");
        }
        marked = true;
        (
            JobSpec {
                method: "",
                job_type: "",
                mode: "",
            },
            vec![],
        )
    } else {
        let (job, suffix) = if verb == "isolate" {
            (
                JobSpec {
                    method: "StartUnit",
                    job_type: "start",
                    mode: "isolate",
                },
                Some(".target"),
            )
        } else {
            let (_, method, job_type) = UNIT_ACTIONS
                .iter()
                .find(|(v, ..)| *v == verb)
                .unwrap_or(&("", "StartUnit", "start"));
            (
                JobSpec {
                    method,
                    job_type,
                    mode: c.job_mode(),
                },
                None,
            )
        };
        let (names, expanded) =
            expand_unit_names(c, &bus, args.get(1..).unwrap_or_default(), suffix)
                .map_err(|e| log_error_errno!(e, "Failed to expand names"))?;
        if !c.all && expanded && job.job_type == "start" && !c.quiet {
            log_warning!(
                "Warning: {}systemctl start called with a glob pattern.{}",
                ansi_highlight_red(),
                ansi_normal()
            );
            log_notice!(
                "Hint: unit globs expand to loaded units, so start will usually have no effect.\n\
                 \x20     Passing --all will also load units which are pulled in by other units.\n\
                 \x20     See systemctl(1) for more details."
            );
        }
        (job, names)
    };

    let jobs = if c.no_block {
        None
    } else {
        Some(bus_wait_for_jobs_new(&bus).map_err(|e| log_error_errno!(e, "Could not watch jobs"))?)
    };
    let mut w = Waiters {
        jobs,
        units: c.wait.then(|| bus_wait_for_units_new(&bus)),
    };

    // The journal is shown as long as this lives.
    let mut _journal = None;
    let (mut ret, stopped_units) = if marked {
        (
            enqueue_marked_jobs(c, &bus, &mut w).map(|()| libc::EXIT_SUCCESS),
            vec![],
        )
    } else {
        if c.verbose {
            _journal = journal_fork(c.runtime_scope, &names, Some(c.output.as_str()))
                .ok()
                .flatten();
        }
        start_units(c, &bus, &names, job, &mut w)
    };

    if let Some(jobs) = &mut w.jobs {
        let mut flags = WaitJobsFlags::empty();
        flags.set(WaitJobsFlags::LOG_ERROR, !c.quiet);
        flags.set(WaitJobsFlags::LOG_SUCCESS, c.show_transaction);
        // What happens to the units while the jobs run must not get lost.
        let units = &mut w.units;
        bus_wait_for_jobs_full(jobs, flags, &make_extra_args(c), &mut |m| {
            if let Some(units) = units {
                units.process_message(m);
            }
        })?;

        if !c.quiet && !c.no_warn {
            for unit in &stopped_units {
                warn_triggering_units(&bus, unit, "Stopping", true);
            }
        }
    }

    if let Some(units) = &mut w.units {
        let r = bus_wait_for_units_run(units)
            .map_err(|e| log_error_errno!(e, "Failed to wait for units"))?;
        if r == BusWaitForUnitsState::Failure && ret == Ok(libc::EXIT_SUCCESS) {
            ret = Ok(libc::EXIT_FAILURE);
        }
    }
    ret
}
