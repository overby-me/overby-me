//! `src/shared/bus-wait-for-jobs.c`: waits until the jobs that the service manager enqueued for us are
//! done, and tells what became of them.

use std::collections::HashSet;

use sd_basic::escape::{ShellEscapeFlags, shell_maybe_quote};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO};
use sd_basic::time::USEC_INFINITY;
use sd_basic::unit_def::unit_dbus_path_from_name;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full, log_warning};
use sd_bus::{Bus, MatchRule, Message, Processed};
use sd_shared::log_full_synthetic;

use crate::bus_locator::{
    BUS_SYSTEMD_MGR, BusLocator, bus_get_property_value, bus_match_signal_async,
};
use crate::bus_util::{bus_log_parse_error, bus_maybe_exit_on_disconnect, is_disconnected};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct WaitJobsFlags: u32 {
        const LOG_ERROR = 1 << 0;
        const LOG_SUCCESS = 1 << 1;
    }
}

/// It has to exist before a job is enqueued, or else it misses that the job is done already.
pub struct BusWaitForJobs {
    bus: Bus,
    job_removed: MatchRule,
    /// The jobs to wait for, as object paths.
    jobs: HashSet<String>,
    /// The unit and the result of the last job that was done.
    done: Option<(Option<String>, Option<String>)>,
}

pub fn bus_wait_for_jobs_new(bus: &Bus) -> Result<BusWaitForJobs> {
    Ok(BusWaitForJobs {
        bus: bus.clone(),
        job_removed: bus_match_signal_async(bus, &BUS_SYSTEMD_MGR, "JobRemoved")?,
        jobs: HashSet::new(),
        done: None,
    })
}

impl BusWaitForJobs {
    /// To be called with every message that comes in while there are jobs. Returns whether it was
    /// about one of them.
    pub fn process_message(&mut self, m: &Message) -> bool {
        if !self.job_removed.matches(m) {
            return false;
        }
        let (_, path, unit, result) = match m.read_args::<(u32, sd_bus::ObjectPath, &str, &str)>() {
            Ok(v) => v,
            Err(e) => {
                bus_log_parse_error(e);
                return false;
            }
        };
        if !self.jobs.remove(path.as_str()) {
            return false;
        }
        let nonempty = |s: &str| (!s.is_empty()).then(|| s.to_owned());
        self.done = Some((nonempty(unit), nonempty(result)));
        true
    }

    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }
}

fn bus_job_get_service_result(bus: &Bus, name: &str) -> Result<String> {
    if !name.ends_with(".service") {
        return Err(Errno::EINVAL);
    }
    let locator = BusLocator {
        path: &unit_dbus_path_from_name(name),
        interface: "org.freedesktop.systemd1.Service",
        ..BUS_SYSTEMD_MGR
    };
    Ok(bus_get_property_value(bus, &locator, "Result")?)
}

fn log_job_error_with_service_result(
    service: &str,
    result: Option<&str>,
    quiet: bool,
    extra_args: &[&str],
) -> Errno {
    const EXPLANATIONS: &[(&str, Errno, &str)] = &[
        (
            "resources",
            Errno::EMFILE,
            "of unavailable resources or another system error",
        ),
        (
            "protocol",
            Errno::EPROTONOSUPPORT,
            "the service did not take the steps required by its unit configuration",
        ),
        ("timeout", Errno::ETIMEDOUT, "a timeout was exceeded"),
        (
            "exit-code",
            Errno::EBADE,
            "the control process exited with error code",
        ),
        (
            "signal",
            Errno::ENOTRECOVERABLE,
            "a fatal signal was delivered to the control process",
        ),
        (
            "core-dump",
            Errno::ECONNABORTED,
            "a fatal signal was delivered causing the control process to dump core",
        ),
        (
            "watchdog",
            Errno::ECONNRESET,
            "the service failed to send watchdog ping",
        ),
        (
            "start-limit-hit",
            Errno::EBUSY,
            "start of the service was attempted too often",
        ),
        (
            "oom-kill",
            Errno::ENOMEM,
            "of an out-of-memory (OOM) situation",
        ),
    ];

    let quoted = shell_maybe_quote(service, ShellEscapeFlags::empty());
    let args: String = extra_args.iter().map(|a| format!(" {a}")).collect();
    let (systemctl, journalctl) = (format!("systemctl{args}"), format!("journalctl{args}"));

    let (errno, reason) = EXPLANATIONS
        .iter()
        .find(|(r, ..)| result == Some(r))
        .map_or((Errno::ENOMEDIUM, String::new()), |(_, e, reason)| {
            (*e, format!(" because {reason}"))
        });
    let r = log_full_synthetic!(
        if quiet { LOG_DEBUG } else { LOG_ERR },
        errno,
        "Job for {service} failed{reason}.\n\
         See \"{systemctl} status {quoted}\" and \"{journalctl} -xeu {quoted}\" for details.\n"
    );

    if result == Some("start-limit-hit") {
        log_full!(
            if quiet { LOG_DEBUG } else { LOG_INFO },
            "To force a start use \"{systemctl} reset-failed {quoted}\"\n\
             followed by \"{systemctl} start {quoted}\" again."
        );
    }
    r
}

