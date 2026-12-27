use sd_basic::runtime_scope::RuntimeScope;

use super::*;
use crate::job::job_finish_and_invalidate;
use crate::manager::{ManagerTestRunFlags, manager_new};
use crate::unit_serialize::{unit_deserialize_state, unit_serialize_state};

fn manager() -> Box<Manager> {
    let flags = ManagerTestRunFlags::MINIMAL | ManagerTestRunFlags::DONT_OPEN_EXECUTOR;
    manager_new(RuntimeScope::System, flags).expect("no manager for tests")
}

fn targets<const N: usize>(m: &mut Manager, names: [&str; N]) -> [UnitIdx; N] {
    names.map(|name| unit_new_for_name(m, name).expect("no unit"))
}

fn info(m: &Manager, u: UnitIdx, d: UnitDependency, other: UnitIdx) -> Option<UnitDependencyInfo> {
    m[u].dependencies
        .get(&d)
        .and_then(|deps| deps.get(&other))
        .copied()
}

const FILE: UnitDependencyMask = UnitDependencyMask::FILE;
const UDEV: UnitDependencyMask = UnitDependencyMask::UDEV;

#[test]
fn a_dependency_lasts_until_nobody_asks_for_it() {
    let m = &mut *manager();
    let [a, b] = targets(m, ["a.target", "b.target"]);

    assert_eq!(
        unit_add_dependency(m, a, UnitDependency::Wants, b, true, FILE),
        Ok(true)
    );
    assert_eq!(
        unit_add_dependency(m, a, UnitDependency::Wants, b, true, FILE),
        Ok(false)
    );
    assert_eq!(
        unit_add_dependency(m, a, UnitDependency::Wants, b, false, UDEV),
        Ok(true)
    );
    assert_eq!(
        unit_add_dependency(m, a, UnitDependency::After, a, false, FILE),
        Ok(false)
    );

    let forward = info(m, a, UnitDependency::Wants, b).expect("no dependency");
    assert_eq!(
        (forward.origin_mask, forward.destination_mask),
        (FILE | UDEV, UnitDependencyMask::empty())
    );
    let inverse = info(m, b, UnitDependency::WantedBy, a).expect("no inverse dependency");
    assert_eq!(
        (inverse.origin_mask, inverse.destination_mask),
        (UnitDependencyMask::empty(), FILE | UDEV)
    );
    assert!(m[a].has_dependency(UnitDependencyAtom::REFERENCES, b));

    unit_remove_dependencies(m, a, FILE);
    assert_eq!(
        info(m, a, UnitDependency::Wants, b).map(|i| i.origin_mask),
        Some(UDEV)
    );
    assert_eq!(info(m, a, UnitDependency::References, b), None);

    // The one end does not drop what the other end asked for.
    assert_eq!(
        unit_add_dependency(m, b, UnitDependency::WantedBy, a, false, FILE),
        Ok(true)
    );
    unit_remove_dependencies(m, a, UDEV);
    assert_eq!(
        info(m, a, UnitDependency::Wants, b).map(|i| i.destination_mask),
        Some(FILE)
    );
    unit_remove_dependencies(m, b, FILE);
    assert_eq!(info(m, a, UnitDependency::Wants, b), None);
    assert_eq!(info(m, b, UnitDependency::WantedBy, a), None);
}

#[test]
fn an_alias_hands_everything_to_the_other_unit() {
    let m = &mut *manager();
    let [a, b, c, d] = targets(m, ["a.target", "b.target", "c.target", "d.target"]);
    unit_add_dependency(m, a, UnitDependency::After, c, false, FILE).expect("a after c");
    unit_add_dependency(m, b, UnitDependency::After, c, false, UDEV).expect("b after c");
    unit_add_dependency(m, b, UnitDependency::Wants, d, false, FILE).expect("b wants d");
    unit_add_dependency(m, b, UnitDependency::Before, a, false, FILE).expect("b before a");
    unit_add_name(m, b, "e.target").expect("no alias");

    assert_eq!(unit_merge(m, a, b), Ok(()));

    assert_eq!(
        (m[b].load_state, unit_follow_merge(m, b)),
        (UnitLoadState::Merged, a)
    );
    for name in ["a.target", "b.target", "e.target"] {
        assert_eq!(m.unit(name), Some(a), "{name}");
    }
    assert_eq!(
        info(m, a, UnitDependency::After, c).map(|i| i.origin_mask),
        Some(FILE | UDEV)
    );
    assert_eq!(
        info(m, c, UnitDependency::Before, a).map(|i| i.destination_mask),
        Some(FILE | UDEV)
    );
    assert_eq!(
        info(m, a, UnitDependency::Wants, d).map(|i| i.origin_mask),
        Some(FILE)
    );
    assert!(info(m, d, UnitDependency::WantedBy, a).is_some());

    // Nothing is left of the unit itself, neither elsewhere nor as a loop.
    assert!(m[b].dependencies.is_empty());
    for u in [a, c, d] {
        assert!(
            m[u].dependencies
                .values()
                .all(|deps| !deps.contains_key(&b) && !deps.contains_key(&u))
        );
    }

    // Whoever still has the old handle ends up at the right unit.
    assert_eq!(
        unit_add_dependency(m, d, UnitDependency::PartOf, b, false, FILE),
        Ok(true)
    );
    assert!(info(m, d, UnitDependency::PartOf, a).is_some());
}

