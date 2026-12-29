//! Enqueuing jobs and running them.

use indexmap::IndexSet;
use sd_basic::log::LogContext;
use sd_basic::parse_util::safe_atou;
use sd_basic::unit_def::JobMode;
use sd_basic::{Errno, Result, log_debug_errno_field, log_warning_errno, log_warning_errno_field};
use sd_bus::Error;
use sd_bus::names::{
    BUS_ERROR_NO_ISOLATION, SD_BUS_ERROR_INVALID_ARGS, SD_BUS_ERROR_NOT_SUPPORTED,
};
use sd_event::Enabled;

use super::status::{manager_watch_idle_pipe, manager_watch_jobs_in_progress};
use super::units::manager_load_unit;
use super::{BusResult, Manager};
use crate::job::{
    JobIdx, JobResult, JobType, job_finish_and_invalidate, job_run_and_invalidate,
    job_type_collapse,
};
use crate::transaction::{Transaction, TransactionAddFlags};
use crate::unit::{UnitIdx, unit_compare_priority, unit_queue_job_check_and_mangle_type};

fn refuse(message: &str) -> BusResult {
    Err(Error::new(SD_BUS_ERROR_INVALID_ARGS, message))
}

fn transaction_new(m: &mut Manager, mode: JobMode) -> (Transaction, LogContext) {
    m.last_transaction_id += 1;
    let tr = Transaction::new(mode == JobMode::ReplaceIrreversibly, m.last_transaction_id);
    let context = LogContext::push(vec![format!("TRANSACTION_ID={}", tr.id).into_bytes()]);
    (tr, context)
}

fn anchor_flags(mode: JobMode, extra_flags: TransactionAddFlags) -> TransactionAddFlags {
    use TransactionAddFlags as F;

    let by_mode = match mode {
        JobMode::IgnoreDependencies => F::IGNORE_REQUIREMENTS | F::IGNORE_ORDER,
        JobMode::IgnoreRequirements => F::IGNORE_REQUIREMENTS,
        JobMode::RestartDependencies => F::PROPAGATE_START_AS_RESTART,
        _ => F::empty(),
    };
    F::MATTERS | by_mode | extra_flags
}

fn fill_transaction(
    m: &mut Manager,
    tr: &mut Transaction,
    kind: JobType,
    names: &[String],
    reload_if_possible: bool,
    mode: JobMode,
    extra_flags: TransactionAddFlags,
) -> BusResult {
    for name in names {
        let u = manager_load_unit(m, Some(name), None)?;
        if mode == JobMode::Isolate && !m[u].allow_isolate {
            return Err(Error::new(
                BUS_ERROR_NO_ISOLATION,
                format!("Operation refused, unit {} may not be isolated.", m[u].id),
            ));
        }

        let mut t = kind;
        unit_queue_job_check_and_mangle_type(m, u, &mut t, reload_if_possible)?;
        let merged_type = job_type_collapse(m, t, u);
        log_unit_debug!(
            m,
            u,
            "Trying to enqueue job {}/{merged_type}/{mode}",
            m[u].id
        );
        tr.add_job_and_dependencies(m, merged_type, u, None, anchor_flags(mode, extra_flags))?;

        if mode == JobMode::Triggering {
            tr.add_triggering_jobs(m, u);
        }
    }
    if mode == JobMode::Isolate {
        tr.add_isolate_jobs(m);
    }
    Ok(())
}

