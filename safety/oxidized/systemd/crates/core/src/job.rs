//! `src/core/job.c`: an operation on a unit that is queued or running.

use std::fmt::Write;
use std::rc::Rc;

use sd_basic::ansi_color::{
    ANSI_HIGHLIGHT, ANSI_HIGHLIGHT_RED, ANSI_HIGHLIGHT_YELLOW, ANSI_NORMAL, ANSI_OK_COLOR,
};
use sd_basic::escape::{ShellEscapeFlags, shell_maybe_quote};
use sd_basic::log::{
    LOG_ERR, LOG_INFO, LOG_NOTICE, LOG_WARNING, log_get_show_color, log_on_console,
};
use sd_basic::sd_messages::{
    SD_MESSAGE_UNIT_FAILED, SD_MESSAGE_UNIT_RELOADED, SD_MESSAGE_UNIT_RELOADING,
    SD_MESSAGE_UNIT_STARTED, SD_MESSAGE_UNIT_STARTING, SD_MESSAGE_UNIT_STOPPED,
    SD_MESSAGE_UNIT_STOPPING,
};
use sd_basic::serialize::{deserialize_usec, serialize_bool, serialize_item, serialize_usec};
use sd_basic::time::{DualTimestamp, USEC_INFINITY, Usec, now, timestamp_is_set, usec_add};
use sd_basic::unit_def::UnitActiveState;
use sd_basic::virt::{Virtualization, detect_container};
use sd_basic::{Errno, Result, log_debug, string_table};
use sd_event::SourceId;

use crate::arena::Idx;
use crate::cgroup::manager_invalidate_startup_units;
use crate::dbus::{BusTrack, bus_track_serialize};
use crate::dbus_job::{bus_job_coldplug_bus_track, bus_job_send_removed_signal};
use crate::emergency_action::{EmergencyActionFlags, emergency_action};
use crate::log_unit::unit_log_level_test;
use crate::manager::{
    Manager, ManagerTimestamp, manager_check_finished, manager_status_printf,
    manager_trigger_run_queue,
};
use crate::unit::{
    ActivationDetails, StatusType, UnitIdx, activation_details_deserialize,
    activation_details_serialize, unit_active_state, unit_add_to_dbus_queue, unit_add_to_gc_queue,
    unit_find_failed_condition, unit_reload, unit_start, unit_start_on_termination_deps,
    unit_status_printf, unit_status_string, unit_stop, unit_submit_to_start_when_upheld_queue,
    unit_submit_to_stop_when_bound_queue, unit_submit_to_stop_when_unneeded_queue,
    unit_trigger_notify, unit_vtable,
};
use crate::unit_dependency_atom::UnitDependencyAtom;
use crate::varlink_job::varlink_job_send_removed_signal;

pub type JobIdx = Idx<Job>;

string_table! {
    /// The order matters to the merging table.
    pub enum JobType {
        /// If the unit cannot be started, wait until it is active.
        Start = "start",
        VerifyActive = "verify-active",
        Stop = "stop",
        Reload = "reload",
        /// Stops first, and then becomes a start job.
        Restart = "restart",
        // The ones above can be merged with each other.
        /// Does nothing. Uses `Unit::nop_job` instead of `Unit::job`.
        Nop = "nop",
        // The ones above can be in a transaction. The ones below are turned
        // into one of them, depending on the state of the unit.
        TryRestart = "try-restart",
        TryReload = "try-reload",
        ReloadOrStart = "reload-or-start",
    }
}

string_table! {
    pub enum JobState {
        Waiting = "waiting",
        Running = "running",
        Finished = "finished",
    }
}

string_table! {
    pub enum JobResult {
        /// Successful, or skipped since a condition does not hold.
        Done = "done",
        /// By a client or a conflicting job.
        Canceled = "canceled",
        Timeout = "timeout",
        Failed = "failed",
        /// A job that this one requires did not end with `Done`.
        Dependency = "dependency",
        /// The unit to verify is not active, or ExecCondition= says no.
        Skipped = "skipped",
        /// Reload of a unit that is not active.
        Invalid = "invalid",
        Assert = "assert",
        /// The unit type does not work on this system.
        Unsupported = "unsupported",
        /// Nothing needed the job anymore.
        Collected = "collected",
        /// The unit was started before and cannot be started again.
        Once = "once",
        Frozen = "frozen",
        /// The hard limit of the slice is reached.
        Concurrency = "concurrency",
    }
}

/// While a transaction is built: `subject` needs `object`. Without a subject
/// the client does.
pub struct JobDependency {
    pub subject: Option<JobIdx>,
    pub object: JobIdx,
    pub matters: bool,
    pub conflicts: bool,
}

pub type DependencyIdx = Idx<JobDependency>;

pub struct Job {
    pub unit: UnitIdx,

    /// Dependencies this job is the subject or object of, in its transaction.
    pub subject_list: Vec<DependencyIdx>,
    pub object_list: Vec<DependencyIdx>,

    /// "I have been here", for walks of the graph.
    pub marker: Option<JobIdx>,
    pub generation: u32,

    pub id: u32,
    /// `None` only during deserialization.
    pub kind: Option<JobType>,
    pub state: JobState,
    pub result: Option<JobResult>,

    pub timer_event_source: Option<SourceId>,
    pub begin_usec: Usec,
    pub begin_running_usec: Usec,

    /// Clients that wait for the job, and may cancel it. Several, since jobs
    /// are merged.
    pub bus_track: Option<BusTrack>,
    pub deserialized_clients: Vec<String>,

    pub varlink: Option<crate::varlink::VarlinkLink>,
    pub varlink_notify_job_changes: bool,

    pub activation_details: Option<ActivationDetails>,

    pub installed: bool,
    pub matters_to_anchor: bool,
    pub refuse_late_merge: bool,
    pub ignore_order: bool,
    pub irreversible: bool,
    pub sent_dbus_new_signal: bool,
    pub ref_by_private_bus: bool,
}

impl Job {
    /// # Panics
    ///
    /// During deserialization, until job_install_deserialized().
    #[expect(
        clippy::expect_used,
        reason = "only a job that is still being deserialized has none, nobody else sees it"
    )]
    pub fn job_type(&self) -> JobType {
        self.kind.expect("job without type")
    }
}

