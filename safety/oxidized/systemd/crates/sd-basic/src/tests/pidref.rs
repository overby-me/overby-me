// Copies of the constants are as good as the constants.
#![allow(clippy::borrow_interior_mutable_const)]

use super::*;
use crate::process_util::{ForkFlags, ForkResult, pidref_safe_fork};

#[path = "alone.rs"]
mod alone;
use alone::{alone, forked};

/// A child that does nothing until it gets a signal.
fn frozen() -> PidRef {
    let flags = ForkFlags::DEATHSIG_SIGKILL | ForkFlags::RESET_SIGNALS | ForkFlags::FREEZE;
    match pidref_safe_fork("(test-pidref)", flags) {
        Ok(ForkResult::Parent(child)) => child,
        r => panic!("{r:?}"),
    }
}

fn someone_else() -> PidRef {
    PidRef::from_pid(getpid_cached() + 1)
}

#[test]
fn equality_needs_the_same_process() {
    let (null, one, two) = (PidRef::NULL, PidRef::from_pid(1), PidRef::from_pid(2));
    assert!(!pidref_is_set(&null) && pidref_is_set(&one));
    assert!(pidref_equal(&null, &PidRef::NULL));
    assert!(!pidref_equal(&null, &one) && !pidref_equal(&one, &null));
    assert!(pidref_equal(&one, &PidRef::from_pid(1)));
    assert!(!pidref_equal(&one, &two));

    let mut sorted = [PidRef::AUTOMATIC, two, null, one];
    sorted.sort_by(pidref_compare_func);
    assert_eq!(sorted.map(|p| p.pid), [0, PID_AUTOMATIC, 1, 2]);
}

#[test]
fn references_to_ourselves_are_recognised() {
    let own = getpid_cached();
    for p in [
        pidref_set_self(),
        pidref_set_pid(0),
        pidref_set_pid(own),
        pidref_set_pidstr(&own.to_string()),
        Ok(PidRef::from_pid(own)),
    ] {
        let p = p.unwrap();
        assert!(pidref_is_self(&p));
        assert!(pidref_equal(&p, &PidRef::from_pid(own)));
        assert!(!pidref_equal(&p, &someone_else()));
        assert!(pidref_is_self(&p.clone()));
        assert_eq!(pidref_verify(&p), Ok(p.fd.is_some()));
    }
    assert!(!pidref_is_self(&PidRef::NULL) && !pidref_is_self(&someone_else()));
    assert_eq!(pidref_set_pid(-1), Err(Errno::ESRCH));
    assert_eq!(pidref_set_pidstr("foo"), Err(Errno::EINVAL));
    assert_eq!(
        pidref_set_parent().unwrap().pid,
        nix::unistd::getppid().as_raw()
    );

    let init = pidref_set_pid(1).unwrap();
    assert!(
        pidref_equal(&init, &PidRef::from_pid(1)) && !pidref_equal(&init, &PidRef::from_pid(2))
    );
    assert!(pidref_equal(&init.clone(), &init));
}

#[test]
fn a_pidfd_is_enough() {
    let a = pidref_set_self().unwrap();
    let Some(fd) = a.pidfd() else { return };
    let mut b = pidref_set_pidfd(fd).unwrap();
    assert!(pidref_equal(&a, &b));
    let c = pidref_set_pidfd_consume(b.take().fd.unwrap()).unwrap();
    assert!(pidref_equal(&a, &c));
    assert!(!pidref_is_set(&b));

    if pidref_acquire_pidfd_id(&a).is_ok() {
        let id = a.fd_id.get();
        assert!(pidref_equal(
            &pidref_set_pid_and_pidfd_id(a.pid, id).unwrap(),
            &a
        ));
        assert_eq!(
            pidref_set_pid_and_pidfd_id(a.pid, id + 1),
            Err(Errno::ESRCH)
        );
    }
    assert_eq!(
        pidref_acquire_pidfd_id(&PidRef::from_pid(1)),
        Err(Errno::ENOMEDIUM)
    );
}