/// One transaction for all names. Returns the requested jobs.
pub fn manager_add_jobs(
    m: &mut Manager,
    kind: JobType,
    names: &[String],
    reload_if_possible: bool,
    mode: JobMode,
    extra_flags: TransactionAddFlags,
    affected_jobs: Option<&mut IndexSet<JobIdx>>,
) -> BusResult<IndexSet<JobIdx>> {
    debug_assert!(!names.is_empty(), "a transaction without units");

    if mode == JobMode::Isolate && kind != JobType::Start {
        refuse("Isolate is only valid for start.")?;
    }
    if mode == JobMode::Triggering && kind != JobType::Stop {
        refuse("--job-mode=triggering is only valid for stop.")?;
    }
    if mode == JobMode::RestartDependencies && kind != JobType::Start {
        refuse("--job-mode=restart-dependencies is only valid for start.")?;
    }
    if mode == JobMode::Isolate && names.len() > 1 {
        return Err(Error::new(
            SD_BUS_ERROR_NOT_SUPPORTED,
            "Isolating more than one unit is not supported.",
        ));
    }

    let (mut tr, _context) = transaction_new(m, mode);
    if let Err(e) = fill_transaction(
        m,
        &mut tr,
        kind,
        names,
        reload_if_possible,
        mode,
        extra_flags,
    )
    .and_then(|()| tr.activate(m, mode, affected_jobs))
    {
        tr.abort(m);
        return Err(e);
    }

    for &j in &tr.anchor_jobs {
        let u = m[j].unit;
        log_unit_debug!(
            m,
            u,
            "Enqueued job {}/{} as {}",
            m[u].id,
            m[j].job_type(),
            m[j].id
        );
    }
    Ok(tr.anchor_jobs)
}

pub fn manager_add_job_full(
    m: &mut Manager,
    kind: JobType,
    u: UnitIdx,
    mode: JobMode,
    extra_flags: TransactionAddFlags,
    affected_jobs: Option<&mut IndexSet<JobIdx>>,
) -> BusResult<Option<JobIdx>> {
    if mode == JobMode::Isolate && kind != JobType::Start {
        refuse("Isolate is only valid for start.")?;
    }
    if mode == JobMode::Isolate && !m[u].allow_isolate {
        return Err(Error::new(
            BUS_ERROR_NO_ISOLATION,
            "Operation refused, unit may not be isolated.",
        ));
    }
    if mode == JobMode::Triggering && kind != JobType::Stop {
        refuse("--job-mode=triggering is only valid for stop.")?;
    }
    if mode == JobMode::RestartDependencies && kind != JobType::Start {
        refuse("--job-mode=restart-dependencies is only valid for start.")?;
    }

    let (mut tr, _context) = transaction_new(m, mode);
    log_unit_debug!(m, u, "Trying to enqueue job {}/{kind}/{mode}", m[u].id);
    let kind = job_type_collapse(m, kind, u);

    let r = tr
        .add_job_and_dependencies(m, kind, u, None, anchor_flags(mode, extra_flags))
        .and_then(|()| {
            if mode == JobMode::Isolate {
                tr.add_isolate_jobs(m);
            }
            if mode == JobMode::Triggering {
                tr.add_triggering_jobs(m, u);
            }
            tr.activate(m, mode, affected_jobs)
        });
    if let Err(e) = r {
        tr.abort(m);
        return Err(e);
    }

    debug_assert_eq!(tr.anchor_jobs.len(), 1, "only one job was asked for");
    let anchor = tr.anchor_jobs.first().copied();
    if let Some(j) = anchor {
        log_unit_debug!(m, u, "Enqueued job {}/{kind} as {}", m[u].id, m[j].id);
    }
    Ok(anchor)
}

pub fn manager_add_job(
    m: &mut Manager,
    kind: JobType,
    u: UnitIdx,
    mode: JobMode,
) -> BusResult<Option<JobIdx>> {
    manager_add_job_full(m, kind, u, mode, TransactionAddFlags::empty(), None)
}

pub fn manager_add_job_by_name(
    m: &mut Manager,
    kind: JobType,
    name: &str,
    mode: JobMode,
) -> BusResult<Option<JobIdx>> {
    // Upstream drops the message of an error that comes from loading.
    let u = manager_load_unit(m, Some(name), None).map_err(|e| Error::from(e.errno()))?;
    manager_add_job(m, kind, u, mode)
}

