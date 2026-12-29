//! `src/core/transaction.c`: all jobs that a request entails, checked for
//! consistency before any of them is installed.

use bitflags::bitflags;
use indexmap::{IndexMap, IndexSet};
use sd_basic::ansi_color::{ANSI_HIGHLIGHT_RED, ANSI_NORMAL};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_WARNING, log_get_show_color};
use sd_basic::sd_messages::{
    SD_MESSAGE_CANT_BREAK_ORDERING_CYCLE, SD_MESSAGE_DELETING_JOB_BECAUSE_ORDERING_CYCLE,
    SD_MESSAGE_UNIT_ORDERING_CYCLE,
};
use sd_basic::unit_def::{JobMode, UnitLoadState};
use sd_basic::{Errno, log_notice_errno_field, log_warning, log_warning_errno_field};
use sd_bus::Error;
use sd_bus::names::{
    BUS_ERROR_CONCURRENCY_LIMIT_REACHED, BUS_ERROR_JOB_TYPE_NOT_APPLICABLE, BUS_ERROR_LOAD_FAILED,
    BUS_ERROR_TRANSACTION_IS_DESTRUCTIVE, BUS_ERROR_TRANSACTION_JOBS_CONFLICTING,
    BUS_ERROR_TRANSACTION_ORDER_IS_CYCLIC,
};

use crate::arena::Arena;
use crate::dbus_unit::bus_unit_validate_load_state;
use crate::job::{
    DependencyIdx, JobDependency, JobIdx, JobResult, JobState, JobType, job_add_to_dbus_queue,
    job_add_to_run_queue, job_compare, job_finish_and_invalidate, job_free, job_install, job_new,
    job_shutdown_magic, job_start_timer, job_type_collapse, job_type_is_conflicting,
    job_type_is_mergeable, job_type_is_redundant, job_type_merge_and_collapse,
};
use crate::manager::{Manager, manager_allocate_idle_pipe, manager_unit_cache_should_retry_load};
use crate::slice::slice_concurrency_hard_max_reached;
use crate::unit::{
    StatusType, UnitIdx, unit_active_state, unit_coldplug, unit_following_set,
    unit_job_is_applicable, unit_load, unit_status_printf, unit_status_string_short,
};
use crate::unit_dependency_atom::UnitDependencyAtom;

type Result<T = ()> = std::result::Result<T, Error>;

/// How many transactions with an ordering cycle are remembered.
const CYCLIC_TRANSACTIONS_MAX: usize = 4096;

bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct TransactionAddFlags: u32 {
        const MATTERS = 1 << 0;
        const CONFLICTS = 1 << 1;
        const IGNORE_REQUIREMENTS = 1 << 2;
        const IGNORE_ORDER = 1 << 3;
        /// Restart what depends on a unit that is to be started.
        const PROPAGATE_START_AS_RESTART = 1 << 4;
        /// Set in the recursion that handles PropagatesStopTo=, which has to
        /// come after all other dependencies.
        const PROCESS_PROPAGATE_STOP_GRACEFUL = 1 << 5;
        /// Run the requested job again, even if the same one is running.
        const REENQUEUE_ANCHOR = 1 << 6;
    }
}

pub struct Transaction {
    /// Several per unit while the transaction is built, the head being the
    /// one added last. They are merged into one before it is applied.
    jobs: IndexMap<UnitIdx, Vec<JobIdx>>,
    dependencies: Arena<JobDependency>,
    /// The jobs that the client asked for.
    pub anchor_jobs: IndexSet<JobIdx>,
    irreversible: bool,
    pub id: u64,
}

/// Why building the transaction has to start over, or not.
enum Failure {
    /// A job was dropped, collect garbage and try again.
    Again,
    Fatal(Error),
}

impl Transaction {
    pub fn new(irreversible: bool, id: u64) -> Self {
        debug_assert_ne!(id, 0, "0 is the ID of no transaction");
        Self {
            jobs: IndexMap::new(),
            dependencies: Arena::default(),
            anchor_jobs: IndexSet::new(),
            irreversible,
            id,
        }
    }

    /// `transaction_abort_and_free()`. A transaction that was not activated
    /// has to end this way.
    pub fn abort(mut self, m: &mut Manager) {
        while let Some(j) = self.jobs.values().next().map(|list| list[0]) {
            self.delete_job(m, j, false);
        }
    }

    /// For how many units there are jobs.
    pub fn n_units(&self) -> usize {
        self.jobs.len()
    }

    fn head(&self, u: UnitIdx) -> Option<JobIdx> {
        self.jobs.get(&u).map(|list| list[0])
    }

    fn heads(&self) -> Vec<JobIdx> {
        self.jobs.values().map(|list| list[0]).collect()
    }

    fn has(&self, u: UnitIdx) -> bool {
        self.jobs.contains_key(&u)
    }

    fn list(&self, u: UnitIdx) -> Vec<JobIdx> {
        self.jobs.get(&u).cloned().unwrap_or_default()
    }