pub fn job_new_raw(m: &mut Manager, unit: UnitIdx) -> JobIdx {
    m.job_arena.insert(Job {
        unit,
        subject_list: Vec::new(),
        object_list: Vec::new(),
        marker: None,
        generation: 0,
        id: 0,
        kind: None,
        state: JobState::Waiting,
        result: None,
        timer_event_source: None,
        begin_usec: 0,
        begin_running_usec: 0,
        bus_track: None,
        deserialized_clients: Vec::new(),
        varlink: None,
        varlink_notify_job_changes: false,
        activation_details: None,
        installed: false,
        matters_to_anchor: false,
        refuse_late_merge: false,
        ignore_order: false,
        irreversible: false,
        sent_dbus_new_signal: false,
        ref_by_private_bus: false,
    })
}

fn manager_get_new_job_id(m: &mut Manager) -> u32 {
    loop {
        let id = m.current_job_id;
        m.current_job_id = if id == u32::MAX { 1 } else { id + 1 };
        if !m.jobs.contains_key(&id) {
            return id;
        }
    }
}

pub fn job_new(m: &mut Manager, unit: UnitIdx, kind: JobType) -> JobIdx {
    let id = manager_get_new_job_id(m);
    let j = job_new_raw(m, unit);
    (m[j].id, m[j].kind) = (id, Some(kind));
    j
}

pub fn job_unlink(m: &mut Manager, j: JobIdx) {
    debug_assert!(!m[j].installed, "an installed job is not free to go");
    debug_assert!(
        m[j].subject_list.is_empty() && m[j].object_list.is_empty(),
        "the job is still part of a transaction"
    );

    m.run_queue.shift_remove(&j);
    m.dbus_job_queue.remove(j);
    m.gc_job_queue.remove(j);
    if let Some(s) = m[j].timer_event_source.take() {
        m.event.remove(s);
    }
}

pub fn job_free(m: &mut Manager, j: JobIdx) {
    job_unlink(m, j);
    m.job_arena.remove(j);
}

fn job_set_state(m: &mut Manager, j: JobIdx, state: JobState) {
    let old_state = std::mem::replace(&mut m[j].state, state);
    if old_state == state || !m[j].installed {
        return;
    }
    if state == JobState::Running {
        m.n_running_jobs += 1;
    } else if old_state == JobState::Running {
        m.n_running_jobs -= 1;
        if m.n_running_jobs == 0
            && let Some(s) = m.jobs_in_progress_event_source.take()
        {
            m.event.remove(s);
        }
    }
}

fn job_slot(m: &mut Manager, u: UnitIdx, kind: JobType) -> &mut Option<JobIdx> {
    if kind == JobType::Nop {
        &mut m[u].nop_job
    } else {
        &mut m[u].job
    }
}

pub fn job_uninstall(m: &mut Manager, j: JobIdx) {
    debug_assert!(m[j].installed, "nothing to uninstall");
    job_set_state(m, j, JobState::Finished);

    // A reload is transparent to whoever observes jobs.
    if !m.is_reloading() {
        bus_job_send_removed_signal(m, j);
        varlink_job_send_removed_signal(m, j);
    }

    let (u, kind, id) = (m[j].unit, m[j].job_type(), m[j].id);
    debug_assert_eq!(
        *job_slot(m, u, kind),
        Some(j),
        "the unit has another job installed"
    );
    *job_slot(m, u, kind) = None;

    unit_add_to_gc_queue(m, u);
    unit_add_to_dbus_queue(m, u);

    if m.jobs.get(&id) == Some(&j) {
        m.jobs.shift_remove(&id);
    }
    m[j].installed = false;
}

/// Whether `j` may be merged into the running job `uj`.
fn jobs_may_late_merge(m: &Manager, j: JobIdx, uj: JobIdx) -> bool {
    // The running reload may have read the configuration before it was changed
    // for the sake of this one. Restarts on the other hand are fine, since
    // they are start jobs by the time that the unit is up again.
    !m[j].refuse_late_merge
        && m[j].job_type() != JobType::Reload
        && job_type_is_superset(m[uj].job_type(), m[j].job_type())
}

#[expect(clippy::expect_used, reason = "C asserts this as well")]
fn job_merge_into_installed(m: &mut Manager, j: JobIdx, other: JobIdx) {
    if m[j].job_type() == JobType::Nop {
        debug_assert_eq!(
            m[other].job_type(),
            JobType::Nop,
            "a nop job merges with its own kind only"
        );
    } else {
        let (a, b, u) = (m[j].job_type(), m[other].job_type(), m[j].unit);
        m[j].kind = Some(
            job_type_merge_and_collapse(m, a, b, u).expect("jobs were checked to be mergeable"),
        );
        // The oldest details win.
        if m[j].activation_details.is_none() {
            m[j].activation_details = m[other].activation_details.take();
        }
    }
    m[j].irreversible |= m[other].irreversible;
    m[j].ignore_order |= m[other].ignore_order;
}

/// Returns the job that is installed in the end: `j`, or the one it was
/// merged into, in which case `j` is up to the caller to free.
pub fn job_install(m: &mut Manager, j: JobIdx) -> JobIdx {
    debug_assert!(!m[j].installed, "installed twice");
    debug_assert_eq!(m[j].state, JobState::Waiting, "a new job has not run yet");

    let (u, kind) = (m[j].unit, m[j].job_type());
    if let Some(uj) = *job_slot(m, u, kind) {
        if job_type_is_conflicting(m[uj].job_type(), kind) {
            job_finish_and_invalidate(m, uj, JobResult::Canceled, false, false);
        } else if m[uj].state == JobState::Waiting || jobs_may_late_merge(m, j, uj) {
            job_merge_into_installed(m, uj, j);
            log_unit_debug!(
                m,
                u,
                "Merged {}/{kind} into installed job {}/{} as {}",
                m[u].id,
                m[u].id,
                m[uj].job_type(),
                m[uj].id
            );
            return uj;
        } else {
            // Only one job per unit can be installed, so rerun the merged one.
            job_merge_into_installed(m, uj, j);
            log_unit_debug!(
                m,
                u,
                "Merged into running job, re-running: {}/{} as {}",
                m[u].id,
                m[uj].job_type(),
                m[uj].id
            );
            job_set_state(m, uj, JobState::Waiting);
            return uj;
        }
    }

    debug_assert!(
        job_slot(m, u, kind).is_none(),
        "the canceled job is still installed"
    );
    *job_slot(m, u, kind) = Some(j);
    m[j].installed = true;
    m.n_installed_jobs += 1;
    log_unit_debug!(m, u, "Installed new job {}/{kind} as {}", m[u].id, m[j].id);

    job_add_to_gc_queue(m, j);
    job_add_to_dbus_queue(m, j);
    unit_add_to_dbus_queue(m, u);
    j
}

