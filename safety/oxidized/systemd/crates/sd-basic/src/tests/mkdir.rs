use super::*;
use crate::capability_util::capability_bounding_set_drop;
use crate::fs_util::touch;
use crate::process_util::{ForkFlags, ForkResult, pidref_safe_fork};
use crate::stat_util::is_dir;
use crate::time::{USEC_PER_HOUR, USEC_PER_SEC};
use crate::user_util::{GID_INVALID, UID_INVALID};
use alone::alone;
use helpers::TempDir;
use std::os::unix::fs::{MetadataExt, symlink};

#[path = "alone.rs"]
mod alone;
#[path = "fs_helpers.rs"]
mod helpers;

const NONE: MkdirFlags = MkdirFlags::empty();

fn p_safe(prefix: &str, p: &str) -> Result {
    mkdir_p_safe(Some(prefix), p, 0o755, UID_INVALID, GID_INVALID, NONE)
}

fn parents_safe(prefix: &str, p: &str) -> Result {
    mkdir_parents_safe(Some(prefix), p, 0o755, UID_INVALID, GID_INVALID, NONE)
}

fn is_real_dir(p: &str) -> bool {
    is_dir(p, false) == Ok(true) && is_dir(p, true) == Ok(true)
}

fn is_link_to_dir(p: &str) -> bool {
    is_dir(p, false) == Ok(false) && is_dir(p, true) == Ok(true)
}

#[test]
fn mkdir_p_safe_test() {
    let t = TempDir::new();
    mkdir_p(&t.p("/run/aaa/bbb"), 0o755).unwrap();
    assert!(is_real_dir(&t.p("/run/aaa/bbb")));
    p_safe(&t.path, &t.p("/run/ccc/ddd")).unwrap();
    assert!(is_real_dir(&t.p("/run/ccc/ddd")));

    let p = t.p("/var/run");
    parents_safe(&t.path, &p).unwrap();
    symlink("../run", &p).unwrap();
    assert!(is_link_to_dir(&p));
    let safe = |flags| mkdir_safe(&p, 0o755, UID_INVALID, GID_INVALID, flags);
    assert_eq!(safe(NONE), Err(Errno::ENOTDIR));
    assert_eq!(safe(MkdirFlags::IGNORE_EXISTING), Ok(()));
    assert_eq!(safe(MkdirFlags::FOLLOW_SYMLINK), Ok(()));
    assert!(is_link_to_dir(&p));
    p_safe(&t.path, &t.p("/var/run/hoge/foo/baz")).unwrap();
    assert!(is_real_dir(&t.p("/var/run/hoge/foo/baz")));

    assert_eq!(
        p_safe(&t.p("/not-exists"), &t.p("/not-exists/aaa")),
        Err(Errno::ENOENT)
    );
    touch(&t.p("/regular-file")).unwrap();
    assert_eq!(
        p_safe(&t.p("/regular-file"), &t.p("/regular-file/aaa")),
        Err(Errno::ENOTDIR)
    );

    // What a dangling symlink points to is created.
    symlink("aaa", t.p("/symlink")).unwrap();
    p_safe(&t.path, &t.p("/symlink/hoge/foo")).unwrap();
    assert!(is_real_dir(&t.p("/symlink/hoge/foo")));
    assert!(is_real_dir(&t.p("/aaa/hoge/foo")));
    assert_eq!(
        p_safe(&t.path, "/tmp/test-mkdir-outside"),
        Err(Errno::EINVAL)
    );
}

#[test]
fn mkdir_below_a_directory_without_permissions() {
    if !alone(
        module_path!(),
        "mkdir_below_a_directory_without_permissions",
    ) {
        return;
    }
    let t = TempDir::new();
    let p = t.p("/zero-mode/should-fail-to-create-child");
    mkdir_parents_safe(Some(&t.path), &p, 0, UID_INVALID, GID_INVALID, NONE).unwrap();
    let flags = ForkFlags::DEATHSIG_SIGTERM | ForkFlags::WAIT | ForkFlags::LOG;
    if let ForkResult::Child(_) = pidref_safe_fork("(test-mkdir-no-cap)", flags).unwrap() {
        let _ = capability_bounding_set_drop(0, true);
        let r = mkdir_p_safe(Some(&t.path), &p, 0, UID_INVALID, GID_INVALID, NONE);
        // SAFETY: a forked child must not run the exit handlers of its parent.
        unsafe { libc::_exit((r != Err(Errno::EACCES)).into()) }
    }
}

#[test]
fn mkdir_p_root_test() {
    let t = TempDir::new();
    let mkdir =
        |root: &str, p| mkdir_p_root(Some(root), p, UID_INVALID, GID_INVALID, 0o755).map(drop);
    mkdir(&t.path, "/run/aaa/bbb").unwrap();
    assert!(is_real_dir(&t.p("/run/aaa/bbb")));
    parents_safe(&t.path, &t.p("/var/run")).unwrap();
    symlink("../run", t.p("/var/run")).unwrap();
    mkdir(&t.path, "/var/run/hoge/foo/baz").unwrap();
    assert!(is_real_dir(&t.p("/var/run/hoge/foo/baz")));
    assert_eq!(mkdir(&t.p("/not-exists"), "/aaa"), Err(Errno::ENOENT));
    touch(&t.p("/regular-file")).unwrap();
    assert_eq!(mkdir(&t.p("/regular-file"), "/aaa"), Err(Errno::ENOTDIR));
}

#[test]
fn mkdir_p_root_full_test() {
    let t = TempDir::new();
    let times = |p: &str| {
        std::fs::metadata(p)
            .map(|m| (m.mtime(), m.atime()))
            .unwrap()
    };
    let mkdir =
        |root, p: &str, ts| mkdir_p_root_full(root, p, UID_INVALID, GID_INVALID, 0o755, ts, None);
    mkdir(Some(t.path.as_str()), "/foo", 2 * USEC_PER_SEC).unwrap();
    assert!(is_real_dir(&t.p("/foo")));
    assert_eq!(times(&t.p("/foo")), (2, 2));
    // Parents that are created get the timestamp as well.
    mkdir(None, &t.p("/dir-not-exists/foo"), 90 * USEC_PER_HOUR).unwrap();
    assert!(is_real_dir(&t.p("/dir-not-exists/foo")));
    assert_eq!(times(&t.p("/dir-not-exists")), (90 * 60 * 60, 90 * 60 * 60));
}