#[test]
fn units_of_different_kinds_cannot_be_merged() {
    let m = &mut *manager();
    let [a, b, slice] = targets(m, ["a.target", "b.target", "s.slice"]);
    assert_eq!(unit_merge(m, a, slice), Err(Errno::EINVAL));
    assert_eq!(unit_add_name(m, slice, "t.slice"), Err(Errno::EEXIST));
    m[b].load_state = UnitLoadState::Loaded;
    assert_eq!(unit_merge(m, a, b), Err(Errno::EEXIST));
    assert_eq!(unit_add_name(m, a, "b.target"), Err(Errno::EEXIST));
}

#[test]
fn a_unit_is_found_by_every_prefix_of_its_paths() {
    use UnitMountDependencyType::{Requires, Wants};

    let m = &mut *manager();
    let [a] = targets(m, ["a.target"]);
    let units = |m: &Manager, prefix: &str| {
        m.units_needing_mounts_for[Requires as usize]
            .get(prefix)
            .map_or(0, |units| units.len())
    };

    assert_eq!(
        unit_add_mounts_for(m, a, "/var//tmp/", FILE, Requires),
        Ok(())
    );
    assert_eq!(
        unit_add_mounts_for(m, a, "/var/tmp", UDEV, Requires),
        Ok(())
    );
    assert_eq!(
        unit_add_mounts_for(m, a, "tmp", FILE, Requires),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        unit_add_mounts_for(m, a, "/var/../etc", FILE, Wants),
        Err(Errno::EPERM)
    );
    assert_eq!(
        m[a].mounts_for[Requires as usize]
            .keys()
            .collect::<Vec<_>>(),
        ["/var/tmp"]
    );
    assert_eq!(
        ["/var/tmp", "/var", "", "/"].map(|p| units(m, p)),
        [1, 1, 1, 0]
    );

    unit_free(m, a);
    assert!(
        m.units_needing_mounts_for
            .iter()
            .all(|table| table.is_empty())
    );
    assert!(m.units.is_empty() && m.units_by_type.iter().all(|units| units.is_empty()));
}

fn loaded_targets<const N: usize>(m: &mut Manager, names: [&str; N]) -> [UnitIdx; N] {
    let units = targets(m, names);
    for u in units {
        m[u].load_state = UnitLoadState::Loaded;
    }
    units
}

fn never(m: &mut Manager, conditions: fn(&mut Unit) -> &mut Vec<Condition>, u: UnitIdx) {
    let c = Condition::new(
        sd_basic::condition::ConditionType::PathExists,
        "/does/not/exist",
        false,
        false,
    );
    conditions(&mut m[u]).push(c);
}