pub fn job_install_deserialized(m: &mut Manager, j: JobIdx) -> Result {
    debug_assert!(!m[j].installed, "installed twice");

    let u = m[j].unit;
    let Some(kind) = m[j].kind.filter(|k| *k <= JobType::Nop) else {
        log_unit_debug!(
            m,
            u,
            "Invalid job type {} in deserialization.",
            m[j].kind.map_or("n/a", JobType::as_str)
        );
        return Err(Errno::EINVAL);
    };
    if job_slot(m, u, kind).is_some() {
        log_unit_debug!(
            m,
            u,
            "Unit already has a job installed. Not installing deserialized job."
        );
        return Err(Errno::EEXIST);
    }

    if m[j].id == 0 {
        m[j].id = manager_get_new_job_id(m);
    }
    let id = m[j].id;
    if m.jobs.contains_key(&id) {
        log_unit_debug!(m, u, "Job ID {id} already used, cannot deserialize job.");
        return Err(Errno::EEXIST);
    }
    m.jobs.insert(id, j);
    *job_slot(m, u, kind) = Some(j);
    m[j].installed = true;
    if m[j].state == JobState::Running {
        m.n_running_jobs += 1;
    }
    log_unit_debug!(
        m,
        u,
        "Reinstalled deserialized job {}/{kind} as {id}",
        m[u].id
    );
    Ok(())
}

pub fn job_dump(m: &mut Manager, j: JobIdx, f: &mut String, prefix: &str) {
    let yes_no = |b| if b { "yes" } else { "no" };
    let may_gc = job_may_gc(m, j);
    let job = &m[j];
    let _ = write!(
        f,
        "{prefix}-> Job {}:\n\
         {prefix}\tAction: {} -> {}\n\
         {prefix}\tState: {}\n\
         {prefix}\tIrreversible: {}\n\
         {prefix}\tMay GC: {}\n",
        job.id,
        m[job.unit].id,
        job.job_type(),
        job.state,
        yes_no(job.irreversible),
        yes_no(may_gc),
    );
}

/// The type that does what `a` and `b` ask for, `None` if they conflict.
///
/// Together with the collapsing afterwards, merging is associative, and being
/// mergeable is transitive. So if `a` merged with `b` cannot be merged with
/// `c`, then `a` or `b` cannot be merged with it either.
pub fn job_type_lookup_merge(a: JobType, b: JobType) -> Option<JobType> {
    use JobType as T;

    debug_assert!(a < T::Nop && b < T::Nop, "types that never merge");
    if a == b {
        return Some(a);
    }
    match (a.min(b), a.max(b)) {
        (T::Start, T::VerifyActive) => Some(T::Start),
        (T::Start, T::Reload) => Some(T::ReloadOrStart),
        (T::VerifyActive, T::Reload) => Some(T::Reload),
        (T::Start | T::VerifyActive | T::Reload, T::Restart) => Some(T::Restart),
        _ => None,
    }
}

pub fn job_type_is_mergeable(a: JobType, b: JobType) -> bool {
    job_type_lookup_merge(a, b).is_some()
}

pub fn job_type_is_conflicting(a: JobType, b: JobType) -> bool {
    a != JobType::Nop && b != JobType::Nop && !job_type_is_mergeable(a, b)
}

/// Whether `a` does all that `b` does.
pub fn job_type_is_superset(a: JobType, b: JobType) -> bool {
    if b == JobType::Nop {
        return true;
    }
    a != JobType::Nop && job_type_lookup_merge(a, b) == Some(a)
}

/// Whether there is nothing to do for a unit in this state.
///
/// # Panics
///
/// If `a` has not been collapsed.
#[expect(clippy::unreachable, reason = "C has assert_not_reached() here")]
pub fn job_type_is_redundant(a: JobType, b: UnitActiveState) -> bool {
    match a {
        JobType::Start | JobType::VerifyActive => b.is_active_or_reloading(),
        JobType::Stop => b.is_inactive_or_failed(),
        // See jobs_may_late_merge() for reloads. An activating unit still has
        // to be restarted: it may have old information about what it requires,
        // for example a socket that was restarted as well.
        JobType::Reload | JobType::Restart => false,
        JobType::Nop => true,
        _ => unreachable!("{a} in a transaction"),
    }
}

/// Turns a type that depends on the state of the unit into a simple one.
pub fn job_type_collapse(m: &Manager, t: JobType, u: UnitIdx) -> JobType {
    match t {
        JobType::TryRestart if unit_active_state(m, u).is_active_or_activating() => {
            JobType::Restart
        }
        JobType::TryReload if unit_active_state(m, u).is_active_or_reloading() => JobType::Reload,
        JobType::TryRestart | JobType::TryReload => JobType::Nop,
        JobType::ReloadOrStart if unit_active_state(m, u).is_active_or_reloading() => {
            JobType::Reload
        }
        JobType::ReloadOrStart => JobType::Start,
        t => t,
    }
}

pub fn job_type_merge_and_collapse(
    m: &Manager,
    a: JobType,
    b: JobType,
    u: UnitIdx,
) -> Result<JobType> {
    let t = job_type_lookup_merge(a, b).ok_or(Errno::EEXIST)?;
    Ok(job_type_collapse(m, t, u))
}

