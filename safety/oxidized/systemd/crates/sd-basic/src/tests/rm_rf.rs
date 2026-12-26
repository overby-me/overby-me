use super::*;
use crate::tmpfile_util::mkdtemp_malloc;
use RemoveFlags as F;
use std::os::unix::fs::PermissionsExt;

fn chmod(p: &str, m: u32) {
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
}

fn mode_of(p: &str) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o7777
}

fn exists(p: &str) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

#[test]
fn chmod_gives_access_where_it_is_missing() {
    if nix::unistd::getuid().is_root() {
        return;
    }
    let d = mkdtemp_malloc(Some("/tmp/test-rm-rf.XXXXXX")).unwrap();
    let _cleanup = RemoveOnDrop(Some(d.clone()));
    let [a, b, x, y] = ["a", "a/b", "x", "x/y"].map(|n| format!("{d}/{n}"));
    let make_xy = || {
        std::fs::create_dir(&x).unwrap();
        std::fs::write(&y, "").unwrap();
    };

    make_xy();
    chmod(&y, 0o400);
    chmod(&x, 0o500);
    chmod(&d, 0o500);
    assert_eq!(rm_rf(&d, F::PHYSICAL), Err(Errno::EACCES));
    assert!(exists(&d) && exists(&x) && exists(&y));

    assert_eq!(rm_rf(&d, F::PHYSICAL | F::CHMOD), Ok(()));
    assert!(exists(&d) && !exists(&x));

    std::fs::create_dir_all(&b).unwrap();
    make_xy();
    for (p, m) in [(&b, 0), (&a, 0), (&y, 0), (&x, 0), (&d, 0o500)] {
        chmod(p, m);
    }
    let flags = F::PHYSICAL | F::CHMOD | F::CHMOD_RESTORE;
    assert_eq!(
        rm_rf(&d, flags | F::ONLY_DIRECTORIES),
        Err(Errno::ENOTEMPTY)
    );
    assert!(!exists(&a));
    assert_eq!(mode_of(&d), 0o500);
    assert_eq!(mode_of(&x), 0);
    chmod(&x, 0o700);
    assert_eq!(mode_of(&y), 0);

    chmod(&x, 0);
    chmod(&d, 0);
    assert_eq!(rm_rf(&d, flags), Ok(()));
    assert_eq!(mode_of(&d), 0);
    chmod(&d, 0o700);
    assert!(!exists(&x));

    make_xy();
    for p in [&y, &x, &d] {
        chmod(p, 0);
    }
    assert_eq!(rm_rf(&d, F::PHYSICAL | F::CHMOD | F::ROOT), Ok(()));
    assert!(!exists(&d));
}

#[test]
fn dangerous_requests_are_refused() {
    assert_eq!(rm_rf("/", F::ROOT | F::PHYSICAL), Err(Errno::EPERM));
    assert_eq!(rm_rf("/..", F::ROOT | F::PHYSICAL), Err(Errno::EPERM));
    assert_eq!(
        rm_rf("/tmp/x", F::ONLY_DIRECTORIES | F::SUBVOLUME),
        Err(Errno::EINVAL)
    );
}

#[test]
fn symlinks_and_missing_files() {
    let d = mkdtemp_malloc(Some("/tmp/test-rm-rf.XXXXXX")).unwrap();
    let _cleanup = RemoveOnDrop(Some(d.clone()));
    let flags = F::ROOT | F::PHYSICAL;
    assert_eq!(rm_rf(&format!("{d}/no"), flags), Err(Errno::ENOENT));
    assert_eq!(rm_rf(&format!("{d}/no"), flags | F::MISSING_OK), Ok(()));

    std::fs::create_dir(format!("{d}/target")).unwrap();
    std::fs::write(format!("{d}/target/file"), "").unwrap();
    std::os::unix::fs::symlink("target", format!("{d}/link")).unwrap();
    std::os::unix::fs::symlink("nowhere", format!("{d}/dangling")).unwrap();
    assert_eq!(rm_rf(&format!("{d}/link"), F::PHYSICAL), Ok(()));
    assert!(exists(&format!("{d}/link")));
    assert_eq!(rm_rf(&format!("{d}/link"), flags), Ok(()));
    assert!(!exists(&format!("{d}/link")) && exists(&format!("{d}/target/file")));
    assert_eq!(rm_rf(&format!("{d}/dangling"), flags), Ok(()));
    assert!(!exists(&format!("{d}/dangling")));

    let dfd = nix::fcntl::open(d.as_str(), OFlag::O_DIRECTORY, Mode::empty()).unwrap();
    assert_eq!(rm_rf_child(dfd.as_fd(), "target", F::PHYSICAL), Ok(true));
    assert!(!exists(&format!("{d}/target")));
    assert_eq!(
        rm_rf_child(dfd.as_fd(), "a/b", F::PHYSICAL),
        Err(Errno::EINVAL)
    );
}

/// Read-only subvolumes cannot be emptied like directories. Without privileges the kernel only
/// lets go of a subvolume if it is empty, so the rest is done the slow way.
#[test]
fn subvolumes_are_removed() {
    // A umask for this thread only, since creating a subvolume changes it.
    nix::sched::unshare(nix::sched::CloneFlags::CLONE_FS).unwrap();
    let d = mkdtemp_malloc(Some("/var/tmp/test-rm-rf.XXXXXX")).unwrap();
    let _cleanup = RemoveOnDrop(Some(d.clone()));
    for name in ["top", "dir/inner"] {
        std::fs::create_dir_all(format!("{d}/dir")).unwrap();
        let path = format!("{d}/{name}");
        match crate::btrfs_util::btrfs_subvol_make(AT_FDCWD, &path) {
            Err(e)
                if crate::errno::errno_is_not_supported(e)
                    || crate::errno::errno_is_privilege(e) =>
            {
                return;
            }
            r => r.unwrap(),
        }
        std::fs::create_dir(format!("{path}/below")).unwrap();
        std::fs::write(format!("{path}/below/file"), "x").unwrap();
    }
    let flags = F::ROOT | F::PHYSICAL | F::SUBVOLUME;
    assert_eq!(rm_rf(&format!("{d}/top"), flags), Ok(()));
    assert!(!exists(&format!("{d}/top")));
    assert_eq!(rm_rf(&format!("{d}/dir"), flags), Ok(()));
    assert!(!exists(&format!("{d}/dir")));
    assert_eq!(
        rm_rf(&format!("{d}/missing"), flags | F::MISSING_OK),
        Ok(())
    );
    assert_eq!(rm_rf(&format!("{d}/missing"), flags), Err(Errno::ENOENT));
}
