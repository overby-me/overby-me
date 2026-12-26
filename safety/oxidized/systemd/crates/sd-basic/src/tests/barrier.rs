use super::*;
use std::time::{Duration, Instant};

const STEP: Duration = Duration::from_millis(100);

/// Runs both sides, the child in a process of its own, as upstream's TEST_BARRIER().
fn both(child: impl FnOnce(&mut Barrier) -> bool, parent: impl FnOnce(&mut Barrier) -> bool) {
    // The children of other tests would hold our pipe open.
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _lock = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut b = Barrier::new().unwrap();
    // SAFETY: the child only uses the barrier and exits without running handlers.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0);
    if pid == 0 {
        b.set_role(BarrierRole::Child);
        let ok = child(&mut b);
        drop(b);
        // SAFETY: plain system call.
        unsafe { libc::_exit(if ok { 42 } else { 1 }) };
    }
    b.set_role(BarrierRole::Parent);
    let ok = parent(&mut b);
    let mut status = 0;
    // SAFETY: the pointer refers to a live integer.
    assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
    assert!(
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 42,
        "child failed: {status:#x}"
    );
    assert!(ok);
}

fn sleep() -> bool {
    std::thread::sleep(STEP);
    true
}

#[test]
fn sync() {
    both(|b| sleep() && b.place(), |b| b.place() && b.sync());
}

#[test]
fn wait_next_waits() {
    both(
        |b| sleep() && b.place() && b.wait_next(),
        |b| {
            let start = Instant::now();
            b.wait_next() && start.elapsed() >= STEP / 2 && b.place()
        },
    );
}

#[test]
fn wait_next_twice() {
    both(
        |b| b.place() && sleep() && b.place(),
        |b| b.wait_next() && b.wait_next(),
    );
}

#[test]
fn sync_counts() {
    both(
        |b| b.place() && b.sync() && b.place() && b.sync(),
        |b| b.place() && b.sync() && b.place() && b.sync(),
    );
}

#[test]
fn abort_is_seen() {
    both(
        |b| sleep() && b.abort() && !b.place() && !b.wait_next(),
        |b| !b.wait_next() && !b.place() && !b.sync() && !b.abort(),
    );
}

#[test]
fn exit_is_an_abort() {
    both(
        |_| true,
        |b| b.wait_abortion() && !b.place() && b.they_aborted(),
    );
}

#[test]
fn a_barrier_outlives_its_side() {
    both(
        |b| b.place(),
        |b| sleep() && b.wait_next() && !b.wait_next(),
    );
}