/// Whether no job is in the way that has to go first. The unit type may still
/// refuse to run it.
fn job_is_runnable(m: &Manager, j: JobIdx) -> bool {
    if m[j].ignore_order || m[j].job_type() == JobType::Nop {
        return true;
    }
    let u = m[j].unit;
    for (atom, what) in [
        (UnitDependencyAtom::AFTER, "starting"),
        (UnitDependencyAtom::BEFORE, "stopping"),
    ] {
        for other in m.unit_dependencies(u, atom) {
            if m[other]
                .job
                .is_some_and(|oj| job_compare(m, j, oj, atom) > 0)
            {
                log_unit_debug!(m, u, "{what} held back, waiting for: {}", m[other].id);
                return false;
            }
        }
    }
    true
}

fn job_change_type(m: &mut Manager, j: JobIdx, newtype: JobType) {
    let u = m[j].unit;
    log_unit_debug!(
        m,
        u,
        "Converting job {}/{} -> {}/{newtype}",
        m[u].id,
        m[j].job_type(),
        m[u].id
    );
    m[j].kind = Some(newtype);
}

fn job_start_message_format(m: &Manager, u: UnitIdx, t: JobType) -> &'static str {
    let formats = &unit_vtable(m, u).status_message_formats;
    match t {
        JobType::Reload => "Reloading {}...",
        JobType::Start => formats.starting.unwrap_or("Starting {}..."),
        _ => formats.stopping.unwrap_or("Stopping {}..."),
    }
}

fn job_emit_start_message(m: &mut Manager, u: UnitIdx, job_id: u32, t: JobType) {
    if !matches!(t, JobType::Start | JobType::Stop | JobType::Reload)
        || !unit_log_level_test(&m[u], LOG_INFO)
    {
        return;
    }

    let format = job_start_message_format(m, u, t);
    let ident = unit_status_string(m, u);

    // Reloads traditionally do not show up on the console.
    let do_console = t != JobType::Reload;
    if !(do_console && log_on_console()) {
        let mid = match t {
            JobType::Start => SD_MESSAGE_UNIT_STARTING,
            JobType::Stop => SD_MESSAGE_UNIT_STOPPING,
            _ => SD_MESSAGE_UNIT_RELOADING,
        };
        log_unit_struct!(
            m,
            u,
            LOG_INFO,
            ["MESSAGE_ID" => mid, "JOB_ID" => job_id, "JOB_TYPE" => t],
            "{}",
            format.replacen("{}", &ident, 1)
        );
    }
    if do_console {
        unit_status_printf(m, u, StatusType::Normal, Some(""), format, &ident);
    }
}

fn job_done_message_format(
    m: &Manager,
    u: UnitIdx,
    t: JobType,
    result: JobResult,
) -> Option<&'static str> {
    use JobResult as R;

    if t == JobType::Start && result == R::Done && !m[u].condition_result {
        return Some("Condition check resulted in {} being skipped.");
    }

    if matches!(t, JobType::Start | JobType::Stop | JobType::Restart) {
        let formats = &unit_vtable(m, u).status_message_formats;
        if let Some(format) = formats.finished_job.and_then(|f| f(m, u, t, result)) {
            return Some(format);
        }
        let own = if t == JobType::Start {
            formats.finished_start_job
        } else {
            formats.finished_stop_job
        };
        if let Some((_, format)) = own.iter().find(|(r, _)| *r == result) {
            return Some(format);
        }
    }

    Some(match (t, result) {
        (JobType::Start, R::Done) => "Started {}.",
        (JobType::Start, R::Timeout) => "Timed out starting {}.",
        (JobType::Start, R::Failed) => "Failed to start {}.",
        (JobType::Start, R::Dependency) => "Dependency failed for {}.",
        (JobType::Start, R::Assert) => "Assertion failed for {}.",
        (JobType::Start, R::Unsupported) => "Starting of {} unsupported.",
        (JobType::Start, R::Collected) => "Unnecessary job was removed for {}.",
        (JobType::Start, R::Once) => "Unit {} has been started before and cannot be started again.",
        (JobType::Start, R::Frozen) => "Cannot start frozen unit {}.",
        (JobType::Start, R::Concurrency) => "Hard concurrency limit hit for slice of unit {}.",
        (JobType::Stop | JobType::Restart, R::Done) => "Stopped {}.",
        (JobType::Stop | JobType::Restart, R::Failed) => "Stopped {} with error.",
        (JobType::Stop | JobType::Restart, R::Timeout) => "Timed out stopping {}.",
        (JobType::Stop | JobType::Restart, R::Frozen) => "Cannot stop frozen unit {}.",
        (JobType::Reload, R::Done) => "Reloaded {}.",
        (JobType::Reload, R::Failed) => "Reload failed for {}.",
        (JobType::Reload, R::Timeout) => "Timed out reloading {}.",
        (JobType::Reload, R::Frozen) => "Cannot reload frozen unit {}.",
        // Most likely followed by the failure of the unit that asked for it.
        (JobType::VerifyActive, R::Skipped) => "{} is inactive.",
        _ => return None,
    })
}

/// Log level, and color and word for the console.
fn job_done_message(result: JobResult) -> (i32, Option<(&'static str, &'static str)>) {
    use JobResult as R;

    match result {
        R::Done => (LOG_INFO, Some((ANSI_OK_COLOR, "  OK  "))),
        R::Canceled | R::Invalid | R::Collected => (LOG_INFO, None),
        R::Timeout => (LOG_ERR, Some((ANSI_HIGHLIGHT_RED, " TIME "))),
        R::Failed => (LOG_ERR, Some((ANSI_HIGHLIGHT_RED, "FAILED"))),
        R::Dependency => (LOG_WARNING, Some((ANSI_HIGHLIGHT_YELLOW, "DEPEND"))),
        R::Skipped => (LOG_NOTICE, Some((ANSI_HIGHLIGHT, " INFO "))),
        R::Assert => (LOG_WARNING, Some((ANSI_HIGHLIGHT_YELLOW, "ASSERT"))),
        R::Unsupported => (LOG_WARNING, Some((ANSI_HIGHLIGHT_YELLOW, "UNSUPP"))),
        R::Once => (LOG_ERR, Some((ANSI_HIGHLIGHT_RED, " ONCE "))),
        R::Frozen => (LOG_ERR, Some((ANSI_HIGHLIGHT_RED, "FROZEN"))),
        R::Concurrency => (LOG_ERR, Some((ANSI_HIGHLIGHT_RED, "CONCUR"))),
    }
}