/// These mean different things to job_run_and_invalidate().
#[test]
fn a_start_fails_with_the_first_reason_against_it() {
    let m = &mut *manager();
    let [a] = targets(m, ["a.target"]);
    let [b, needed] = loaded_targets(m, ["b.target", "needed.target"]);

    assert_eq!(unit_start(m, a, None), Err(Errno::EINVAL));

    unit_add_dependency(m, b, UnitDependency::BindsTo, needed, false, FILE)
        .expect("b binds to needed");
    unit_add_dependency(m, b, UnitDependency::After, needed, false, FILE).expect("b after needed");
    m[b].freezer_state = FreezerState::Frozen;
    never(m, |u| &mut u.asserts, b);
    never(m, |u| &mut u.conditions, b);
    assert_eq!(unit_start(m, b, None), Err(Errno::ECOMM));
    assert!(m[b].condition_timestamp.is_set() && !m[b].assert_timestamp.is_set());
    assert!(unit_find_failed_condition(&m[b]).is_some());

    m[b].conditions.clear();
    assert_eq!(unit_start(m, b, None), Err(Errno::EPROTO));
    m[b].asserts.clear();
    assert_eq!(unit_start(m, b, None), Err(Errno::ENOLINK));
    assert_eq!(unit_start(m, needed, None), Ok(true));
    assert_eq!(unit_start(m, b, None), Err(Errno::EDEADLK));
    m[b].freezer_state = FreezerState::Running;
    assert_eq!(unit_start(m, b, None), Ok(true));
    assert_eq!(unit_start(m, b, None), Err(Errno::EALREADY));

    assert_eq!(unit_stop(m, b), Ok(true));
    assert_eq!(unit_stop(m, b), Err(Errno::EALREADY));
    assert_eq!(unit_reload(m, b), Err(Errno::EBADR));
}

#[test]
fn the_queues_hear_of_units_that_come_and_go() {
    let m = &mut *manager();
    let [a, unneeded, upheld, bound] = loaded_targets(
        m,
        [
            "a.target",
            "unneeded.target",
            "upheld.target",
            "bound.target",
        ],
    );
    m[unneeded].stop_when_unneeded = true;
    unit_add_dependency(m, a, UnitDependency::Wants, unneeded, false, FILE)
        .expect("a wants unneeded");
    unit_add_dependency(m, a, UnitDependency::Upholds, upheld, false, FILE)
        .expect("a upholds upheld");
    unit_add_dependency(m, bound, UnitDependency::BindsTo, a, false, FILE)
        .expect("bound binds to a");

    for u in [a, unneeded, bound] {
        assert_eq!(unit_start(m, u, None), Ok(true));
    }
    assert!(m[a].inactive_exit_timestamp.is_set() && m[a].active_enter_timestamp.is_set());
    assert!(m.start_when_upheld_queue.contains(upheld));

    // Nobody asked for this, so what the unit needs is started afterwards.
    let j = m[upheld].job.expect("no retroactive start");
    assert_eq!(
        (m[j].job_type(), unit_is_upheld_by_active(m, upheld)),
        (JobType::Start, None)
    );
    job_finish_and_invalidate(m, j, JobResult::Canceled, false, false);
    assert_eq!(unit_is_upheld_by_active(m, upheld), Some(a));

    assert!(!unit_is_unneeded(m, unneeded));
    assert_eq!(unit_is_bound_by_inactive(m, bound), None);

    m.stop_when_unneeded_queue.clear();
    m.stop_when_bound_queue.clear();
    assert_eq!(unit_stop(m, a), Ok(true));
    assert!(m[a].active_exit_timestamp.is_set() && m[a].inactive_enter_timestamp.is_set());
    assert!(
        m.stop_when_unneeded_queue.contains(unneeded) && m.stop_when_bound_queue.contains(bound)
    );
    assert!(unit_is_unneeded(m, unneeded));

    // The same the other way round.
    let j = m[bound].job.expect("no retroactive stop");
    assert_eq!(
        (m[j].job_type(), unit_is_bound_by_inactive(m, bound)),
        (JobType::Stop, None)
    );
    job_finish_and_invalidate(m, j, JobResult::Canceled, false, false);
    assert_eq!(unit_is_bound_by_inactive(m, bound), Some(a));
    assert_eq!(m.may_dispatch_stop_notify_queue, Some(true));
}

#[test]
fn a_full_slice_holds_starts_back() {
    let m = &mut *manager();
    let [parent, child] = loaded_targets(m, ["p.slice", "p-c.slice"]);
    unit_add_dependency(m, child, UnitDependency::InSlice, parent, false, FILE).expect("c in p");

    m[parent].slice_mut().concurrency_soft_max = 0;
    assert_eq!(unit_start(m, child, None), Err(Errno::EAGAIN));
    m[parent].slice_mut().concurrency_hard_max = 0;
    assert_eq!(unit_start(m, child, None), Err(Errno::ETOOMANYREFS));
}

#[test]
fn only_an_unused_unit_can_be_collected() {
    let m = &mut *manager();
    let [a] = loaded_targets(m, ["a.target"]);
    assert!(unit_may_gc(m, a));
    m[a].perpetual = true;
    assert!(!unit_may_gc(m, a));
    m[a].perpetual = false;
    assert_eq!(unit_start(m, a, None), Ok(true));
    assert!(!unit_may_gc(m, a));
    assert_eq!(unit_stop(m, a), Ok(true));
    assert!(unit_may_gc(m, a));
}

