use super::*;
use crate::fs_util::{readlinkat_malloc, touch};
use crate::libmount_util::libmount_parse_mountinfo;
use crate::missing_syscall::{
    MOVE_MOUNT_F_EMPTY_PATH, MOVE_MOUNT_T_EMPTY_PATH, OPEN_TREE_CLOEXEC, OPEN_TREE_CLONE,
    move_mount, open_tree,
};
use crate::path_util::{path_equal, path_startswith};
use crate::stat_util::{is_symlink, proc_mounted};
use helpers::{TempDir, in_mount_namespace};
use nix::fcntl::{OFlag, open};
use nix::mount::{mount, umount};
use nix::sched::{CloneFlags, unshare};
use nix::sys::stat::Mode;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::symlink;

#[path = "fs_helpers.rs"]
mod helpers;

const FOLLOW: i32 = libc::AT_SYMLINK_FOLLOW;

fn open_dir(p: &str) -> OwnedFd {
    open(
        p,
        OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOCTTY,
        Mode::empty(),
    )
    .unwrap()
}

#[test]
fn new_mount_api() {
    // Without the privilege to mount the kernel refuses before it looks at the arguments.
    in_mount_namespace(|| {
        let release = nix::sys::utsname::uname()
            .unwrap()
            .release()
            .to_string_lossy()
            .into_owned();
        let mut version = release
            .split(|c: char| !c.is_ascii_digit())
            .map(|n| n.parse::<u32>().unwrap());
        let version = (version.next().unwrap(), version.next().unwrap());
        // This is when mount_setattr() came.
        assert_eq!(mount_new_api_supported(), version >= (5, 12));
    });
}

#[test]
fn mount_propagation_flag() {
    for (name, flag) in [
        ("shared", MsFlags::MS_SHARED),
        ("slave", MsFlags::MS_SLAVE),
        ("private", MsFlags::MS_PRIVATE),
    ] {
        assert_eq!(mount_propagation_flag_from_string(name), Ok(flag));
        assert_eq!(mount_propagation_flag_to_string(flag), Some(name));
    }
    assert_eq!(mount_propagation_flag_from_string(""), Ok(MsFlags::empty()));
    assert_eq!(mount_propagation_flag_to_string(MsFlags::empty()), Some(""));
    for name in ["xxxx", " "] {
        assert_eq!(mount_propagation_flag_from_string(name), Err(Errno::EINVAL));
    }
}

#[test]
fn mnt_id() {
    let table = libmount_parse_mountinfo().unwrap();
    assert!(!table.is_empty());
    let mut same = 0;
    for m in &table {
        let p = &m.target;
        // Some cannot be reached.
        let Ok(id) = path_get_mnt_id(p) else { continue };
        if id == m.id {
            same += 1;
            continue;
        }
        // The numbers may differ if something is mounted above, or with "unshare --mount-proc".
        let q = &table.iter().find(|n| n.id == id).unwrap().target;
        if path_is_mount_point(p).unwrap() {
            assert!(path_equal(p, q), "{p} {q}");
        } else {
            assert!(
                path_startswith(p, q).is_some_and(|rest| !rest.is_empty()),
                "{p} {q}"
            );
        }
    }
    assert!(same > 0);
}

#[test]
fn path_is_mount_point_test() {
    for flags in [FOLLOW, 0] {
        for (p, expected) in [
            ("/", true),
            ("//", true),
            ("/proc", true),
            ("/proc/", true),
            ("/proc/1", false),
            ("/proc/1/", false),
        ] {
            assert_eq!(
                path_is_mount_point_full(p, None, flags),
                Ok(expected),
                "{p}"
            );
        }
    }
    let t = TempDir::new();
    touch(&t.p("/file1")).unwrap();
    std::fs::create_dir(t.p("/dir1")).unwrap();
    touch(&t.p("/dir1/file")).unwrap();
    symlink("file1", t.p("/link1")).unwrap();
    symlink("dir1", t.p("/dirlink1")).unwrap();
    symlink("dirlink1/file", t.p("/dirlink1file")).unwrap();
    for p in [
        "/file1",
        "/link1",
        "/dir1",
        "/dirlink1",
        "/dir1/file",
        "/dirlink1file",
    ] {
        for flags in [FOLLOW, 0] {
            assert_eq!(
                path_is_mount_point_full(&t.p(p), None, flags),
                Ok(false),
                "{p}"
            );
        }
    }
}

#[test]
fn bind_mounts_are_mount_points() {
    in_mount_namespace(|| {
        let t = TempDir::new();
        for f in ["/file1", "/file2"] {
            touch(&t.p(f)).unwrap();
        }
        for d in ["/dir1", "/dir2"] {
            std::fs::create_dir(t.p(d)).unwrap();
            touch(&t.p(&format!("{d}/file"))).unwrap();
        }
        symlink("file2", t.p("/link2")).unwrap();
        symlink("dir1", t.p("/dirlink1")).unwrap();
        symlink("dirlink1/file", t.p("/dirlink1file")).unwrap();
        let bind = |from, to| {
            mount(
                Some(t.p(from).as_str()),
                t.p(to).as_str(),
                None::<&str>,
                MsFlags::MS_BIND,
                None::<&str>,
            )
            .unwrap();
        };
        // Neither following symlinks nor following them.
        let check = |p| [0, FOLLOW].map(|flags| path_is_mount_point_full(&t.p(p), None, flags));

        bind("/file1", "/file2");
        assert_eq!(check("/file2"), [Ok(true), Ok(true)]);
        assert_eq!(check("/file2/"), [Err(Errno::ENOTDIR), Err(Errno::ENOTDIR)]);
        assert_eq!(check("/link2"), [Ok(false), Ok(true)]);
        umount(t.p("/file2").as_str()).unwrap();

        bind("/dir2", "/dir1");
        assert_eq!(check("/dir1"), [Ok(true), Ok(true)]);
        assert_eq!(check("/dirlink1"), [Ok(false), Ok(true)]);
        // Its parent is a mount point, but not the file itself.
        assert_eq!(check("/dirlink1file"), [Ok(false), Ok(false)]);
        umount(t.p("/dir1").as_str()).unwrap();
    });
}