fn job_done_mid(t: JobType, result: JobResult) -> Option<&'static str> {
    Some(match t {
        JobType::Start if result == JobResult::Done => SD_MESSAGE_UNIT_STARTED,
        JobType::Start => SD_MESSAGE_UNIT_FAILED,
        JobType::Reload => SD_MESSAGE_UNIT_RELOADED,
        JobType::Stop | JobType::Restart => SD_MESSAGE_UNIT_STOPPED,
        _ => return None,
    })
}

fn job_emit_done_message(m: &mut Manager, u: UnitIdx, job_id: u32, t: JobType, result: JobResult) {
    let (level, status) = job_done_message(result);
    if !unit_log_level_test(&m[u], level) {
        return;
    }
    let Some(format) = job_done_message_format(m, u, t, result) else {
        return;
    };
    let ident = unit_status_string(m, u);

    let skipped = t == JobType::Start && result == JobResult::Done && !m[u].condition_result;
    let mut status = status.filter(|_| t != JobType::Reload);
    let console_only = status.is_some() && log_on_console();
    if skipped {
        if console_only {
            return;
        }
        status = None;
    }

    if !console_only {
        let failed = if t == JobType::Start && result == JobResult::Done {
            unit_find_failed_condition(&m[u])
        } else {
            None
        };
        let message = match failed {
            Some(c) if c.trigger => {
                format!("{ident} skipped, no trigger condition checks were met.")
            }
            Some(c) => format!(
                "{ident} skipped, unmet condition check {}={}{}",
                c.condition_type,
                if c.negate { "!" } else { "" },
                c.parameter
            ),
            None => format.replacen("{}", &ident, 1),
        };
        match job_done_mid(t, result) {
            Some(mid) => log_unit_struct!(
                m,
                u,
                level,
                ["JOB_ID" => job_id, "JOB_TYPE" => t, "JOB_RESULT" => result, "MESSAGE_ID" => mid],
                "{message}"
            ),
            None => log_unit_struct!(
                m,
                u,
                level,
                ["JOB_ID" => job_id, "JOB_TYPE" => t, "JOB_RESULT" => result],
                "{message}"
            ),
        }
    }

    if let Some((color, word)) = status {
        let word = if log_get_show_color() {
            format!("{color}{word}{ANSI_NORMAL}")
        } else {
            word.to_owned()
        };
        let status_type = if result == JobResult::Done {
            StatusType::Normal
        } else {
            StatusType::Notice
        };
        unit_status_printf(m, u, status_type, Some(&word), format, &ident);

        if t == JobType::Start && result == JobResult::Failed {
            let quoted = shell_maybe_quote(&m[u].id, ShellEscapeFlags::empty());
            manager_status_printf(
                m,
                StatusType::Normal,
                None,
                &format!("See 'systemctl status {quoted}' for details."),
            );
        }
    }
}

#[expect(clippy::unreachable, reason = "C has assert_not_reached() here")]
fn job_perform_on_unit(m: &mut Manager, j: JobIdx) -> Result<bool> {
    // The job may be gone afterwards: finished already, or replaced.
    let (u, id) = (m[j].unit, m[j].id);
    let mut t = m[j].job_type();
    let r = match t {
        JobType::Start => {
            let details = m[j].activation_details.clone();
            unit_start(m, u, details.as_ref())
        }
        JobType::Stop | JobType::Restart => {
            t = JobType::Stop;
            unit_stop(m, u)
        }
        JobType::Reload => unit_reload(m, u),
        _ => unreachable!("{t} cannot be performed"),
    };
    // Units that cannot be started or stopped are waited for.
    let wait_only = r == Err(Errno::EBADR) && t != JobType::Reload;

    if m.job_exists(j) && (r == Ok(true) || wait_only) {
        job_emit_start_message(m, u, id, t);
    }
    if wait_only { Ok(false) } else { r }
}

/// Runs a job from the run queue. It may be gone afterwards.
pub fn job_run_and_invalidate(m: &mut Manager, j: JobIdx) -> Result {
    debug_assert!(m[j].installed, "only installed jobs run");
    m.run_queue.shift_remove(&j);

    if m[j].state != JobState::Waiting {
        return Ok(());
    }
    if !job_is_runnable(m, j) {
        return Err(Errno::EAGAIN);
    }

    let _ = job_start_timer(m, j, true);
    job_set_state(m, j, JobState::Running);
    job_add_to_dbus_queue(m, j);

    let r = match m[j].job_type() {
        JobType::VerifyActive => match unit_active_state(m, m[j].unit) {
            t if t.is_active_or_reloading() => Err(Errno::EALREADY),
            UnitActiveState::Activating => Err(Errno::EAGAIN),
            _ => Err(Errno::EBADR),
        },
        JobType::Nop => Err(Errno::EALREADY),
        _ => job_perform_on_unit(m, j),
    };

    let Err(e) = r else { return Ok(()) };
    if !m.job_exists(j) {
        return Err(e);
    }
    let result = match e {
        Errno::EAGAIN => {
            job_set_state(m, j, JobState::Waiting);
            return Err(e);
        }
        // Nothing had to be done, so do not say that something was.
        Errno::EALREADY => {
            job_finish_and_invalidate(m, j, JobResult::Done, true, true);
            return Ok(());
        }
        Errno::ECOMM => JobResult::Done,
        Errno::EBADR => JobResult::Skipped,
        Errno::ENOEXEC => JobResult::Invalid,
        Errno::EPROTO => JobResult::Assert,
        Errno::EOPNOTSUPP => JobResult::Unsupported,
        Errno::ENOLINK => JobResult::Dependency,
        Errno::ESTALE => JobResult::Once,
        Errno::EDEADLK => JobResult::Frozen,
        Errno::ETOOMANYREFS => JobResult::Concurrency,
        _ => JobResult::Failed,
    };
    job_finish_and_invalidate(m, j, result, true, false);
    Ok(())
}