#[test]
fn the_state_survives_a_reload() {
    let m = &mut *manager();
    let [a] = loaded_targets(m, ["a.target"]);
    assert_eq!(unit_start(m, a, None), Ok(true));
    m[a].transient = true;
    m[a].markers = 1 << 3;
    m[a].freezer_state = FreezerState::FrozenByParent;
    let (id, timestamp) = (m[a].invocation_id, m[a].active_enter_timestamp);
    assert!(!id.is_null());

    let (mut f, mut fds) = (String::new(), FdSet::new());
    assert_eq!(unit_serialize_state(m, a, &mut f, &mut fds, false), Ok(()));
    unit_free(m, a);
    assert!(m.units_by_invocation_id.is_empty());

    let [a] = loaded_targets(m, ["a.target"]);
    let mut lines = f.lines();
    assert_eq!(lines.next(), Some("a.target"));
    assert_eq!(unit_deserialize_state(m, a, &mut lines, &mut fds), Ok(()));
    assert_eq!(lines.next(), None);

    assert_eq!(
        (m[a].invocation_id, m.units_by_invocation_id.get(&id)),
        (id, Some(&a))
    );
    assert_eq!(
        (m[a].active_enter_timestamp, m[a].markers),
        (timestamp, 1 << 3)
    );
    assert_eq!(
        (m[a].transient, m[a].freezer_state),
        (true, FreezerState::FrozenByParent)
    );
    assert_eq!(unit_active_state(m, a), UnitActiveState::Inactive);
    assert_eq!(unit_coldplug(m, a), Ok(()));
    assert_eq!(unit_active_state(m, a), UnitActiveState::Active);
}

#[test]
fn processes_are_watched_by_reference() {
    let m = &mut *manager();
    let [a, b] = targets(m, ["a.target", "b.target"]);
    let (pid, other) = (PidRef::from_pid(1000), PidRef::from_pid(1001));

    assert_eq!(unit_watch_pidref(m, a, &pid, false), Ok(()));
    assert_eq!(unit_watch_pidref(m, a, &pid, false), Ok(()));
    assert_eq!(unit_watch_pidref(m, b, &pid, false), Ok(()));
    assert_eq!(unit_watch_pidref(m, b, &other, false), Ok(()));
    assert_eq!(
        (m[a].pids.len(), m.watch_pids.get(&1000)),
        (1, Some(&vec![a, b]))
    );

    assert_eq!(unit_watch_pidref(m, b, &pid, true), Ok(()));
    assert_eq!(
        (m[a].pids.len(), m.watch_pids.get(&1000)),
        (0, Some(&vec![b]))
    );
    unit_unwatch_all_pids(m, b);
    assert!(m.watch_pids.is_empty() && m[b].pids.is_empty());
}

#[test]
fn a_failure_or_success_starts_other_units() {
    let m = &mut *manager();
    let [a, failure, success] = loaded_targets(m, ["a.target", "failure.target", "success.target"]);
    unit_add_dependency(m, a, UnitDependency::OnFailure, failure, false, FILE).expect("OnFailure=");
    unit_add_dependency(m, a, UnitDependency::OnSuccess, success, false, FILE).expect("OnSuccess=");

    unit_notify(
        m,
        a,
        UnitActiveState::Inactive,
        UnitActiveState::Inactive,
        true,
    );
    assert_eq!((m[failure].job, m[success].job), (None, None));

    unit_notify(
        m,
        a,
        UnitActiveState::Active,
        UnitActiveState::Inactive,
        true,
    );
    let j = m[success].job.expect("OnSuccess= was ignored");
    assert_eq!((m[j].job_type(), m[failure].job), (JobType::Start, None));

    unit_notify(
        m,
        a,
        UnitActiveState::Activating,
        UnitActiveState::Failed,
        true,
    );
    assert!(m[failure].job.is_some() && m.failed_units.contains(&a));
    // The handlers may still want to look at the unit.
    assert!(!unit_may_gc(m, a));
}