#[test]
fn is_mount_point_at_test() {
    let root = open_dir("/");
    for p in ["/", "..", "../"] {
        assert_eq!(is_mount_point_at(root.as_fd(), p, 0), Ok(true), "{p}");
    }
    let proc = proc_mounted().unwrap();
    for p in ["/proc", "/proc/", "proc", "proc/"] {
        assert_eq!(is_mount_point_at(root.as_fd(), p, 0), Ok(proc), "{p}");
    }
    let t = TempDir::new();
    std::fs::create_dir(t.p("/dir")).unwrap();
    for p in ["dir", "dir/"] {
        assert_eq!(is_mount_point_at(t.fd(), p, 0), Ok(false));
    }

    let fd = open_dir("/proc");
    for (p, expected) in [("", true), (".", true), ("./", true), ("version", false)] {
        assert_eq!(is_mount_point_at(fd.as_fd(), p, 0), Ok(expected), "{p}");
    }
    // Only for this thread.
    unshare(CloneFlags::CLONE_FS).unwrap();
    nix::unistd::fchdir(&fd).unwrap();
    for p in ["", "./"] {
        assert_eq!(is_mount_point_at(AT_FDCWD, p, 0), Ok(true), "{p}");
    }
    let fd = open(
        "/proc/version",
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .unwrap();
    assert_eq!(is_mount_point_at(fd.as_fd(), "", 0), Ok(false));
}

#[test]
fn symlinks_can_be_mount_points() {
    in_mount_namespace(|| {
        let t = TempDir::new();
        let fd = t.fd();
        symlink("/usr", t.p("/symlink")).unwrap();
        touch(&t.p("/regular")).unwrap();
        let flags = OPEN_TREE_CLONE | OPEN_TREE_CLOEXEC | libc::AT_SYMLINK_NOFOLLOW as u32;
        let mfd = open_tree(fd, "symlink", flags).unwrap();
        let regular = open(
            t.p("/regular").as_str(),
            OFlag::O_RDONLY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        let flags = MOVE_MOUNT_F_EMPTY_PATH | MOVE_MOUNT_T_EMPTY_PATH;
        move_mount(mfd.as_fd(), "", regular.as_fd(), "", flags).unwrap();
        assert_eq!(is_symlink(&t.p("/regular")), Ok(true));
        assert_eq!(readlinkat_malloc(fd, "regular").unwrap(), "/usr");
        assert_eq!(is_mount_point_at(fd, "regular", 0), Ok(true));
        crate::mount_util::umountat_detach_verbose(crate::log::LOG_ERR, fd, "regular").unwrap();
        assert_eq!(is_mount_point_at(fd, "regular", 0), Ok(false));
    });
}

#[test]
fn mount_option_supported_test() {
    // As root of a user namespace, which may not ask about all file systems.
    in_mount_namespace(|| {
        let unknown =
            |r: Result<bool>| matches!(r, Err(Errno::EAGAIN | Errno::EPERM | Errno::EACCES));
        assert_eq!(
            mount_option_supported("tmpfs", "size", Some("64M")),
            Ok(true)
        );
        assert_eq!(
            mount_option_supported("tmpfs", "idontexist", Some("64M")),
            Ok(false)
        );
        assert_eq!(
            mount_option_supported("tmpfs", "ialsodontexist", None),
            Ok(false)
        );
        let r = mount_option_supported("ext4", "discard", None);
        assert!(r == Ok(true) || unknown(r));
        let r = mount_option_supported("proc", "hidepid", Some("1"));
        assert!(r.is_ok() || unknown(r));
    });
}

#[test]
fn what_file_systems_can_do() {
    assert!(fstype_can_discard("ext4"));
    assert!(!fstype_can_discard("squashfs"));
    assert!(!fstype_can_discard("iso9660"));
    assert_eq!(fstype_norecovery_option("ext4"), Some("norecovery"));
    assert_eq!(fstype_norecovery_option("vfat"), None);
    assert_eq!(fstype_norecovery_option("tmpfs"), None);
    assert!(fstype_can_fmask_dmask("vfat"));
    assert!(!fstype_can_fmask_dmask("tmpfs"));
}

#[test]
fn path_get_mnt_id_at_null() {
    let id = path_get_mnt_id_at(AT_FDCWD, "/run/").unwrap();
    assert!(id > 0);
    assert_eq!(path_get_mnt_id_at(AT_FDCWD, "/run"), Ok(id));
    let root = open_dir("/");
    for p in ["/run/", "/run", "run", "run/"] {
        assert_eq!(path_get_mnt_id_at(root.as_fd(), p), Ok(id), "{p}");
    }
    let run = open_dir("/run");
    for p in ["", "."] {
        assert_eq!(path_get_mnt_id_at(run.as_fd(), p), Ok(id), "{p}");
    }
}