fn job_fail_dependencies(m: &mut Manager, u: UnitIdx, match_atom: UnitDependencyAtom) {
    for other in m.unit_dependencies(u, match_atom) {
        if let Some(j) = m.unit_exists(other).then(|| m[other].job).flatten()
            && matches!(m[j].job_type(), JobType::Start | JobType::VerifyActive)
        {
            job_finish_and_invalidate(m, j, JobResult::Dependency, true, false);
        }
    }
}

/// Ends a job, or the first half of a restart job. With `recursive` the jobs
/// that depend on it fail as well. With `already` nothing is logged since
/// there was nothing to do.
pub fn job_finish_and_invalidate(
    m: &mut Manager,
    j: JobIdx,
    result: JobResult,
    recursive: bool,
    already: bool,
) {
    debug_assert!(m[j].installed, "finished twice");

    let (u, t, id) = (m[j].unit, m[j].job_type(), m[j].id);
    m[j].result = Some(result);
    job_set_state(m, j, JobState::Finished);
    log_unit_debug!(m, u, "Job {id} {}/{t} finished, result={result}", m[u].id);

    if !already {
        job_emit_done_message(m, u, id, t, result);
    }

    if result == JobResult::Done && t == JobType::Restart {
        job_change_type(m, j, JobType::Start);
        job_set_state(m, j, JobState::Waiting);
        job_add_to_dbus_queue(m, j);
        job_add_to_run_queue(m, j);
        job_add_to_gc_queue(m, j);
    } else {
        if matches!(
            result,
            JobResult::Failed | JobResult::Invalid | JobResult::Frozen | JobResult::Concurrency
        ) {
            m.n_failed_jobs += 1;
        }
        job_uninstall(m, j);
        job_free(m, j);

        if result != JobResult::Done && recursive {
            match t {
                JobType::Start | JobType::VerifyActive => {
                    job_fail_dependencies(m, u, UnitDependencyAtom::PROPAGATE_START_FAILURE);
                }
                JobType::Stop => {
                    job_fail_dependencies(m, u, UnitDependencyAtom::PROPAGATE_STOP_FAILURE)
                }
                _ => {}
            }
        }

        // A verify-active job may have been merged into the start job, and a
        // start job can succeed without the unit becoming active: for oneshot
        // services, or if a condition does not hold. Fail what requires the
        // unit to be active here, or else that would depend on the timing.
        if result == JobResult::Done
            && recursive
            && matches!(t, JobType::Start | JobType::Reload)
            && !unit_active_state(m, u).is_active_or_reloading()
        {
            job_fail_dependencies(
                m,
                u,
                UnitDependencyAtom::PROPAGATE_INACTIVE_START_AS_FAILURE,
            );
        }

        // These do not come with a change of the unit state, which triggers
        // OnFailure= otherwise. Canceling is not a failure.
        if matches!(result, JobResult::Timeout | JobResult::Dependency) {
            log_unit_struct!(
                m,
                u,
                LOG_NOTICE,
                ["JOB_TYPE" => t, "JOB_RESULT" => result],
                "{}: Job {}/{t} failed with result '{result}'.",
                m[u].id,
                m[u].id
            );
            unit_start_on_termination_deps(m, u, UnitDependencyAtom::ON_FAILURE);
        }

        unit_trigger_notify(m, u);
    }

    for other in m.unit_dependencies(u, UnitDependencyAtom::AFTER | UnitDependencyAtom::BEFORE) {
        if let Some(j) = m.unit_exists(other).then(|| m[other].job).flatten() {
            job_add_to_run_queue(m, j);
            job_add_to_gc_queue(m, j);
        }
    }

    // The unit may have to be started or stopped once more.
    unit_submit_to_start_when_upheld_queue(m, u);
    unit_submit_to_stop_when_bound_queue(m, u);
    unit_submit_to_stop_when_unneeded_queue(m, u);

    if m.may_dispatch_stop_notify_queue == Some(false) {
        m.may_dispatch_stop_notify_queue = None;
    }
    manager_check_finished(m);
}

fn job_dispatch_timer(m: &mut Manager, j: JobIdx) -> Result {
    let u = m[j].unit;
    log_unit_warning!(m, u, "Job {}/{} timed out.", m[u].id, m[j].job_type());
    job_finish_and_invalidate(m, j, JobResult::Timeout, true, false);

    let (action, reboot_arg) = (m[u].job_timeout_action, m[u].job_timeout_reboot_arg.clone());
    emergency_action(
        m,
        action,
        EmergencyActionFlags::IS_WATCHDOG
            | EmergencyActionFlags::WARN
            | EmergencyActionFlags::SLEEP_5S
            | EmergencyActionFlags::IS_FAILURE,
        reboot_arg.as_deref(),
        None,
        "job timed out",
    );
    Ok(())
}

fn job_add_timer(m: &mut Manager, j: JobIdx, at: Usec, description: &'static str) -> Result {
    let handler = Rc::new(move |m: &mut Manager, _, _| job_dispatch_timer(m, j));
    let source = m.event.add_time(libc::CLOCK_MONOTONIC, at, 0, handler)?;
    m.event.set_description(source, description);
    m[j].timer_event_source = Some(source);
    Ok(())
}

pub fn job_start_timer(m: &mut Manager, j: JobIdx, job_running: bool) -> Result {
    let u = m[j].unit;
    let timeout_time = if job_running {
        let begin = now(libc::CLOCK_MONOTONIC);
        m[j].begin_running_usec = begin;
        if m[u].job_running_timeout == USEC_INFINITY {
            return Ok(());
        }
        let timeout_time = usec_add(begin, m[u].job_running_timeout);
        if let Some(source) = m[j].timer_event_source {
            // Only if JobRunningTimeoutSec= elapses earlier.
            if m.event.time(source)? > timeout_time {
                m.event.set_time(source, timeout_time)?;
            }
            return Ok(());
        }
        timeout_time
    } else {
        if m[j].timer_event_source.is_some() {
            return Ok(());
        }
        let begin = now(libc::CLOCK_MONOTONIC);
        m[j].begin_usec = begin;
        if m[u].job_timeout == USEC_INFINITY {
            return Ok(());
        }
        usec_add(begin, m[u].job_timeout)
    };
    job_add_timer(m, j, timeout_time, "job-start")
}

