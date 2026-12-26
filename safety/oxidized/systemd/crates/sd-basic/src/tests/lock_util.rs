use super::*;
use crate::time::{USEC_PER_MSEC, now};
use alone::alone;
use helpers::TempDir;
use nix::sched::{CloneFlags, unshare};

#[path = "alone.rs"]
mod alone;
#[path = "fs_helpers.rs"]
mod helpers;

#[test]
fn make_lock_file_test() {
    // A child that another test forks meanwhile would hold on to our locks until it executes.
    if !alone(module_path!(), "make_lock_file_test") {
        return;
    }
    let t = TempDir::new();
    let lock = |operation| make_lock_file_at(t.fd(), "lock", operation);
    let exists = || std::fs::exists(t.p("/lock")).unwrap();
    let nonblocking = libc::LOCK_EX | libc::LOCK_NB;

    let lock1 = lock(libc::LOCK_EX).unwrap();
    assert!(exists());
    assert_eq!(lock(nonblocking).map(drop), Err(Errno::EBUSY));
    drop(lock1);
    assert!(!exists());
    drop(lock(libc::LOCK_EX).unwrap());

    // Whoever is the last to share it removes it.
    let lock1 = lock(libc::LOCK_SH).unwrap();
    let lock2 = lock(libc::LOCK_SH).unwrap();
    drop(lock1);
    assert!(exists());
    drop(lock2);
    assert!(!exists());

    // Only this thread changes its directory.
    unshare(CloneFlags::CLONE_FS).unwrap();
    nix::unistd::fchdir(t.fd()).unwrap();
    let _lock = lock(libc::LOCK_EX).unwrap();
    assert_eq!(
        make_lock_file("lock", nonblocking).map(drop),
        Err(Errno::EBUSY)
    );
}

/// Upstream passes a type to its test, too, but then only ever uses BSD locks. Open file description
/// locks need a file that is open for writing.
#[test]
fn lock_generic_with_timeout_test() {
    if !alone(module_path!(), "lock_generic_with_timeout_test") {
        return;
    }
    let t = TempDir::new();
    std::fs::write(t.p("/file"), "").unwrap();
    let open = || {
        std::fs::File::options()
            .read(true)
            .write(true)
            .open(t.p("/file"))
            .unwrap()
    };
    let timeout = 200 * USEC_PER_MSEC;
    for kind in [LockType::Bsd, LockType::Unposix] {
        let (a, b) = (open(), open());
        let (a, b) = (a.as_fd(), b.as_fd());
        let nonblocking = libc::LOCK_EX | libc::LOCK_NB;
        lock_generic(a, kind, libc::LOCK_EX).unwrap();
        assert_eq!(lock_generic(b, kind, nonblocking), Err(Errno::EAGAIN));
        let start = now(libc::CLOCK_MONOTONIC);
        assert_eq!(
            lock_generic_with_timeout(b, kind, libc::LOCK_EX, timeout),
            Err(Errno::ETIMEDOUT)
        );
        assert!(now(libc::CLOCK_MONOTONIC) - start >= timeout);
        lock_generic(a, kind, libc::LOCK_UN).unwrap();
        assert_eq!(
            lock_generic_with_timeout(b, kind, libc::LOCK_EX, timeout),
            Ok(())
        );
        assert_eq!(lock_generic(a, kind, nonblocking), Err(Errno::EAGAIN));

        // The lock a child waited for is ours as well.
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(50));
                lock_generic(b, kind, libc::LOCK_UN).unwrap();
            });
            assert_eq!(
                lock_generic_with_timeout(a, kind, libc::LOCK_EX, 100 * timeout),
                Ok(())
            );
        });
        assert_eq!(lock_generic(b, kind, nonblocking), Err(Errno::EAGAIN));
    }
    let f = open();
    assert_eq!(
        lock_generic_with_timeout(f.as_fd(), LockType::Posix, libc::LOCK_EX, 0),
        Err(Errno::EOPNOTSUPP)
    );
}
