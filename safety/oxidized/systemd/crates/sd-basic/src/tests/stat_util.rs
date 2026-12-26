use super::*;
use crate::filesystems::{BTRFS_SUPER_MAGIC, TMPFS_MAGIC};
use crate::fs_util::touch;
use crate::log::LOG_ERR;
use crate::mount_util::mount_nofollow_verbose;
use crate::mountpoint_util::path_is_mount_point_full;
use helpers::{TempDir, in_mount_namespace};
use nix::mount::MsFlags;
use std::os::unix::fs::symlink;

#[path = "fs_helpers.rs"]
mod helpers;

const FOLLOW: i32 = libc::AT_SYMLINK_FOLLOW;
const NOFOLLOW: i32 = libc::AT_SYMLINK_NOFOLLOW;
const EMPTY: i32 = libc::AT_EMPTY_PATH;

#[test]
fn null_or_empty_path_test() {
    let up = "../../../../../../../../../../../../../../../../../../../../dev/null";
    assert_eq!(null_or_empty_path("/dev/null"), Ok(true));
    // Any character device counts as empty.
    assert_eq!(null_or_empty_path("/dev/tty"), Ok(true));
    assert_eq!(null_or_empty_path(up), Ok(true));
    assert_eq!(null_or_empty_path("/proc/self/exe"), Ok(false));
    assert_eq!(null_or_empty_path("/nosuchfileordir"), Err(Errno::ENOENT));

    for root in [None, Some("/"), Some("/.././../"), Some("/.././..")] {
        assert_eq!(
            null_or_empty_path_with_root("/dev/null", root),
            Ok(true),
            "{root:?}"
        );
        assert_eq!(
            null_or_empty_path_with_root("/nosuchfileordir", root),
            Err(Errno::ENOENT),
            "{root:?}"
        );
    }
    for root in [None, Some("/")] {
        assert_eq!(null_or_empty_path_with_root(up, root), Ok(true));
        assert_eq!(
            null_or_empty_path_with_root("/proc/self/exe", root),
            Ok(false)
        );
    }
    for root in ["/foobar/barbar", "/foobar/barbar/"] {
        assert_eq!(
            null_or_empty_path_with_root("/foobar/barbar/dev/null", Some(root)),
            Ok(true)
        );
    }
}

#[test]
fn null_or_empty_path_with_root_symlinks() {
    let t = TempDir::new();
    let root = Some(t.path.as_str());
    std::fs::create_dir(t.p("/etc")).unwrap();
    // The root has no /dev/null, so the symlinks to it dangle.
    symlink("/dev/null", t.p("/etc/null")).unwrap();
    symlink("../../../../../../dev/null", t.p("/etc/null-relative")).unwrap();
    touch(&t.p("/etc/empty")).unwrap();
    symlink("/etc/empty", t.p("/etc/to-empty")).unwrap();
    std::fs::write(t.p("/etc/full"), "full\n").unwrap();
    symlink("full", t.p("/etc/to-full")).unwrap();

    for (name, expected) in [
        ("null", Ok(true)),
        ("null-relative", Ok(true)),
        ("empty", Ok(true)),
        ("to-empty", Ok(true)),
        ("full", Ok(false)),
        ("to-full", Ok(false)),
        ("missing", Err(Errno::ENOENT)),
    ] {
        assert_eq!(
            null_or_empty_path_with_root(&t.p(&format!("/etc/{name}")), root),
            expected,
            "{name}"
        );
    }
}

#[test]
fn inode_same_test() {
    let t = TempDir::new();
    let (name, alias) = (t.p("/name"), t.p("/alias"));
    touch(&name).unwrap();
    symlink(&name, &alias).unwrap();
    assert_eq!(inode_same(&name, &name, 0), Ok(true));
    assert_eq!(inode_same(&name, &name, NOFOLLOW), Ok(true));
    assert_eq!(inode_same(&name, &alias, 0), Ok(true));
    assert_eq!(inode_same(&name, &alias, NOFOLLOW), Ok(false));
    assert_eq!(inode_same("/proc", "/proc", 0), Ok(true));
    assert_eq!(inode_same("/proc", "/proc", NOFOLLOW), Ok(true));

    let open = |p| xopenat(AT_FDCWD, p, OFlag::O_RDONLY | OFlag::O_CLOEXEC).unwrap();
    let (null1, null2, random) = (open("/dev/null"), open("/dev/null"), open("/dev/urandom"));
    let same = |a: BorrowedFd, b: BorrowedFd, flags| inode_same_at(a, "", b, "", EMPTY | flags);
    for flags in [0, NOFOLLOW] {
        for (a, b, expected) in [
            (&null1, &null2, true),
            (&null1, &null1, true),
            (&null1, &random, false),
        ] {
            assert_eq!(same(a.as_fd(), b.as_fd(), flags), Ok(expected));
            assert_eq!(same(b.as_fd(), a.as_fd(), flags), Ok(expected));
        }
    }
    assert_eq!(same(AT_FDCWD, AT_FDCWD, 0), Ok(true));
    assert_eq!(same(AT_FDCWD, null1.as_fd(), 0), Ok(false));
    assert_eq!(same(null1.as_fd(), AT_FDCWD, 0), Ok(false));
}