pub fn job_add_to_run_queue(m: &mut Manager, j: JobIdx) {
    debug_assert!(m[j].installed, "only installed jobs run");
    if m.run_queue.insert(j) {
        manager_trigger_run_queue(m);
    }
}

pub fn job_add_to_dbus_queue(m: &mut Manager, j: JobIdx) {
    // Regardless of whether anybody listens: the job may have been created
    // just now, and not be assigned to its client yet.
    debug_assert!(m[j].installed, "clients only get to know installed jobs");
    m.dbus_job_queue.prepend(j);
}

pub fn job_dbus_path(j: &Job) -> String {
    format!("/org/freedesktop/systemd1/job/{}", j.id)
}

pub fn job_serialize(m: &Manager, j: JobIdx, f: &mut String) {
    let job = &m[j];
    let _ = serialize_item(f, "job-id", job.id.to_string().as_str());
    let _ = serialize_item(f, "job-type", job.job_type().as_str());
    let _ = serialize_item(f, "job-state", job.state.as_str());
    let _ = serialize_bool(f, "job-irreversible", job.irreversible);
    let _ = serialize_bool(f, "job-sent-dbus-new-signal", job.sent_dbus_new_signal);
    let _ = serialize_bool(f, "job-ignore-order", job.ignore_order);
    if job.begin_usec > 0 {
        let _ = serialize_usec(f, "job-begin", job.begin_usec);
    }
    if job.begin_running_usec > 0 {
        let _ = serialize_usec(f, "job-begin-running", job.begin_running_usec);
    }
    bus_track_serialize(job.bus_track.as_ref(), f, "subscribed");
    activation_details_serialize(job.activation_details.as_ref(), f);
    f.push('\n');
}

/// Reads up to and including the empty line that ends the job.
pub fn job_deserialize<'a>(
    m: &mut Manager,
    j: JobIdx,
    lines: &mut impl Iterator<Item = &'a str>,
) -> Result {
    let parse_flag = |v: &str, what: &str| {
        sd_basic::parse_util::parse_boolean(v)
            .inspect_err(|_| log_debug!("Failed to parse job {what} flag: {v}"))
            .unwrap_or(false)
    };
    for l in lines {
        if l.is_empty() {
            break;
        }
        let (key, v) = l.split_once('=').unwrap_or((l, ""));
        match key {
            "job-id" => match v.parse() {
                Ok(id) => m[j].id = id,
                Err(_) => log_debug!("Failed to parse job id value: {v}"),
            },
            "job-type" => match JobType::from_string(v) {
                None => log_debug!("Failed to parse job type: {v}"),
                Some(t) if t > JobType::Nop => log_debug!("Cannot deserialize job of type: {v}"),
                Some(t) => m[j].kind = Some(t),
            },
            "job-state" => match JobState::from_string(v) {
                None => log_debug!("Failed to parse job state: {v}"),
                Some(s) => job_set_state(m, j, s),
            },
            "job-irreversible" => m[j].irreversible |= parse_flag(v, "irreversible"),
            "job-sent-dbus-new-signal" => {
                m[j].sent_dbus_new_signal |= parse_flag(v, "sent_dbus_new_signal")
            }
            "job-ignore-order" => m[j].ignore_order |= parse_flag(v, "ignore_order"),
            "job-begin" => m[j].begin_usec = deserialize_usec(v).unwrap_or(m[j].begin_usec),
            "job-begin-running" => {
                m[j].begin_running_usec = deserialize_usec(v).unwrap_or(m[j].begin_running_usec)
            }
            "subscribed" => m[j].deserialized_clients.push(v.to_owned()),
            _ if key.starts_with("activation-details") => {
                if activation_details_deserialize(key, v, &mut m[j].activation_details).is_err() {
                    log_debug!("Failed to parse job ActivationDetails element: {v}");
                }
            }
            _ => log_debug!("Unknown job serialization key: {key}"),
        }
    }
    Ok(())
}

pub fn job_coldplug(m: &mut Manager, j: JobIdx) -> Result {
    let _ = bus_job_coldplug_bus_track(m, j);

    if m[j].state == JobState::Waiting {
        job_add_to_run_queue(m, j);
    }
    // With new dependencies it may not be needed anymore.
    job_add_to_gc_queue(m, j);

    if m[j].begin_usec == 0 {
        return Ok(());
    }
    let u = m[j].unit;
    let mut timeout_time = USEC_INFINITY;
    if m[u].job_timeout != USEC_INFINITY {
        timeout_time = usec_add(m[j].begin_usec, m[u].job_timeout);
    }
    if timestamp_is_set(m[j].begin_running_usec) {
        timeout_time =
            timeout_time.min(usec_add(m[j].begin_running_usec, m[u].job_running_timeout));
    }
    if timeout_time == USEC_INFINITY {
        return Ok(());
    }

    if let Some(s) = m[j].timer_event_source.take() {
        m.event.remove(s);
    }
    job_add_timer(m, j, timeout_time, "job-timeout")
        .map_err(|e| sd_basic::log_debug_errno!(e, "Failed to restart timeout for job"))
}

/// Has the kernel write back its caches as early as possible in a shutdown.
/// Nobody else can: all other processes are gone much sooner than PID 1.
pub fn job_shutdown_magic(m: &mut Manager, j: JobIdx) {
    if m[j].job_type() != JobType::Start || !m[m[j].unit].has_name("shutdown.target") {
        return;
    }
    m.timestamps[ManagerTimestamp::ShutdownStart as usize] = DualTimestamp::now();

    if !m.is_system() {
        return;
    }
    // In case messages on the console have been disabled on boot.
    m.no_console_output = false;
    manager_invalidate_startup_units(m);

    if !detect_container().is_ok_and(|v| v == Virtualization::None) {
        return;
    }
    let _ = sd_basic::async_util::asynchronous_sync();
}

