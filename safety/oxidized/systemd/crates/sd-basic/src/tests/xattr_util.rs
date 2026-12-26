use super::*;
use crate::fd_util::AT_FDCWD;
use crate::rm_rf::RemoveOnDrop;
use crate::tmpfile_util::mkdtemp_open;
use std::os::fd::AsFd;

/// A directory with a file in it, `None` if the file system does not support attributes.
fn setup() -> Option<(OwnedFd, String, RemoveOnDrop)> {
    let (fd, t) = mkdtemp_open(
        Some("/var/tmp/test-xattrtestXXXXXX"),
        OFlag::O_RDONLY | OFlag::O_NOCTTY,
    )
    .unwrap();
    let cleanup = RemoveOnDrop(Some(t.clone()));
    let x = format!("{t}/test");
    std::fs::write(&x, "").unwrap();
    match xsetxattr(AT_FDCWD, &x, libc::AT_SYMLINK_FOLLOW, "user.foo", "bar") {
        Err(e) if crate::errno::errno_is_not_supported(e) => None,
        r => {
            r.unwrap();
            Some((fd, x, cleanup))
        }
    }
}

#[test]
fn attributes_are_found_by_descriptor_and_path() {
    let Some((fd, x, _cleanup)) = setup() else {
        return;
    };
    assert_eq!(
        getxattr_at_malloc(fd.as_fd(), "test", "user.foo", 0).unwrap(),
        b"bar"
    );
    assert_eq!(
        getxattr_at_malloc(AT_FDCWD, &x, "user.foo", 0).unwrap(),
        b"bar"
    );
    let path =
        nix::fcntl::open(x.as_str(), OFlag::O_PATH | OFlag::O_CLOEXEC, Mode::empty()).unwrap();
    assert_eq!(
        getxattr_at_malloc(path.as_fd(), "", "user.foo", libc::AT_EMPTY_PATH).unwrap(),
        b"bar"
    );
    assert_eq!(
        listxattr_malloc(&x)
            .unwrap()
            .iter()
            .filter(|n| *n == "user.foo")
            .count(),
        1
    );

    let long = "x".repeat(1000);
    xsetxattr(fd.as_fd(), "test", 0, "user.long", &long).unwrap();
    assert_eq!(
        getxattr_at_string(fd.as_fd(), "test", "user.long", 0).unwrap(),
        long
    );

    let root = nix::fcntl::open("/", OFlag::O_RDONLY | OFlag::O_DIRECTORY, Mode::empty()).unwrap();
    for name in ["usr", "this-path-does-not-exist-XXXXXX"] {
        let e = getxattr_at_malloc(root.as_fd(), name, "user.idontexist", 0).unwrap_err();
        assert!(
            matches!(e, Errno::ENODATA | Errno::ENOENT) || crate::errno::errno_is_not_supported(e)
        );
    }
}

#[test]
fn attributes_can_be_set_and_removed_everywhere() {
    let Some((dir, x, _cleanup)) = setup() else {
        return;
    };
    let link = format!("{x}.link");
    std::os::unix::fs::symlink("test", &link).unwrap();
    let file = nix::fcntl::open(x.as_str(), OFlag::O_RDONLY, Mode::empty()).unwrap();
    let follow = libc::AT_SYMLINK_FOLLOW;
    for (fd, path, flags) in [
        (AT_FDCWD, x.as_str(), 0),
        (AT_FDCWD, link.as_str(), follow),
        (dir.as_fd(), "test", 0),
        (dir.as_fd(), "test.link", follow),
        (file.as_fd(), "", libc::AT_EMPTY_PATH),
    ] {
        xsetxattr(fd, path, flags, "user.foo", "fuer").unwrap();
        assert_eq!(getxattr_malloc(&x, "user.foo").unwrap(), b"fuer");
        assert_eq!(
            xsetxattr_full(fd, path, flags, "user.foo", b"fuer", libc::XATTR_CREATE),
            Err(Errno::EEXIST)
        );
        xremovexattr(fd, path, flags, "user.foo").unwrap();
        assert_eq!(getxattr_malloc(&x, "user.foo"), Err(Errno::ENODATA));
    }
    // The kernel does not allow user attributes on symlinks.
    assert_eq!(
        xsetxattr(AT_FDCWD, &link, 0, "user.foo", "bar"),
        Err(Errno::EPERM)
    );

    xsetxattr_strv(AT_FDCWD, &x, 0, "user.list", &["one", "", "two"]).unwrap();
    assert_eq!(
        getxattr_at_strv(AT_FDCWD, &x, "user.list", 0).unwrap(),
        ["one", "", "two"]
    );
    xsetxattr(AT_FDCWD, &x, 0, "user.yes", "yes").unwrap();
    assert_eq!(getxattr_at_bool(AT_FDCWD, &x, "user.yes", 0), Ok(true));
}

#[test]
fn creation_time_is_the_older_one() {
    let Some((_dir, x, _cleanup)) = setup() else {
        return;
    };
    let file = nix::fcntl::open(x.as_str(), OFlag::O_RDWR, Mode::empty()).unwrap();
    let real = fd_getcrtime(file.as_fd()).unwrap_or(USEC_INFINITY);
    fd_setcrtime(file.as_fd(), 1234).unwrap();
    assert_eq!(fd_getcrtime(file.as_fd()), Ok(1234));
    fd_setcrtime(file.as_fd(), 0).unwrap();
    assert!(fd_getcrtime(file.as_fd()).unwrap() <= real.min(now(libc::CLOCK_REALTIME)));
}