pub(super) fn manager_add_job_by_name_or_warn_with_fallback<'a>(
    m: &mut Manager,
    kind: JobType,
    mut name: &'a str,
    fallback: Option<&'a str>,
    mode: JobMode,
) -> Result<Option<JobIdx>> {
    let mut r = manager_add_job_by_name(m, kind, name, mode);
    if let (Err(e), Some(fallback)) = (&r, fallback)
        && e.errno() == Errno::ENOENT
    {
        log_debug_errno_field!(
            Errno::ENOENT,
            "Failed to enqueue job {name}/{mode}, fallback to {fallback}: {e}"
        );
        name = fallback;
        r = manager_add_job_by_name(m, kind, name, mode);
    }
    r.map_err(|e| {
        log_warning_errno_field!(e, "Failed to enqueue job {name}/{mode}: {e}");
        e.errno()
    })
}

pub fn manager_add_job_by_name_or_warn(
    m: &mut Manager,
    kind: JobType,
    name: &str,
    mode: JobMode,
) -> Result<Option<JobIdx>> {
    manager_add_job_by_name_or_warn_with_fallback(m, kind, name, None, mode)
}

/// Reloads what PropagatesReloadTo= names, without a job for the unit itself.
pub fn manager_propagate_reload(m: &mut Manager, u: UnitIdx, mode: JobMode) -> BusResult {
    debug_assert_ne!(mode, JobMode::Isolate, "a reload does not isolate");

    let (mut tr, _context) = transaction_new(m, mode);
    let flags = TransactionAddFlags::IGNORE_REQUIREMENTS | TransactionAddFlags::IGNORE_ORDER;
    if let Err(e) = tr.add_job_and_dependencies(m, JobType::Nop, u, None, flags) {
        tr.abort(m);
        return Err(e);
    }

    let anchor = tr.anchor_jobs.first().copied();
    let mut flags = TransactionAddFlags::empty();
    flags.set(
        TransactionAddFlags::IGNORE_ORDER,
        mode == JobMode::IgnoreDependencies,
    );
    tr.add_propagate_reload_jobs(m, u, anchor, flags);

    // Nothing but the anchor: spare everybody the signals about it.
    if tr.n_units() <= 1 {
        tr.abort(m);
        return Ok(());
    }
    if let Err(e) = tr.activate(m, mode, None) {
        tr.abort(m);
        return Err(e);
    }
    Ok(())
}

pub fn manager_clear_jobs(m: &mut Manager) {
    // All of them go, so there is no need to recurse.
    while let Some(j) = m.jobs.values().next().copied() {
        job_finish_and_invalidate(m, j, JobResult::Canceled, false, false);
    }
}

pub fn manager_get_job_from_dbus_path(m: &Manager, path: &str) -> Result<JobIdx> {
    let id = path
        .strip_prefix("/org/freedesktop/systemd1/job/")
        .ok_or(Errno::EINVAL)?;
    m.job(safe_atou(id)?).ok_or(Errno::ENOENT)
}

/// The first one of those with the highest priority.
fn run_queue_peek(m: &Manager) -> Option<JobIdx> {
    m.run_queue
        .iter()
        .copied()
        .min_by(|a, b| unit_compare_priority(m, m[*a].unit, m[*b].unit))
}

pub(super) fn manager_dispatch_run_queue(m: &mut Manager) -> Result {
    while let Some(j) = run_queue_peek(m) {
        debug_assert!(m[j].installed, "only installed jobs are queued");
        let _ = job_run_and_invalidate(m, j);
    }
    if m.n_running_jobs > 0 {
        manager_watch_jobs_in_progress(m);
    }
    if m.n_on_console > 0 {
        let _ = manager_watch_idle_pipe(m);
    }
    Ok(())
}

pub fn manager_trigger_run_queue(m: &mut Manager) {
    let Some(source) = m.run_queue_event_source else {
        return;
    };
    let enabled = if m.run_queue.is_empty() {
        Enabled::Off
    } else {
        Enabled::OneShot
    };
    if let Err(e) = m.event.set_enabled(source, enabled) {
        log_warning_errno!(e, "Failed to enable job run queue event source, ignoring");
    }
}