    /// `job_dependency_new()`
    fn add_dependency(
        &mut self,
        m: &mut Manager,
        subject: Option<JobIdx>,
        object: JobIdx,
        flags: TransactionAddFlags,
    ) {
        let l = self.dependencies.insert(JobDependency {
            subject,
            object,
            matters: flags.contains(TransactionAddFlags::MATTERS),
            conflicts: flags.contains(TransactionAddFlags::CONFLICTS),
        });
        if let Some(subject) = subject {
            m[subject].subject_list.insert(0, l);
        }
        m[object].object_list.insert(0, l);
    }

    /// `job_dependency_free()`
    fn free_dependency(&mut self, m: &mut Manager, l: DependencyIdx) {
        let Some(dependency) = self.dependencies.remove(l) else {
            return;
        };
        if let Some(subject) = dependency.subject {
            m[subject].subject_list.retain(|x| *x != l);
        }
        m[dependency.object].object_list.retain(|x| *x != l);
    }

    #[expect(
        clippy::expect_used,
        reason = "free_dependency() takes it off both jobs, a leftover is what C crashes on"
    )]
    fn dependency(&self, l: DependencyIdx) -> &JobDependency {
        self.dependencies
            .get(l)
            .expect("job refers to a freed dependency")
    }

    #[expect(clippy::expect_used, reason = "as for dependency()")]
    fn dependency_mut(&mut self, l: DependencyIdx) -> &mut JobDependency {
        self.dependencies
            .get_mut(l)
            .expect("job refers to a freed dependency")
    }

    fn delete_job(&mut self, m: &mut Manager, j: JobIdx, delete_dependencies: bool) {
        self.unlink_job(m, j, delete_dependencies);
        self.anchor_jobs.shift_remove(&j);
        job_free(m, j);
    }

    /// With `delete_dependencies` the jobs that need this one go as well.
    fn unlink_job(&mut self, m: &mut Manager, j: JobIdx, delete_dependencies: bool) {
        let u = m[j].unit;
        if let Some(list) = self.jobs.get_mut(&u) {
            list.retain(|x| *x != j);
            if list.is_empty() {
                self.jobs.shift_remove(&u);
            }
        }

        while let Some(l) = m[j].subject_list.first().copied() {
            self.free_dependency(m, l);
        }
        while let Some(l) = m[j].object_list.first().copied() {
            let dependency = self.dependency(l);
            let other = dependency.subject.filter(|_| dependency.matters);
            self.free_dependency(m, l);

            if let Some(other) = other.filter(|_| delete_dependencies) {
                let ou = m[other].unit;
                log_unit_debug!(
                    m,
                    ou,
                    "Deleting job {}/{} as dependency of job {}/{}",
                    m[ou].id,
                    m[other].job_type(),
                    m[u].id,
                    m[j].job_type()
                );
                self.delete_job(m, other, delete_dependencies);
            }
        }
    }

    /// Marks what an anchor job needs, directly or indirectly, over paths that
    /// matter all along.
    fn find_jobs_that_matter_to_anchor(&self, m: &mut Manager, generation: u32) {
        let mut stack: Vec<_> = self.anchor_jobs.iter().copied().collect();
        while let Some(j) = stack.pop() {
            m[j].matters_to_anchor = true;
            m[j].generation = generation;
            for l in &m[j].subject_list {
                let dependency = self.dependency(*l);
                if dependency.matters && m[dependency.object].generation != generation {
                    stack.push(dependency.object);
                }
            }
        }
    }

    /// Merges `other` into `j`, which becomes a job of type `t`.
    fn merge_and_delete_job(&mut self, m: &mut Manager, j: JobIdx, other: JobIdx, t: JobType) {
        m[j].kind = Some(t);
        m[j].state = JobState::Waiting;
        m[j].irreversible |= m[other].irreversible;
        m[j].matters_to_anchor |= m[other].matters_to_anchor;

        let subjects = std::mem::take(&mut m[other].subject_list);
        let objects = std::mem::take(&mut m[other].object_list);
        for l in &subjects {
            self.dependency_mut(*l).subject = Some(j);
        }
        for l in &objects {
            self.dependency_mut(*l).object = j;
        }
        m[j].subject_list.splice(0..0, subjects);
        m[j].object_list.splice(0..0, objects);

        self.delete_job(m, other, true);
    }

    /// Whether some unit has a Conflicts= on this one, rather than this one
    /// being stopped for another reason.
    fn job_is_conflicted_by(&self, m: &Manager, j: JobIdx) -> bool {
        m[j].object_list
            .iter()
            .any(|l| self.dependency(*l).conflicts)
    }

    /// Drops one of two jobs of the unit that conflict with each other, if one
    /// of them does not matter.
    fn delete_one_unmergeable_job(&mut self, m: &mut Manager, u: UnitIdx) -> bool {
        // If a merged with b does not merge with c, then a or b does not merge
        // with c either, so looking at pairs is enough.
        let list = self.list(u);
        for (i, &j) in list.iter().enumerate() {
            for &k in &list[i + 1..] {
                let (jt, kt) = (m[j].job_type(), m[k].job_type());
                if job_type_is_mergeable(jt, kt) {
                    continue;
                }

                let d = match (m[j].matters_to_anchor, m[k].matters_to_anchor) {
                    (true, true) => return false,
                    (false, true) => j,
                    (true, false) => k,
                    (false, false) => {
                        // Think positive and rather drop the stop job, except
                        // if the unit is stopped because of a conflict.
                        let (jc, kc) = (
                            self.job_is_conflicted_by(m, j),
                            self.job_is_conflicted_by(m, k),
                        );
                        for (t, c) in [(jt, jc), (kt, kc)] {
                            log_unit_debug!(
                                m,
                                u,
                                "Looking at job {}/{t} conflicted_by={}",
                                m[u].id,
                                if t == JobType::Stop && c { "yes" } else { "no" }
                            );
                        }
                        match (jt == JobType::Stop, kt == JobType::Stop) {
                            (true, _) if jc => k,
                            (_, true) if kc => j,
                            (false, true) => k,
                            _ => j,
                        }
                    }
                };

                log_unit_debug!(
                    m,
                    u,
                    "Fixing conflicting jobs {0}/{jt},{0}/{kt} by deleting job {0}/{1}",
                    m[u].id,
                    m[d].job_type()
                );
                self.delete_job(m, d, true);
                return true;
            }
        }
        false
    }

    fn matters_to_anchor(&self, m: &Manager, u: UnitIdx) -> bool {
        self.jobs
            .get(&u)
            .is_some_and(|list| list.iter().any(|j| m[*j].matters_to_anchor))
    }

    fn ensure_mergeable(
        &mut self,
        m: &mut Manager,
        matters_to_anchor: bool,
    ) -> std::result::Result<(), Failure> {
        for u in self.jobs.keys().copied().collect::<Vec<_>>() {
            if self.matters_to_anchor(m, u) != matters_to_anchor {
                continue;
            }
            let list = self.list(u);
            let mut t = m[list[0]].job_type();
            for &k in &list[1..] {
                let kt = m[k].job_type();
                if let Ok(merged) = job_type_merge_and_collapse(m, t, kt, u) {
                    t = merged;
                    continue;
                }
                if self.delete_one_unmergeable_job(m, u) {
                    return Err(Failure::Again);
                }
                return Err(Failure::Fatal(Error::new(
                    BUS_ERROR_TRANSACTION_JOBS_CONFLICTING,
                    format!(
                        "Transaction contains conflicting jobs '{t}' and '{kt}' for {}. \
                         Probably contradicting requirement dependencies configured.",
                        m[u].id
                    ),
                )));
            }
        }
        Ok(())
    }

    /// A unit can have both a NOP job, e.g. for try-restart while it is not
    /// running, and a regular one that another anchor pulls in. NOP jobs cannot
    /// be merged with others, and mean nothing next to them.
    fn drop_nop(&mut self, m: &mut Manager) {
        for u in self.jobs.keys().copied().collect::<Vec<_>>() {
            let list = self.list(u);
            let is_nop = |j: &JobIdx| m[*j].job_type() == JobType::Nop;
            let Some(nop) = list.iter().copied().find(is_nop) else {
                continue;
            };
            // A lone one is kept, so that the request completes successfully.
            let Some(regular) = list.iter().copied().rfind(|j| !is_nop(j)) else {
                continue;
            };

            log_unit_debug!(
                m,
                u,
                "Dropping NOP job for {}, a regular job for the same unit is part of the transaction.",
                m[u].id
            );
            // The client asked for this unit, so has to get to know its job.
            self.replace_anchor(nop, regular);
            self.delete_job(m, nop, false);
        }
    }

    /// No effect unless `old` is an anchor.
    fn replace_anchor(&mut self, old: JobIdx, new: JobIdx) {
        if self.anchor_jobs.shift_remove(&old) {
            self.anchor_jobs.insert(new);
        }
    }

    fn merge_jobs(&mut self, m: &mut Manager) -> std::result::Result<(), Failure> {
        self.drop_nop(m);

        // First sacrifice what does not matter for what does.
        self.ensure_mergeable(m, true)?;
        self.ensure_mergeable(m, false)?;

        for u in self.jobs.keys().copied().collect::<Vec<_>>() {
            let list = self.list(u);
            let mut t = m[list[0]].job_type();
            for &k in &list[1..] {
                let kt = m[k].job_type();
                #[expect(
                    clippy::expect_used,
                    clippy::unwrap_in_result,
                    reason = "ensure_mergeable() has just tried the same, C has assert_se() here"
                )]
                let merged = job_type_merge_and_collapse(m, t, kt, u)
                    .expect("jobs were checked to be mergeable");
                t = merged;
            }
            let mut j = list[0];
            for &k in &list[1..] {
                if self.anchor_jobs.contains(&k) {
                    self.merge_and_delete_job(m, k, j, t);
                    j = k;
                } else {
                    self.merge_and_delete_job(m, j, k, t);
                }
            }
        }
        Ok(())
    }

    /// Drops the jobs of units for which there is nothing to do at all.
    fn drop_redundant(&mut self, m: &mut Manager) {
        let is_redundant = |tr: &Self, m: &Manager, u: UnitIdx| {
            !tr.jobs[&u].iter().any(|k| {
                let kt = m[*k].job_type();
                tr.anchor_jobs.contains(k)
                    || !job_type_is_redundant(kt, unit_active_state(m, u))
                    || m[u]
                        .job
                        .is_some_and(|uj| job_type_is_conflicting(kt, m[uj].job_type()))
            })
        };
        while let Some(u) = self
            .jobs
            .keys()
            .copied()
            .find(|u| is_redundant(self, m, *u))
        {
            let j = self.jobs[&u][0];
            self.delete_job(m, j, false);
        }
    }

    /// Looks for a cycle in the order the jobs would run in, starting at `j`,
    /// and drops a job to break it.
    fn verify_order_one(
        &mut self,
        m: &mut Manager,
        j: JobIdx,
        from: Option<JobIdx>,
        generation: u32,
    ) -> std::result::Result<(), Failure> {
        if m[j].generation == generation {
            // Been here before. Without a marker there is no cycle behind it.
            if m[j].marker.is_none() {
                return Ok(());
            }
            return Err(self.break_cycle(m, j, from, generation));
        }

        // Remember the way back. The start of the path refers to itself.
        m[j].marker = Some(from.unwrap_or(j));
        m[j].generation = generation;

        let u = m[j].unit;
        for atom in [UnitDependencyAtom::BEFORE, UnitDependencyAtom::AFTER] {
            for other in m.unit_dependencies(u, atom) {
                let Some(o) = self.head(other).or(m[other].job) else {
                    continue;
                };
                // Only follow the edges on which `j` runs before `o`.
                if job_compare(m, j, o, atom) < 0 {
                    self.verify_order_one(m, o, Some(j), generation)?;
                }
            }
        }

        m[j].marker = None;
        Ok(())
    }

    fn break_cycle(
        &mut self,
        m: &mut Manager,
        j: JobIdx,
        from: Option<JobIdx>,
        generation: u32,
    ) -> Failure {
        let mut path = Vec::new();
        let mut delete = None;
        let mut next = from;
        while let Some(k) = next {
            let ku = m[k].unit;
            path.push((m[ku].id.clone(), m[k].job_type()));
            if delete.is_none() && self.has(ku) && !self.matters_to_anchor(m, ku) {
                delete = Some(k);
            }
            if k == j {
                break;
            }
            next = m[k]
                .marker
                .filter(|marker| m[k].generation == generation && *marker != k);
        }

        let ju = m[j].unit;
        let mut text = String::from("Found ordering cycle");
        for (i, (id, t)) in path.iter().enumerate() {
            text.push_str(&format!("{} {id}/{t}", if i == 0 { ":" } else { " after" }));
        }
        if let Some((id, _)) = path.first() {
            text.push_str(&format!(" - after {id}"));
        }

        // Upstream has a field for every unit in the cycle.
        let unit_field = crate::log_unit::unit_log_field(m);
        let extra: Vec<_> = path
            .iter()
            .map(|(id, _)| format!("{unit_field}={id}").into_bytes())
            .collect();
        let context = sd_basic::log::LogContext::push(extra);
        log_unit_struct!(
            m,
            ju,
            LOG_ERR,
            ["MESSAGE_ID" => SD_MESSAGE_UNIT_ORDERING_CYCLE],
            "{}: {text}",
            m[ju].id
        );

        if m.transactions_with_cycle.len() >= CYCLIC_TRANSACTIONS_MAX {
            log_warning!("Too many transactions with ordering cycle, suppressing record.");
        } else {
            m.transactions_with_cycle.insert(self.id);
        }

        let Some(delete) = delete else {
            log_unit_struct!(
                m,
                ju,
                LOG_ERR,
                ["MESSAGE_ID" => SD_MESSAGE_CANT_BREAK_ORDERING_CYCLE],
                "{0}: Unable to break cycle starting with {0}/{1}",
                m[ju].id,
                m[j].job_type()
            );
            return Failure::Fatal(Error::new(
                BUS_ERROR_TRANSACTION_ORDER_IS_CYCLIC,
                "Transaction order is cyclic. See system logs for details.",
            ));
        };

        let du = m[delete].unit;
        log_unit_struct!(
            m,
            ju,
            LOG_WARNING,
            [
                "MESSAGE_ID" => SD_MESSAGE_DELETING_JOB_BECAUSE_ORDERING_CYCLE,
                "DELETED_UNIT" => m[du].id,
                "DELETED_TYPE" => m[delete].job_type(),
            ],
            "{0}: Job {1}/{2} deleted to break ordering cycle starting with {0}/{3}",
            m[ju].id,
            m[du].id,
            m[delete].job_type(),
            m[j].job_type()
        );
        drop(context);

        let status = if log_get_show_color() {
            format!("{ANSI_HIGHLIGHT_RED} SKIP {ANSI_NORMAL}")
        } else {
            " SKIP ".to_owned()
        };
        let ident = unit_status_string_short(m, du).to_owned();
        unit_status_printf(
            m,
            du,
            StatusType::Notice,
            Some(&status),
            "Ordering cycle found, skipping {}",
            &ident,
        );

        while let Some(j) = self.head(du) {
            self.delete_job(m, j, true);
        }
        Failure::Again
    }

    fn verify_order(
        &mut self,
        m: &mut Manager,
        generation: &mut u32,
    ) -> std::result::Result<(), Failure> {
        let g = *generation;
        *generation += 1;
        for j in self.heads() {
            self.verify_order_one(m, j, None, g)?;
        }
        Ok(())
    }

    /// Drops what no anchor job pulls in anymore, not even indirectly. That
    /// includes jobs that only pull in each other.
    fn collect_garbage(&mut self, m: &mut Manager, generation: u32) {
        let mut stack: Vec<_> = self.anchor_jobs.iter().copied().collect();
        while let Some(j) = stack.pop() {
            if m[j].generation == generation {
                continue;
            }
            m[j].generation = generation;
            stack.extend(m[j].subject_list.iter().map(|l| self.dependency(*l).object));
        }
        for j in self.jobs.values().flatten().copied().collect::<Vec<_>>() {
            if m[j].generation != generation {
                self.delete_job(m, j, false);
            }
        }
    }

    /// Whether a job that is installed would have to be replaced.
    fn is_destructive(&self, m: &Manager, mode: JobMode) -> Result {
        for j in self.heads() {
            let u = m[j].unit;
            let Some(uj) = m[u].job else { continue };
            if (matches!(mode, JobMode::Fail | JobMode::Lenient) || m[uj].irreversible)
                && job_type_is_conflicting(m[uj].job_type(), m[j].job_type())
            {
                let anchors: Vec<_> = self
                    .anchor_jobs
                    .iter()
                    .map(|a| format!("{}/{}", m[m[*a].unit].id, m[*a].job_type()))
                    .collect();
                return Err(Error::new(
                    BUS_ERROR_TRANSACTION_IS_DESTRUCTIVE,
                    format!(
                        "Transaction for {} is destructive ({} has '{}' job queued, but '{}' is included in \
                         transaction).",
                        if anchors.is_empty() {
                            "n/a".to_owned()
                        } else {
                            anchors.join(", ")
                        },
                        m[u].id,
                        m[uj].job_type(),
                        m[j].job_type()
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Drops the jobs that would stop a running unit or replace another job,
    /// as long as they are not necessary.
    fn minimize_impact(&mut self, m: &mut Manager, mode: JobMode) -> Result {
        if !matches!(mode, JobMode::Fail | JobMode::Lenient) {
            return Ok(());
        }
        loop {
            let found = self.jobs.values().flatten().copied().find_map(|j| {
                if m[j].matters_to_anchor && mode != JobMode::Lenient {
                    return None;
                }
                let (u, t) = (m[j].unit, m[j].job_type());
                let stops = t == JobType::Stop && unit_active_state(m, u).is_active_or_activating();
                let changes = m[u]
                    .job
                    .is_some_and(|uj| job_type_is_conflicting(t, m[uj].job_type()));
                (stops || changes).then_some((j, stops, changes))
            });
            let Some((j, stops_running_service, changes_existing_job)) = found else {
                return Ok(());
            };

            let (u, t) = (m[j].unit, m[j].job_type());
            if m[j].matters_to_anchor {
                return Err(Error::new(
                    BUS_ERROR_TRANSACTION_IS_DESTRUCTIVE,
                    format!(
                        "{}/{t} would stop a running unit or change existing job, bailing",
                        m[u].id
                    ),
                ));
            }
            if stops_running_service {
                log_unit_debug!(m, u, "{}/{t} would stop a running service.", m[u].id);
            }
            if changes_existing_job {
                log_unit_debug!(m, u, "{}/{t} would change existing job.", m[u].id);
            }
            log_unit_debug!(m, u, "Deleting {}/{t} to minimize impact.", m[u].id);
            self.delete_job(m, j, true);
        }
    }

    /// Installs the jobs, and collects all that were touched in `affected`.
    fn apply(
        &mut self,
        m: &mut Manager,
        mode: JobMode,
        mut affected: Option<&mut IndexSet<JobIdx>>,
    ) {
        if matches!(mode, JobMode::Isolate | JobMode::Flush) {
            // Not recursively, or else OnFailure= units would be triggered.
            for j in m.jobs.values().copied().collect::<Vec<_>>() {
                if m.job_exists(j) && !m[m[j].unit].ignore_on_isolate && !self.has(m[j].unit) {
                    job_finish_and_invalidate(m, j, JobResult::Canceled, false, false);
                }
            }
        }

        for j in self.heads() {
            let id = m[j].id;
            m.jobs.insert(id, j);
        }

        while let Some(mut j) = self.jobs.values().next().map(|list| list[0]) {
            self.unlink_job(m, j, false);

            let installed_job = job_install(m, j);
            if installed_job != j {
                self.replace_anchor(j, installed_job);
                let id = m[j].id;
                m.jobs.shift_remove(&id);
                job_free(m, j);
                j = installed_job;
            }

            job_add_to_run_queue(m, j);
            job_add_to_dbus_queue(m, j);
            let _ = job_start_timer(m, j, false);
            job_shutdown_magic(m, j);

            if let Some(affected) = &mut affected {
                affected.insert(j);
            }
        }
    }

    /// Makes the transaction consistent and installs its jobs. On failure it
    /// has to be aborted.
    pub fn activate(
        &mut self,
        m: &mut Manager,
        mode: JobMode,
        affected: Option<&mut IndexSet<JobIdx>>,
    ) -> Result {
        let mut generation = 1;
        let next_generation = |g: &mut u32| {
            *g += 1;
            *g - 1
        };

        // Looking for cycles includes the installed jobs, which may still carry
        // a generation of an earlier walk.
        for j in m.jobs.values().copied().collect::<Vec<_>>() {
            m[j].generation = 0;
        }

        let g = next_generation(&mut generation);
        self.find_jobs_that_matter_to_anchor(m, g);

        // Not logged: conflicts are to be expected for JobMode::Lenient.
        self.minimize_impact(m, mode)?;
        self.drop_redundant(m);

        loop {
            if mode != JobMode::Isolate {
                let g = next_generation(&mut generation);
                self.collect_garbage(m, g);
            }
            match self.verify_order(m, &mut generation) {
                Ok(()) => break,
                Err(Failure::Again) => {}
                Err(Failure::Fatal(e)) => {
                    log_warning_errno_field!(
                        e,
                        "Requested transaction contains an unfixable cyclic ordering dependency: {}",
                        e.message
                    );
                    return Err(e);
                }
            }
        }

        loop {
            match self.merge_jobs(m) {
                Ok(()) => break,
                Err(Failure::Again) => {}
                Err(Failure::Fatal(e)) => {
                    log_warning_errno_field!(
                        e,
                        "Requested transaction contains unmergeable jobs: {}",
                        e.message
                    );
                    return Err(e);
                }
            }
            if mode != JobMode::Isolate {
                let g = next_generation(&mut generation);
                self.collect_garbage(m, g);
            }
        }

        // Merging may have made more jobs redundant.
        self.drop_redundant(m);

        if let Err(e) = self.is_destructive(m, mode) {
            log_notice_errno_field!(
                e,
                "Requested transaction contradicts existing jobs: {}",
                e.message
            );
            return Err(e);
        }

        self.apply(m, mode, affected);

        // For services of Type=idle. A matter of cosmetics, so errors do not.
        if !m.jobs.is_empty() {
            let _ = manager_allocate_idle_pipe(m);
        }
        Ok(())
    }

    /// Returns true if the job is a new one.
    fn add_one_job(&mut self, m: &mut Manager, t: JobType, u: UnitIdx) -> (JobIdx, bool) {
        if let Some(j) = self
            .jobs
            .get(&u)
            .and_then(|list| list.iter().copied().find(|j| m[*j].job_type() == t))
        {
            return (j, false);
        }
        let j = job_new(m, u, t);
        m[j].irreversible = self.irreversible;
        self.jobs.entry(u).or_default().insert(0, j);
        (j, true)
    }

    pub fn add_propagate_reload_jobs(
        &mut self,
        m: &mut Manager,
        unit: UnitIdx,
        by: Option<JobIdx>,
        flags: TransactionAddFlags,
    ) {
        for dep in m.unit_dependencies(unit, UnitDependencyAtom::PROPAGATES_RELOAD_TO) {
            let nt = job_type_collapse(m, JobType::TryReload, dep);
            if nt == JobType::Nop {
                continue;
            }
            if let Err(e) = self.add_job_and_dependencies(m, nt, dep, by, flags) {
                log_unit_warning!(
                    m,
                    dep,
                    "Cannot add dependency reload job, ignoring: {}",
                    e.message
                );
            }
        }
    }

    /// What PropagatesStopTo= means for a unit with these jobs already.
    fn propagate_stop_graceful_type(&self, m: &Manager, u: UnitIdx) -> JobType {
        let types: Vec<_> = self.list(u).into_iter().map(|j| m[j].job_type()).collect();
        if types
            .iter()
            .any(|t| matches!(t, JobType::Stop | JobType::Restart))
        {
            JobType::Nop
        } else if types.contains(&JobType::Start) {
            // A stop job would conflict with it.
            JobType::Restart
        } else {
            JobType::Stop
        }
    }

    /// Adds a job, and recursively all that it requires. `by` is the job that
    /// requires this one, `None` if it is the client.
    pub fn add_job_and_dependencies(
        &mut self,
        m: &mut Manager,
        t: JobType,
        unit: UnitIdx,
        by: Option<JobIdx>,
        flags: TransactionAddFlags,
    ) -> Result {
        use TransactionAddFlags as F;

        // Jobs can be added while units are coldplugged, so make sure that the
        // state of this one is not about to be replaced.
        if m.is_reloading() {
            let _ = unit_coldplug(m, unit);
        }

        if !m[unit].load_state.is_complete() {
            return Err(Error::new(
                BUS_ERROR_LOAD_FAILED,
                format!("Unit {} is not loaded properly.", m[unit].id),
            ));
        }

        if t != JobType::Stop {
            // A unit file that was missing when the unit was referenced may
            // have been added since. That works without a daemon-reload.
            if manager_unit_cache_should_retry_load(m, unit) {
                debug_assert_eq!(
                    m[unit].load_state,
                    UnitLoadState::NotFound,
                    "loading again what was found"
                );
                m[unit].load_state = UnitLoadState::Stub;
                m[unit].load_error = None;
                let _ = unit_load(m, unit);
            }
            bus_unit_validate_load_state(m, unit)?;
        }

        if !unit_job_is_applicable(m, unit, t) {
            return Err(Error::new(
                BUS_ERROR_JOB_TYPE_NOT_APPLICABLE,
                format!("Job type {t} is not applicable for unit {}.", m[unit].id),
            ));
        }

        if t == JobType::Start
            && let Some(slice) = m[unit].slice_idx()
            && slice_concurrency_hard_max_reached(m, slice, Some(unit))
        {
            return Err(Error::new(
                BUS_ERROR_CONCURRENCY_LIMIT_REACHED,
                format!(
                    "Concurrency limit of the slice unit '{}' (or any of its parents) the unit '{}' is contained in \
                     has been reached, refusing start job.",
                    m[slice].id, m[unit].id
                ),
            ));
        }

        let (job, is_new) = self.add_one_job(m, t, unit);
        if flags.contains(F::IGNORE_ORDER) {
            m[job].ignore_order = true;
        }

        if by.is_some() {
            self.add_dependency(m, by, job, flags);
        } else {
            self.anchor_jobs.insert(job);
            if flags.contains(F::REENQUEUE_ANCHOR) {
                m[job].refuse_late_merge = true;
            }
        }

        if !is_new || flags.contains(F::IGNORE_REQUIREMENTS) || t == JobType::Nop {
            return Ok(());
        }

        // Units that follow each other are one thing with several names, so
        // the dependencies of all of them count.
        let order = flags & F::IGNORE_ORDER;
        for dep in unit_following_set(m, unit) {
            if let Err(e) = self.add_job_and_dependencies(m, t, dep, Some(job), order) {
                let level = if e.errno() == Errno::ERFKILL {
                    LOG_INFO
                } else {
                    LOG_WARNING
                };
                log_unit_full_errno_field!(
                    m,
                    dep,
                    level,
                    e,
                    "Cannot add dependency job, ignoring: {}",
                    e.message
                );
            }
        }

        if let Err(e) = self.add_dependencies(m, t, unit, job, flags) {
            log_unit_debug_errno_field!(
                m,
                unit,
                e,
                "Cannot add dependency job to transaction, deleting job {}/{t} again: {}",
                m[unit].id,
                e.message
            );
            self.delete_job(m, job, false);
            return Err(e);
        }

        if matches!(t, JobType::Restart | JobType::Stop)
            || (t == JobType::Start && flags.contains(F::PROPAGATE_START_AS_RESTART))
        {
            for dep in m.unit_dependencies(unit, UnitDependencyAtom::PROPAGATE_STOP) {
                // Restart only what is running.
                let nt = if t == JobType::Stop {
                    JobType::Stop
                } else {
                    JobType::TryRestart
                };
                let nt = job_type_collapse(m, nt, dep);
                if nt != JobType::Nop {
                    self.add_if_applicable(m, nt, dep, job, F::MATTERS | order)?;
                }
            }

            if by.is_none() || flags.contains(F::PROCESS_PROPAGATE_STOP_GRACEFUL) {
                for dep in m.unit_dependencies(unit, UnitDependencyAtom::PROPAGATE_STOP_GRACEFUL) {
                    let nt = self.propagate_stop_graceful_type(m, dep);
                    if nt != JobType::Nop {
                        let flags = F::MATTERS | order | F::PROCESS_PROPAGATE_STOP_GRACEFUL;
                        self.add_if_applicable(m, nt, dep, job, flags)?;
                    }
                }
            }
        }

        if t == JobType::Reload {
            self.add_propagate_reload_jobs(m, unit, Some(job), order);
        }
        Ok(())
    }

    /// Ignores that the unit does not support this type of job.
    fn add_if_applicable(
        &mut self,
        m: &mut Manager,
        t: JobType,
        dep: UnitIdx,
        by: JobIdx,
        flags: TransactionAddFlags,
    ) -> Result {
        match self.add_job_and_dependencies(m, t, dep, Some(by), flags) {
            Err(e) if e.errno() != Errno::EBADR => Err(e),
            _ => Ok(()),
        }
    }

    /// What starting the unit pulls in.
    fn add_dependencies(
        &mut self,
        m: &mut Manager,
        t: JobType,
        unit: UnitIdx,
        job: JobIdx,
        flags: TransactionAddFlags,
    ) -> Result {
        use TransactionAddFlags as F;

        if !matches!(t, JobType::Start | JobType::Restart) {
            return Ok(());
        }
        let order = flags & F::IGNORE_ORDER;

        for dep in m.unit_dependencies(unit, UnitDependencyAtom::PULL_IN_START) {
            self.add_if_applicable(m, JobType::Start, dep, job, F::MATTERS | order)?;
        }
        for dep in m.unit_dependencies(unit, UnitDependencyAtom::PULL_IN_START_IGNORED) {
            if let Err(e) = self.add_job_and_dependencies(m, JobType::Start, dep, Some(job), order)
            {
                // Masked, not startable, or not there: no reason to complain.
                let expected = matches!(e.errno(), Errno::ERFKILL | Errno::EBADR | Errno::ENOENT);
                let level = if expected { LOG_DEBUG } else { LOG_WARNING };
                log_unit_full_errno_field!(
                    m,
                    dep,
                    level,
                    e,
                    "Cannot add dependency job, ignoring: {}",
                    e.message
                );
            }
        }
        for dep in m.unit_dependencies(unit, UnitDependencyAtom::PULL_IN_VERIFY) {
            self.add_if_applicable(m, JobType::VerifyActive, dep, job, F::MATTERS | order)?;
        }
        for dep in m.unit_dependencies(unit, UnitDependencyAtom::PULL_IN_STOP) {
            self.add_if_applicable(
                m,
                JobType::Stop,
                dep,
                job,
                F::MATTERS | F::CONFLICTS | order,
            )?;
        }
        for dep in m.unit_dependencies(unit, UnitDependencyAtom::PULL_IN_STOP_IGNORED) {
            if let Err(e) = self.add_job_and_dependencies(m, JobType::Stop, dep, Some(job), order) {
                log_unit_warning!(m, dep, "Cannot add dependency job, ignoring: {}", e.message);
            }
        }
        Ok(())
    }

    fn shall_stop_on_isolate(&self, m: &Manager, u: UnitIdx) -> bool {
        if m[u].ignore_on_isolate || self.has(u) {
            return false;
        }
        // Keep what is triggered by a unit that is kept.
        !m.unit_dependencies(u, UnitDependencyAtom::TRIGGERED_BY)
            .into_iter()
            .any(|other| {
                !unit_active_state(m, other).is_inactive_or_deactivating()
                    && !self
                        .list(other)
                        .iter()
                        .any(|j| m[*j].job_type() == JobType::Stop)
                    && (m[other].ignore_on_isolate || self.has(other))
            })
    }

    /// Stops all units that are not part of the transaction.
    pub fn add_isolate_jobs(&mut self, m: &mut Manager) {
        let by = self.anchor_jobs.first().copied();
        // Skipping aliases.
        let units: Vec<_> = m
            .units
            .iter()
            .filter(|(name, u)| m[**u].id == **name)
            .map(|(_, u)| *u)
            .collect();
        for u in units {
            if (unit_active_state(m, u).is_inactive_or_failed() && m[u].job.is_none())
                || !self.shall_stop_on_isolate(m, u)
            {
                continue;
            }
            if let Err(e) =
                self.add_job_and_dependencies(m, JobType::Stop, u, by, TransactionAddFlags::MATTERS)
            {
                log_unit_warning_errno_field!(
                    m,
                    u,
                    e,
                    "Cannot add isolate job, ignoring: {}",
                    e.message
                );
            }
        }
    }

    /// Stops the units that would start `u` again.
    pub fn add_triggering_jobs(&mut self, m: &mut Manager, u: UnitIdx) {
        // The head is the job that was requested for the unit.
        let by = self.head(u);
        for trigger in m.unit_dependencies(u, UnitDependencyAtom::TRIGGERED_BY) {
            if (unit_active_state(m, trigger).is_inactive_or_failed() && m[trigger].job.is_none())
                || self.has(trigger)
            {
                continue;
            }
            let r = self.add_job_and_dependencies(
                m,
                JobType::Stop,
                trigger,
                by,
                TransactionAddFlags::MATTERS,
            );
            if let Err(e) = r {
                log_unit_warning_errno_field!(
                    m,
                    u,
                    e,
                    "Cannot add triggered by job, ignoring: {}",
                    e.message
                );
            }
        }
    }
}