#[test]
fn unset_automatic_and_remote_references_cannot_be_used() {
    let own = PidRef::from_pid(getpid_cached());
    assert_eq!(pidref_verify(&PidRef::NULL), Err(Errno::ESRCH));
    assert_eq!(pidref_verify(&PidRef::from_pid(1)), Ok(true));
    assert_eq!(pidref_verify(&own), Ok(false));

    assert!(
        pidref_is_automatic(&PidRef::AUTOMATIC) && pidref_is_set_or_automatic(&PidRef::AUTOMATIC)
    );
    assert!(
        !pidref_is_set(&PidRef::AUTOMATIC) && !crate::process_util::pid_is_valid(PID_AUTOMATIC)
    );
    for p in [&PidRef::NULL, &PidRef::from_pid(1), &own] {
        assert!(!pidref_is_automatic(p) && !pidref_is_remote(p));
    }
    assert!(!pidref_is_remote(&PidRef::AUTOMATIC));

    let remote = PidRef {
        pid: 1,
        fd: None,
        remote: true,
        fd_id: Cell::new(4711),
    };
    assert!(pidref_is_set(&remote) && pidref_is_remote(&remote) && !pidref_is_automatic(&remote));
    assert!(!pidref_equal(&remote, &PidRef::from_pid(1)));
    let e = Err(Errno::EREMOTE);
    assert_eq!(pidref_kill(&remote, libc::SIGTERM), e);
    assert_eq!(pidref_kill_and_sigcont(&remote, libc::SIGTERM), e);
    assert_eq!(pidref_wait_for_terminate(&remote).map(drop), e);
    assert_eq!(pidref_verify(&remote).map(drop), e);
}

#[test]
fn signals_end_children() {
    if !alone(module_path!(), "signals_end_children") {
        return;
    }
    let ended = |kill: &dyn Fn(&PidRef) -> Result, signal| {
        for with_pidfd in [true, false] {
            let mut child = frozen();
            if !with_pidfd {
                child.fd = None;
            }
            kill(&child).unwrap();
            let status = pidref_wait_for_terminate(&child).unwrap();
            assert_eq!(
                status,
                WaitStatus {
                    pid: child.pid,
                    code: libc::CLD_KILLED,
                    status: signal
                }
            );
            assert_eq!(pidref_kill(&child, libc::SIGTERM), Err(Errno::ESRCH));
        }
    };
    ended(&|p| pidref_kill(p, libc::SIGKILL), libc::SIGKILL);
    ended(
        &|p| pidref_kill_and_sigcont(p, libc::SIGTERM),
        libc::SIGTERM,
    );
    ended(&|p| pidref_sigqueue(p, libc::SIGTERM, 42), libc::SIGTERM);

    let child = frozen();
    let copy = child.clone();
    drop(KillOnDrop {
        pidref: child,
        signal: libc::SIGKILL,
    });
    assert_eq!(pidref_verify(&copy), Err(Errno::ESRCH));
}

#[test]
fn waiting_can_time_out() {
    if !alone(module_path!(), "waiting_can_time_out") {
        return;
    }
    let child = KillOnDrop {
        pidref: frozen(),
        signal: libc::SIGKILL,
    };
    if child.pidref.fd.is_none() {
        return;
    }
    assert_eq!(
        pidref_wait_for_terminate_full(&child.pidref, 20_000),
        Err(Errno::ETIMEDOUT)
    );
    pidref_kill(&child.pidref, libc::SIGKILL).unwrap();
    let status = pidref_wait_for_terminate_full(&child.pidref, 5_000_000).unwrap();
    assert_eq!(
        (status.code, status.status),
        (libc::CLD_KILLED, libc::SIGKILL)
    );
    let init = PidRef::from_pid(1);
    assert_eq!(
        pidref_wait_for_terminate_full(&init, 100),
        Err(Errno::ECHILD)
    );
    assert_eq!(
        pidref_wait_for_terminate_full(&someone_else(), 100),
        Err(Errno::ENOMEDIUM)
    );
}

#[test]
fn queued_signals_carry_a_value() {
    if !alone(module_path!(), "queued_signals_carry_a_value") {
        return;
    }
    // The signal goes to the process, where a thread that does not block it would get it.
    forked(|| {
        let _block = crate::signal_util::BlockSignals::new(&[libc::SIGUSR1]).unwrap();
        let own = pidref_set_self().unwrap();
        for p in [&own, &PidRef::from_pid(own.pid)] {
            pidref_sigqueue(p, libc::SIGUSR1, -4711).unwrap();
            let set = crate::signal_util::sigset_new(&[libc::SIGUSR1]).unwrap();
            // SAFETY: valid pointers; the kernel fills in the members read here.
            unsafe {
                let mut si: libc::siginfo_t = std::mem::zeroed();
                assert_eq!(libc::sigwaitinfo(&set, &mut si), libc::SIGUSR1);
                assert_eq!(
                    (si.si_code, si.si_pid(), si.si_uid()),
                    (libc::SI_QUEUE, own.pid, libc::getuid())
                );
                assert_eq!(si.si_value().sival_ptr as usize as i32, -4711);
            }
        }
    });
}
