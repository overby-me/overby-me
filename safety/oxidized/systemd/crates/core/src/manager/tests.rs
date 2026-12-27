//! Tests with a manager that does not touch the system.

use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::unit_def::UnitDependency;
use sd_basic::{Errno, Result};

use super::*;
use crate::unit::{UnitDependencyMask, unit_add_dependency, unit_new_for_name};

/// Is dropped without `manager_free()`, which would talk to the system.
pub(crate) fn test_manager() -> Box<Manager> {
    let flags = ManagerTestRunFlags::MINIMAL | ManagerTestRunFlags::DONT_OPEN_EXECUTOR;
    manager_new(RuntimeScope::System, flags).unwrap()
}

#[test]
fn an_invalid_unit_name_is_refused_with_a_reason() {
    let mut m = test_manager();
    let mut message = |name, path| {
        manager_load_unit_prepare(&mut m, name, path)
            .unwrap_err()
            .message
    };

    assert_eq!(message(Some("foo"), None), "Unit name foo is not valid.");
    assert_eq!(
        message(Some("foo@.service"), None),
        "Unit name foo@.service is missing the instance name."
    );
    assert_eq!(
        message(None, Some("foo.service")),
        "Path foo.service is not absolute."
    );
    assert_eq!(
        message(None, Some("/etc/foo.d/")),
        "Path '/etc/foo.d/' refers to directory, refusing."
    );
    assert!(m.units.is_empty());
}

#[test]
fn a_manager_runs_only_after_its_startup() {
    let mut m = test_manager();
    assert!(!m.is_running());
    m.started = true;
    assert!(m.is_running());
    m.objective = ManagerObjective::Reload;
    assert!(!m.is_running());
}

#[test]
fn users_of_an_id_are_counted() {
    let mut m = test_manager();
    assert_eq!(manager_ref_uid(&mut m, 0, true), Ok(()));
    assert!(m.uid_refs.is_empty(), "root is not tracked");

    // An ID nobody has, and no request to destroy anything.
    let uid = 4_000_000_001;
    for _ in 0..2 {
        manager_ref_uid(&mut m, uid, false).unwrap();
    }
    manager_unref_uid(&mut m, uid, true);
    assert_eq!(
        m.uid_refs[&uid],
        IdRef {
            n_ref: 1,
            destroy_ipc: false
        }
    );
    // Kept for the manager_vacuum() of a reload.
    manager_unref_uid(&mut m, uid, false);
    assert_eq!(
        m.uid_refs[&uid],
        IdRef {
            n_ref: 0,
            destroy_ipc: false
        }
    );

    m.uid_refs.insert(
        uid,
        IdRef {
            n_ref: i32::MAX as u32,
            destroy_ipc: false,
        },
    );
    assert_eq!(manager_ref_uid(&mut m, uid, false), Err(Errno::EOVERFLOW));
}

#[test]
fn clients_cannot_set_variables_of_our_own() {
    let mut m = test_manager();
    let l = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    manager_client_environment_modify(&mut m, &[], &l(&["B=2", "NOTIFY_SOCKET=/x", "A=1"]))
        .unwrap();
    assert_eq!(m.client_environment, ["A=1", "B=2"]);
    manager_client_environment_modify(&mut m, &l(&["A", "B=3"]), &l(&["C=4"])).unwrap();
    assert_eq!(m.client_environment, ["B=2", "C=4"]);

    m.transient_environment = l(&["B=0", "D=5"]);
    let mut env = manager_get_effective_environment(&m);
    env.sort();
    assert_eq!(env, ["B=2", "C=4", "D=5"]);
}

/// All units without a dependency from outside go at once, also if they refer
/// to each other.
#[test]
fn garbage_is_collected_in_cycles() -> Result {
    let mut m = test_manager();
    let m = &mut *m;
    let mut u = |name: &str| unit_new_for_name(m, name).unwrap();
    let (keep, needed, a, b) = (
        u("keep.target"),
        u("needed.target"),
        u("a.target"),
        u("b.target"),
    );
    m[keep].perpetual = true;

    let mask = UnitDependencyMask::FILE;
    unit_add_dependency(m, keep, UnitDependency::Wants, needed, true, mask)?;
    unit_add_dependency(m, a, UnitDependency::Wants, b, true, mask)?;
    unit_add_dependency(m, b, UnitDependency::Wants, a, true, mask)?;
    m.dbus_unit_queue.clear();
    m.cleanup_queue.clear();
    m.gc_unit_queue.clear();
    for u in [a, b, needed, keep] {
        m.gc_unit_queue.prepend(u);
    }

    assert!(queues::manager_dispatch_gc_unit_queue(m) >= 4);
    assert!(m.cleanup_queue.contains(a) && m.cleanup_queue.contains(b));
    assert!(!m.cleanup_queue.contains(needed) && !m.cleanup_queue.contains(keep));
    Ok(())
}
