use super::*;
use nix::sched::{CloneFlags, unshare};

fn current() -> libc::mode_t {
    let u = umask(Mode::empty());
    umask(u);
    u.bits()
}

#[test]
fn umask_is_restored() {
    // Only that of this thread.
    unshare(CloneFlags::CLONE_FS).unwrap();
    umask(Mode::from_bits_truncate(0o111));
    for mask in [0o123, 0o135, 0o315] {
        let guard = UmaskGuard::new(mask);
        assert_eq!(guard.saved(), 0o111);
        assert_eq!(current(), mask);
        // It does not matter what happens to it meanwhile.
        umask(Mode::empty());
        drop(guard);
        assert_eq!(current(), 0o111);
    }
}