#[test]
fn inode_same_through_a_bind_mount() {
    in_mount_namespace(|| {
        let t = TempDir::new();
        let (name, p) = (t.p("/name"), t.p("/mounted"));
        touch(&name).unwrap();
        touch(&p).unwrap();
        assert_eq!(inode_same(&name, &p, 0), Ok(false));
        mount_nofollow_verbose(LOG_ERR, Some(&name), &p, None, MsFlags::MS_BIND, None).unwrap();
        let r = [inode_same(&name, &p, 0), inode_same(&name, &p, NOFOLLOW)];
        nix::mount::umount(p.as_str()).unwrap();
        assert_eq!(r, [Ok(true), Ok(true)]);
    });
}

#[test]
fn is_symlink_test() {
    let t = TempDir::new();
    touch(&t.p("/name")).unwrap();
    symlink("name", t.p("/link")).unwrap();
    assert_eq!(is_symlink(&t.p("/name")), Ok(false));
    assert_eq!(is_symlink(&t.p("/link")), Ok(true));
    assert_eq!(
        is_symlink("/a/file/which/does/not/exist/i/guess"),
        Err(Errno::ENOENT)
    );
}

#[test]
fn file_systems_of_paths() {
    // It might not be a mount point in the chroot of a build.
    if path_is_mount_point_full("/run", None, FOLLOW) == Ok(true) {
        assert_eq!(path_is_fs_type("/run", TMPFS_MAGIC), Ok(true));
        assert_eq!(path_is_fs_type("/run", BTRFS_SUPER_MAGIC), Ok(false));
        assert_eq!(path_is_temporary_fs("/run"), Ok(true));
    }
    if path_is_mount_point_full("/proc", None, FOLLOW) == Ok(true) {
        assert_eq!(path_is_fs_type("/proc", PROC_SUPER_MAGIC), Ok(true));
        assert_eq!(path_is_fs_type("/proc", BTRFS_SUPER_MAGIC), Ok(false));
    }
    assert_eq!(path_is_temporary_fs("/proc"), Ok(false));
    assert_eq!(path_is_read_only_fs("/proc"), Ok(false));
    path_is_read_only_fs("/sys").unwrap();
    assert_eq!(
        path_is_fs_type("/i-dont-exist", BTRFS_SUPER_MAGIC),
        Err(Errno::ENOENT)
    );
    assert_eq!(path_is_temporary_fs("/i-dont-exist"), Err(Errno::ENOENT));
    assert_eq!(path_is_read_only_fs("/i-dont-exist"), Err(Errno::ENOENT));
}

#[test]
fn dir_is_empty_test() {
    assert_eq!(dir_is_empty("/proc", true), Ok(false));
    assert_eq!(
        dir_is_empty("/icertainlydontexistdoi", true),
        Err(Errno::ENOENT)
    );
    let t = TempDir::new();
    let expect = |ignoring, otherwise| {
        assert_eq!(dir_is_empty(&t.path, true), Ok(ignoring));
        assert_eq!(dir_is_empty(&t.path, false), Ok(otherwise));
    };
    expect(true, true);
    touch(&t.p("/zzz")).unwrap();
    expect(false, false);
    touch(&t.p("/ppp")).unwrap();
    touch(&t.p("/.qqq")).unwrap();
    expect(false, false);
    std::fs::remove_file(t.p("/zzz")).unwrap();
    expect(false, false);
    std::fs::remove_file(t.p("/ppp")).unwrap();
    expect(true, false);
    std::fs::remove_file(t.p("/.qqq")).unwrap();
    expect(true, true);
}

#[test]
fn inode_types_have_names() {
    for (m, _) in INODE_TYPES {
        assert_eq!(
            inode_type_from_string(inode_type_to_string(m).unwrap()),
            Some(m)
        );
    }
    assert_eq!(inode_type_from_string("fifofifo"), None);
    // The inode of an eventfd has no type.
    let fd = nix::sys::eventfd::EventFd::new().unwrap();
    let st = nix::sys::stat::fstat(&fd).unwrap();
    assert_eq!(file_type(st.st_mode), 0);
    assert_eq!(inode_type_to_string(st.st_mode), None);
}

#[test]
fn fd_verify_linked_test() {
    let t = TempDir::new();
    touch(&t.p("/hoge")).unwrap();
    let fd = xopenat(t.fd(), "hoge", OFlag::O_PATH | OFlag::O_CLOEXEC).unwrap();
    assert_eq!(fd_verify_linked(fd.as_fd()), Ok(()));
    std::fs::remove_file(t.p("/hoge")).unwrap();
    assert_eq!(fd_verify_linked(fd.as_fd()), Err(Errno::EIDRM));
}