/// When the job or the state of the unit times out, 0 if never.
pub fn job_get_timeout(m: &Manager, j: JobIdx) -> Result<Usec> {
    let u = m[j].unit;
    let x = m[j]
        .timer_event_source
        .map_or(Ok(USEC_INFINITY), |s| m.event.time(s))?;
    let y = unit_vtable(m, u)
        .get_timeout
        .map_or(Ok(USEC_INFINITY), |f| f(m, u))?;
    let t = x.min(y);
    Ok(if t == USEC_INFINITY { 0 } else { t })
}

/// Whether nothing needs the job. Only for units that merely follow something
/// external, i.e. devices.
pub fn job_may_gc(m: &mut Manager, j: JobIdx) -> bool {
    let u = m[j].unit;
    if !unit_vtable(m, u).gc_jobs {
        return false;
    }
    // Announce changes before the unit is unloaded.
    if m.dbus_job_queue.contains(j) || m[j].bus_track.as_ref().is_some_and(|t| t.count() > 0) {
        return false;
    }
    // References over private connections are not tracked individually, so the
    // job is kept for as long as there is any such connection.
    if m[j].ref_by_private_bus {
        if m.bus.has_private_buses() {
            return false;
        }
        m[j].ref_by_private_bus = false;
    }
    if m[j].job_type() == JobType::Nop {
        return false;
    }
    // The inverse of job_is_runnable(): keep it while it blocks another job.
    ![UnitDependencyAtom::BEFORE, UnitDependencyAtom::AFTER]
        .into_iter()
        .any(|atom| {
            m.unit_dependencies(u, atom).into_iter().any(|other| {
                m[other]
                    .job
                    .is_some_and(|oj| job_compare(m, j, oj, atom) < 0)
            })
        })
}

pub fn job_add_to_gc_queue(m: &mut Manager, j: JobIdx) {
    if !m.gc_job_queue.contains(j) && job_may_gc(m, j) {
        m.gc_job_queue.prepend(j);
    }
}

fn jobs_ordered(m: &Manager, j: JobIdx, matches: impl Fn(JobIdx, i32) -> bool) -> Vec<JobIdx> {
    let u = m[j].unit;
    let mut list: Vec<_> = [UnitDependencyAtom::AFTER, UnitDependencyAtom::BEFORE]
        .into_iter()
        .flat_map(|atom| {
            m.unit_dependencies(u, atom)
                .into_iter()
                .map(move |other| (atom, other))
        })
        .filter_map(|(atom, other)| {
            m[other]
                .job
                .filter(|oj| matches(*oj, job_compare(m, j, *oj, atom)))
        })
        .collect();
    list.sort_by_key(|j| m[*j].id);
    list.dedup();
    list
}

/// The jobs that have to finish before this one can run.
pub fn job_get_before(m: &Manager, j: JobIdx) -> Vec<JobIdx> {
    if m[j].ignore_order {
        Vec::new()
    } else {
        jobs_ordered(m, j, |_, order| order > 0)
    }
}

/// The jobs that wait for this one to finish.
pub fn job_get_after(m: &Manager, j: JobIdx) -> Vec<JobIdx> {
    jobs_ordered(m, j, |other, order| !m[other].ignore_order && order < 0)
}

/// The access that a client needs to enqueue such a job.
pub fn job_type_to_access_method(t: JobType) -> &'static str {
    match t {
        JobType::Start | JobType::Restart | JobType::TryRestart => "start",
        JobType::Stop => "stop",
        _ => "reload",
    }
}

/// Given that the unit of `a` has the ordering dependency `assume_dep` on the
/// unit of `b`: positive if `a` has to run after `b`, negative if before, 0 if
/// they are independent.
///
/// If service b is ordered after service a, then
///
/// | jobs             | first step | second step |
/// |------------------|------------|-------------|
/// | start a, start b | start a    | start b     |
/// | start a, stop b  | stop b     | start a     |
/// | stop a, start b  | stop a     | start b     |
/// | stop a, stop b   | stop b     | stop a      |
pub fn job_compare(m: &Manager, a: JobIdx, b: JobIdx, assume_dep: UnitDependencyAtom) -> i32 {
    let (ja, jb) = (&m[a], &m[b]);
    if ja.job_type() == JobType::Nop
        || jb.job_type() == JobType::Nop
        || ja.ignore_order
        || jb.ignore_order
    {
        return 0;
    }
    if assume_dep == UnitDependencyAtom::AFTER {
        return -job_compare(m, b, a, UnitDependencyAtom::BEFORE);
    }
    // Stopping always goes first, including the first half of a restart.
    if matches!(jb.job_type(), JobType::Stop | JobType::Restart) {
        1
    } else {
        -1
    }
}

/// Existing details win.
pub fn job_set_activation_details(
    m: &mut Manager,
    j: Option<JobIdx>,
    info: Option<&ActivationDetails>,
) {
    if let Some(j) = j
        && m[j].activation_details.is_none()
    {
        m[j].activation_details = info.cloned();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MERGING: [JobType; 5] = [
        JobType::Start,
        JobType::VerifyActive,
        JobType::Stop,
        JobType::Reload,
        JobType::Restart,
    ];

    /// What the result of a merge becomes for an active or an inactive unit.
    fn collapse(t: JobType, active: bool) -> JobType {
        match t {
            JobType::ReloadOrStart if active => JobType::Reload,
            JobType::ReloadOrStart => JobType::Start,
            t => t,
        }
    }

    // As upstream's test-job-type.c, which proves these for all combinations.
    #[test]
    fn merging_is_commutative_associative_and_transitive() {
        for active in [false, true] {
            let merge = |a, b| job_type_lookup_merge(a, b).map(|t| collapse(t, active));
            for a in MERGING {
                assert_eq!(merge(a, a), Some(a));
                for b in MERGING {
                    assert_eq!(merge(a, b), merge(b, a));
                    let Some(ab) = merge(a, b) else { continue };
                    for c in MERGING {
                        match merge(ab, c) {
                            None => assert!(merge(a, c).is_none() || merge(b, c).is_none()),
                            Some(ab_c) => {
                                let bc = merge(b, c).expect("mergeability is transitive");
                                assert_eq!(merge(a, bc), Some(ab_c), "{a} {b} {c}");
                            }
                        }
                    }
                }
            }
        }
    }
}