fn check_wait_response(
    bus: &Bus,
    name: &str,
    result: &str,
    flags: WaitJobsFlags,
    extra_args: &[&str],
) -> Result {
    let success = if flags.contains(WaitJobsFlags::LOG_SUCCESS) {
        LOG_INFO
    } else {
        LOG_DEBUG
    };
    let priority = if flags.contains(WaitJobsFlags::LOG_ERROR) {
        LOG_ERR
    } else {
        LOG_DEBUG
    };

    let (errno, message) = match result {
        "done" => {
            log_full!(success, "Job for {name} finished.");
            return Ok(());
        }
        "skipped" => {
            log_full!(success, "Job for {name} was skipped.");
            return Ok(());
        }
        "canceled" => (Errno::ECANCELED, format!("Job for {name} canceled.")),
        "timeout" => (Errno::ETIME, format!("Job for {name} timed out.")),
        "dependency" => (
            Errno::EIO,
            format!("A dependency job for {name} failed. See 'journalctl -xe' for details."),
        ),
        "invalid" => (
            Errno::ENOEXEC,
            format!("{name} is not active, cannot reload."),
        ),
        "assert" => (
            Errno::EPROTO,
            format!("Assertion failed on job for {name}."),
        ),
        "unsupported" => (
            Errno::EOPNOTSUPP,
            format!("Operation on or unit type of {name} not supported on this system."),
        ),
        "collected" => (
            Errno::ECANCELED,
            format!("Queued job for {name} was garbage collected."),
        ),
        "once" => (
            Errno::ESTALE,
            format!("Unit {name} was started already once and can't be started again."),
        ),
        "frozen" => (
            Errno::EDEADLK,
            format!("Cannot perform operation on frozen unit {name}."),
        ),
        "concurrency" => (
            Errno::ETOOMANYREFS,
            format!("Concurrency limit of a slice unit {name} is contained in has been reached."),
        ),
        _ => {
            if result != "failed" {
                log_debug!(
                    "Unexpected job result '{result}' for unit '{name}', assuming server side newer than us."
                );
            }
            if name.ends_with(".service") {
                let service_result = bus_job_get_service_result(bus, name)
                    .map_err(|e| {
                        log_debug_errno!(
                            e,
                            "Failed to get Result property of unit {name}, ignoring"
                        )
                    })
                    .ok();
                return Err(log_job_error_with_service_result(
                    name,
                    service_result.as_deref(),
                    !flags.contains(WaitJobsFlags::LOG_ERROR),
                    extra_args,
                ));
            }
            (
                Errno::ENOMEDIUM,
                "Job failed. See \"journalctl -xe\" for details.".into(),
            )
        }
    };
    Err(log_full_synthetic!(priority, errno, "{message}"))
}

/// Waits for all jobs and returns the first error. `extra_args` go into the hints what commands to
/// use, e.g. `--user`. Messages that are about something else are lost.
pub fn bus_wait_for_jobs(
    d: &mut BusWaitForJobs,
    flags: WaitJobsFlags,
    extra_args: &[&str],
) -> Result {
    bus_wait_for_jobs_full(d, flags, extra_args, &mut |_| ())
}

/// For somebody who waits for something else on the same connection, `others` gets each message too.
pub fn bus_wait_for_jobs_full(
    d: &mut BusWaitForJobs,
    flags: WaitJobsFlags,
    extra_args: &[&str],
    others: &mut dyn FnMut(&Message),
) -> Result {
    let mut r = Ok(());

    while !d.jobs.is_empty() {
        let message = loop {
            match d.bus.process() {
                Ok(Processed::Message(m)) => break Some(m),
                Ok(Processed::Progress) => break None,
                Ok(Processed::Idle) => {
                    if let Err(e) = d.bus.wait(USEC_INFINITY) {
                        return Err(log_error_errno!(e, "Failed to wait for response"));
                    }
                }
                Err(e) => return Err(log_error_errno!(e, "Failed to wait for response")),
            }
        };
        let Some(m) = message else { continue };

        if is_disconnected(&m) {
            log_warning!("D-Bus connection terminated while waiting for jobs.");
            others(&m);
            d.bus.close();
            bus_maybe_exit_on_disconnect(&d.bus);
            continue;
        }
        d.process_message(&m);
        others(&m);

        if let Some((Some(name), Some(result))) = d.done.take() {
            let q = check_wait_response(&d.bus, &name, &result, flags, extra_args);
            // The first error is most likely to be meaningful.
            r = r.and(q);
            match q {
                Ok(()) => log_debug!("Got result {result}/Success for job {name}."),
                Err(e) => log_debug!(
                    "Got result {result}/{} for job {name}.",
                    sd_basic::errno::strerror(e)
                ),
            }
        }
    }
    r
}

pub fn bus_wait_for_jobs_add(d: &mut BusWaitForJobs, path: &str) {
    d.jobs.insert(path.into());
}

pub fn bus_wait_for_jobs_one(
    d: &mut BusWaitForJobs,
    path: &str,
    flags: WaitJobsFlags,
    extra_args: &[&str],
) -> Result {
    bus_wait_for_jobs_add(d, path);
    bus_wait_for_jobs(d, flags, extra_args)
}
