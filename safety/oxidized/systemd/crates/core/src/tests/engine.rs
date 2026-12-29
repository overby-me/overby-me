//! `src/test/test-engine.c` and `src/test/test-sched-prio.c`, with upstream's units

use super::tests::test_manager;
use super::*;
use crate::job::JobType;
use crate::manager_dump::{manager_dump_jobs, manager_dump_units};
use crate::unit::{
    UnitDependencyMask as Mask, unit_add_dependency, unit_add_dependency_by_name, unit_merge,
    unit_new_for_name, unit_remove_dependencies, unit_set_slice,
};
use crate::unit_dependency_atom::{UnitDependencyAtom as Atom, unit_dependency_to_atom};
use sd_basic::Errno;
use sd_basic::log::LOG_ERR;
use sd_basic::unit_def::{JobMode, ServiceState, UnitDependency};

/// With the units of one of upstream's directories, and no others.
fn manager_with(directory: &str) -> Box<Manager> {
    let mut m = test_manager();
    let path = format!("{}/src/tests/{directory}", env!("CARGO_MANIFEST_DIR"));
    m.lookup_paths.search_path = vec![path];
    m
}

fn load(m: &mut Manager, name: &str) -> UnitIdx {
    manager_load_startable_unit_or_warn(m, Some(name), None, LOG_ERR)
        .unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// Upstream prints both after each step, for whoever reads it. Here it only must not fail.
fn dump(m: &mut Manager) {
    manager_dump_units(m, &mut String::new(), &[], "\t");
    manager_dump_jobs(m, &mut String::new(), &[], "\t");
}

fn add(m: &mut Manager, kind: JobType, u: UnitIdx, mode: JobMode) -> sd_basic::Result {
    let r = manager_add_job(m, kind, u, mode);
    dump(m);
    r.map(drop).map_err(|e| e.errno())
}

#[test]
fn transactions() {
    use JobMode::{Fail, Replace};
    use JobType::{Restart, Start, Stop};
    const CYCLE_OR_CONFLICT: sd_basic::Result = Err(Errno::EDEADLK);

    let mut manager = manager_with("test-engine");
    let m = &mut *manager;
    let [a, b, c] = ["a.service", "b.service", "c.service"].map(|name| load(m, name));

    // Trivial
    assert_eq!(add(m, Start, c, Replace), Ok(()));

    // Cycles in the order: one that cannot be broken, and one that can
    manager_clear_jobs(m);
    let [d, e] = ["d.service", "e.service"].map(|name| load(m, name));
    assert_eq!(add(m, Start, d, Replace), CYCLE_OR_CONFLICT);
    assert_eq!(add(m, Start, e, Replace), Ok(()));
    // The same again
    assert_eq!(add(m, Start, e, Fail), Ok(()));

    // One that gets into the way of the jobs that are there
    let g = load(m, "g.service");
    assert_eq!(add(m, Start, g, Fail), CYCLE_OR_CONFLICT);
    assert_eq!(add(m, Start, g, Replace), Ok(()));

    // Types of jobs that can be merged, and that cannot
    assert_eq!(add(m, Stop, g, Fail), CYCLE_OR_CONFLICT);
    assert_eq!(add(m, Restart, g, Fail), Ok(()));
    assert_eq!(add(m, Stop, g, Replace), Ok(()));

    // One that cannot be merged, of a unit that is only wanted
    let h = load(m, "h.service");
    assert_eq!(add(m, Start, h, Fail), Ok(()));

    // Order of start and stop jobs, with a cycle in the execution
    manager_clear_jobs(m);
    let i = load(m, "i.service");
    m[a].service_mut().state = ServiceState::Running;
    m[d].service_mut().state = ServiceState::Running;
    assert_eq!(add(m, Start, i, Fail), Ok(()));
    let has_job = |m: &Manager, u: UnitIdx, kind| m[u].job.is_some_and(|j| m[j].kind == Some(kind));
    assert!(has_job(m, a, Stop) && has_job(m, d, Stop) && has_job(m, b, Start));

    // A cycle of two
    manager_clear_jobs(m);
    let a_conj = load(m, "a-conj.service");
    m[a].service_mut().state = ServiceState::Dead;
    assert_eq!(add(m, Start, a_conj, Replace), CYCLE_OR_CONFLICT);
}

#[test]
fn dependencies_by_origin() {
    let mut manager = manager_with("test-engine");
    let m = &mut *manager;
    let [a, b, c] = ["a.service", "b.service", "c.service"].map(|name| load(m, name));
    let reload = |m: &Manager, from: UnitIdx, to: UnitIdx| {
        let has = |u: UnitIdx, d, other| {
            m[u].dependencies
                .get(&d)
                .is_some_and(|l| l.contains_key(&other))
        };
        let both = (
            has(from, UnitDependency::PropagatesReloadTo, to),
            has(to, UnitDependency::ReloadPropagatedFrom, from),
        );
        assert_eq!(both.0, both.1);
        both.0
    };
    assert!(!reload(m, a, b) && !reload(m, a, c));

    let kind = UnitDependency::PropagatesReloadTo;
    unit_add_dependency(m, a, kind, b, true, Mask::UDEV).unwrap();
    unit_add_dependency(m, a, kind, c, true, Mask::PROC_SWAP).unwrap();
    assert!(reload(m, a, b) && reload(m, a, c));
    unit_remove_dependencies(m, a, Mask::UDEV);
    assert!(!reload(m, a, b) && reload(m, a, c));
    unit_remove_dependencies(m, a, Mask::PROC_SWAP);
    assert!(!reload(m, a, b) && !reload(m, a, c));
}

/// `foo-.service.d/` is for all units whose name begins like that.
#[test]
fn drop_ins_of_a_prefix() {
    let mut manager = manager_with("test-engine");
    let m = &mut *manager;
    let u = load(m, "unit-with-multiple-dashes.service");
    assert_eq!(
        m[u].documentation,
        ["man:test", "man:override2", "man:override3"]
    );
    assert_eq!(m[u].description.as_deref(), Some("override4"));
}

#[test]
fn merging() {
    let mut manager = manager_with("test-engine");
    let m = &mut *manager;
    let a = load(m, "a.service");
    let stub = unit_new_for_name(m, "merged.service").unwrap();
    for (d, name) in [
        (UnitDependency::After, "basic.target"),
        (UnitDependency::After, "quux.target"),
        (UnitDependency::After, "-.slice"),
        (UnitDependency::Requires, "non-existing.mount"),
        (UnitDependency::OnFailure, "non-existing-on-failure.target"),
        (UnitDependency::OnSuccess, "non-existing-on-success.target"),
    ] {
        unit_add_dependency_by_name(m, stub, d, name, true, Mask::FILE).unwrap();
    }
    assert_eq!(unit_merge(m, a, stub), Ok(()));
    dump(m);

    let named = |m: &Manager, name: &str| m.unit(name).unwrap();
    let has = |m: &Manager, atom, name: &str| m[a].has_dependency(atom, named(m, name));
    assert!(has(m, Atom::AFTER, "basic.target"));
    assert!(has(m, Atom::AFTER, "quux.target"));
    assert!(has(m, Atom::AFTER, "-.slice"));
    assert!(has(m, Atom::PULL_IN_START, "non-existing.mount"));
    assert!(has(
        m,
        Atom::RETROACTIVE_START_REPLACE,
        "non-existing.mount"
    ));
    assert!(has(m, Atom::ON_FAILURE, "non-existing-on-failure.target"));
    assert!(has(m, Atom::ON_SUCCESS, "non-existing-on-success.target"));
    let on_failure = named(m, "non-existing-on-failure.target");
    assert!(m[on_failure].has_dependency(Atom::ON_FAILURE_OF, a));
    let on_success = named(m, "non-existing-on-success.target");
    assert!(m[on_success].has_dependency(Atom::ON_SUCCESS_OF, a));
    for atom in [
        Atom::ON_FAILURE,
        Atom::ON_SUCCESS,
        Atom::ON_FAILURE_OF,
        Atom::ON_SUCCESS_OF,
    ] {
        assert!(!has(m, atom, "basic.target"));
    }
    assert!(!has(
        m,
        Atom::PROPAGATES_RELOAD_TO,
        "non-existing-on-failure.target"
    ));
    assert!(m[a].has_name("a.service") && m[a].has_name("merged.service"));

    // Each of them once
    let count = |m: &Manager, atom, name: &str| {
        let other = named(m, name);
        m[a].dependencies_with(atom)
            .into_iter()
            .filter(|u| *u == other)
            .count()
    };
    for (atom, name) in [
        (Atom::AFTER, "basic.target"),
        (Atom::AFTER, "quux.target"),
        (Atom::AFTER, "-.slice"),
        (Atom::ON_FAILURE, "non-existing-on-failure.target"),
        (Atom::PULL_IN_START, "non-existing.mount"),
    ] {
        assert_eq!(count(m, atom, name), 1, "{name}");
    }
}

/// Upstream also has a table back from the atoms, which ours does without.
#[test]
fn all_atoms_are_in_use() {
    let used = UnitDependency::ALL
        .iter()
        .fold(Atom::empty(), |all, d| all | unit_dependency_to_atom(*d));
    assert_eq!(used, Atom::all());
}

#[test]
fn only_the_last_slice_counts() {
    let mut manager = manager_with("test-engine");
    let m = &mut *manager;
    let [tomato, sauce, fruit, zupa] =
        ["tomato.service", "sauce.slice", "fruit.slice", "zupa.slice"]
            .map(|name| unit_new_for_name(m, name).unwrap());
    for slice in [sauce, fruit, zupa] {
        unit_set_slice(m, tomato, slice).unwrap();
    }
    assert_eq!(m[tomato].slice_idx(), Some(zupa));
    for (slice, expected) in [(sauce, false), (fruit, false), (zupa, true)] {
        for atom in [Atom::IN_SLICE, Atom::REFERENCES] {
            assert_eq!(m[tomato].has_dependency(atom, slice), expected);
        }
        for atom in [Atom::SLICE_OF, Atom::REFERENCED_BY] {
            assert_eq!(m[slice].has_dependency(atom, tomato), expected);
        }
    }
}

#[test]
fn sched_prio() {
    const SCHED_EXT: i32 = 7;
    let mut manager = manager_with("test-sched-prio");
    let m = &mut *manager;
    for (name, policy, priority) in [
        ("sched_idle_ok.service", libc::SCHED_OTHER, 0),
        // Kept, since a policy may follow that it is for. Upstream looks at the unit above again.
        ("sched_idle_bad.service", libc::SCHED_OTHER, 1),
        // The policy without a priority has the lowest that it may have.
        ("sched_rr_ok.service", libc::SCHED_RR, 1),
        // 0 and 100 are ignored.
        ("sched_rr_bad.service", libc::SCHED_RR, 1),
        ("sched_rr_change.service", libc::SCHED_RR, 99),
        ("sched_ext_ok.service", SCHED_EXT, 0),
    ] {
        let u = load(m, name);
        let c = m[u].exec_context.as_ref().unwrap();
        assert_eq!(
            (c.cpu_sched_policy, c.cpu_sched_priority),
            (policy, priority),
            "{name}"
        );
    }
}