#[test]
fn a_state_finishes_the_job_that_asked_for_it() {
    use UnitActiveState as S;

    let job_after = |t, state, os, ns| {
        let m = &mut *manager();
        let [a] = loaded_targets(m, ["a.target"]);
        let j = crate::job::job_new(m, a, t);
        crate::job::job_install(m, j);
        m.jobs.insert(m[j].id, j);
        m[j].state = state;
        m.n_running_jobs = 1;
        unit_notify(m, a, os, ns, true);
        (m[a].job.map(|j| m[j].job_type()), m.n_failed_jobs)
    };
    use crate::job::JobState::{Running, Waiting};

    assert_eq!(
        job_after(JobType::Start, Running, S::Inactive, S::Activating),
        (Some(JobType::Start), 0)
    );
    assert_eq!(
        job_after(JobType::Start, Waiting, S::Inactive, S::Active),
        (None, 0)
    );
    assert_eq!(
        job_after(JobType::Start, Waiting, S::Deactivating, S::Inactive),
        (Some(JobType::Start), 0)
    );
    assert_eq!(
        job_after(JobType::Start, Running, S::Activating, S::Failed),
        (None, 1)
    );
    assert_eq!(
        job_after(JobType::Start, Running, S::Activating, S::Deactivating),
        (Some(JobType::Start), 0)
    );
    assert_eq!(
        job_after(JobType::Stop, Running, S::Deactivating, S::Failed),
        (None, 0)
    );
    assert_eq!(
        job_after(JobType::Stop, Running, S::Deactivating, S::Active),
        (None, 1)
    );
    assert_eq!(
        job_after(JobType::Restart, Running, S::Deactivating, S::Inactive),
        (Some(JobType::Start), 0)
    );
    assert_eq!(
        job_after(JobType::Reload, Running, S::Active, S::Reloading),
        (Some(JobType::Reload), 0)
    );
    assert_eq!(
        job_after(JobType::Reload, Running, S::Reloading, S::Active),
        (None, 0)
    );
}

#[test]
fn transient_settings_are_written_as_upstream_does() {
    use sd_basic::rm_rf::RemoveOnDrop;
    use sd_basic::tmpfile_util::mkdtemp_malloc;

    let dir = mkdtemp_malloc(None).expect("no temporary directory");
    let _cleanup = RemoveOnDrop(Some(dir.clone()));
    let m = &mut *manager();
    m.lookup_paths.transient = Some(dir.clone());
    m.lookup_paths.search_path = vec![dir.clone()];
    let [a] = targets(m, ["a.slice"]);
    let read = |name: &str| std::fs::read_to_string(format!("{dir}/{name}")).expect("no such file");

    let (unit, private) = (
        UnitWriteFlags::RUNTIME,
        UnitWriteFlags::RUNTIME | UnitWriteFlags::PRIVATE,
    );
    assert_eq!(unit_make_transient(m, a), Ok(()));
    for (flags, name, data) in [
        (UnitWriteFlags::empty(), "Checked", "Checked=only"),
        (
            unit | UnitWriteFlags::ESCAPE_SPECIFIERS,
            "Description",
            "Description=100%",
        ),
        (unit, "After", "After=b.target"),
        (private, "CPUWeight", "CPUWeight=5"),
        (private, "TasksMax", "TasksMax=7\n"),
        (unit, "Documentation", "Documentation=man:a(1)"),
    ] {
        assert_eq!(unit_write_setting(m, a, flags, name, data), Ok(()));
    }
    // This is what unit_load() does first.
    m[a].transient_file = None;
    assert_eq!(
        read("a.slice"),
        "# This is a transient unit file, created programmatically via the systemd API. Do not edit.\n\
         [Unit]\n\
         Description=100%%\n\
         After=b.target\n\
         \n\
         [Slice]\n\
         CPUWeight=5\n\
         TasksMax=7\n\
         \n\
         [Unit]\n\
         Documentation=man:a(1)\n"
    );

    assert_eq!(
        unit_write_setting(m, a, private, "CPUWeight", "CPUWeight=9"),
        Ok(())
    );
    assert_eq!(
        read("a.slice.d/50-CPUWeight.conf"),
        "# This is a drop-in unit file extension, created via \"systemctl set-property\"\n\
         # or an equivalent operation. Do not edit.\n\
         [Slice]\n\
         CPUWeight=9\n"
    );
    assert_eq!(
        m[a].dropin_paths,
        [format!("{dir}/a.slice.d/50-CPUWeight.conf")]
    );

    // Neither may survive the unit.
    unit_free(m, a);
    assert_eq!(std::fs::read_dir(&dir).map(Iterator::count).ok(), Some(0));
}
