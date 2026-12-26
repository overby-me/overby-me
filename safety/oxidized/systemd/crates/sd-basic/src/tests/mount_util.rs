use super::*;
use crate::fs_util::touch;
use crate::log::LOG_ERR;
use crate::mkdir::{mkdir_p, mkdir_parents};
use helpers::{TempDir, forked, in_mount_namespace};
use nix::sys::statvfs::{FsFlags, statvfs};
use std::os::unix::fs::{MetadataExt, symlink};

#[path = "fs_helpers.rs"]
mod helpers;

fn tmpfs(p: &str) {
    mount_nofollow_verbose(
        LOG_ERR,
        Some("tmpfs"),
        p,
        Some("tmpfs"),
        MsFlags::empty(),
        None,
    )
    .unwrap();
}

fn read_only(p: &str) -> bool {
    statvfs(p).unwrap().flags().contains(FsFlags::ST_RDONLY)
}

#[test]
fn mount_option_mangle_test() {
    use MsFlags as M;
    let nosuid_nodev = M::MS_NOSUID | M::MS_NODEV;
    let context = "context=\"system_u:object_r:svirt_sandbox_file_t:s0:c0,c1\"";
    let selinux =
        format!("mode=01777,size=10%,nr_inodes=400k,uid=496107520,gid=496107520,{context}");
    let ro_nosuid = M::MS_RDONLY | M::MS_NOSUID;
    for (options, flags, expected_flags, expected) in [
        ("", ro_nosuid, ro_nosuid, None),
        (
            "ro,nosuid,nodev,noexec",
            M::empty(),
            ro_nosuid | M::MS_NODEV | M::MS_NOEXEC,
            None,
        ),
        (
            "ro,nosuid,nodev,noexec,mode=0755",
            M::empty(),
            ro_nosuid | M::MS_NODEV | M::MS_NOEXEC,
            Some("mode=0755"),
        ),
        (
            "rw,nosuid,foo,hogehoge,nodev,mode=0755",
            M::empty(),
            nosuid_nodev,
            Some("foo,hogehoge,mode=0755"),
        ),
        (
            "rw,nosuid,nodev,noexec,relatime,net_cls,net_prio",
            M::MS_RDONLY,
            nosuid_nodev | M::MS_NOEXEC | M::MS_RELATIME,
            Some("net_cls,net_prio"),
        ),
        (
            "rw,nosuid,nodev,relatime,size=1630748k,mode=0700,uid=1000,gid=1000",
            M::MS_RDONLY,
            nosuid_nodev | M::MS_RELATIME,
            Some("size=1630748k,mode=0700,uid=1000,gid=1000"),
        ),
        (
            "size=1630748k,rw,gid=1000,,,nodev,relatime,,mode=0700,nosuid,uid=1000",
            M::MS_RDONLY,
            nosuid_nodev | M::MS_RELATIME,
            Some("size=1630748k,gid=1000,mode=0700,uid=1000"),
        ),
        (
            "rw,exec,size=8143984k,nr_inodes=2035996,mode=0755",
            ro_nosuid | M::MS_NOEXEC | M::MS_NODEV,
            nosuid_nodev,
            Some("size=8143984k,nr_inodes=2035996,mode=0755"),
        ),
        (
            "rw,relatime,fmask=0022,,,dmask=0022",
            M::MS_RDONLY,
            M::MS_RELATIME,
            Some("fmask=0022,dmask=0022"),
        ),
        (&selinux, M::empty(), M::empty(), Some(&selinux)),
    ] {
        let r = mount_option_mangle(Some(options), flags);
        assert_eq!(
            r,
            Ok((expected_flags, expected.map(String::from))),
            "{options}"
        );
    }
    assert_eq!(mount_option_mangle(None, ro_nosuid), Ok((ro_nosuid, None)));
    // The quote is not closed.
    mount_option_mangle(
        Some("rw,relatime,fmask=0022,dmask=0022,\"hogehoge"),
        M::MS_RDONLY,
    )
    .unwrap_err();
}

#[test]
fn mount_flags_to_string_test() {
    use MsFlags as M;
    assert_eq!(mount_flags_to_string(M::empty()), "0");
    let names = "MS_RDONLY|MS_NOSUID|MS_NODEV|MS_NOEXEC|MS_SYNCHRONOUS|MS_REMOUNT|MS_MANDLOCK|MS_DIRSYNC|\
        MS_NOSYMFOLLOW|MS_NOATIME|MS_NODIRATIME|MS_BIND|MS_MOVE|MS_REC|MS_SILENT|MS_POSIXACL|MS_UNBINDABLE|\
        MS_PRIVATE|MS_SLAVE|MS_SHARED|MS_RELATIME|MS_KERNMOUNT|MS_I_VERSION|MS_STRICTATIME|MS_LAZYTIME";
    // The numbers are those of linux/mount.h: everything but bit 9, in this order.
    for (bit, name) in (0..=8).chain(10..=25).zip(names.split('|')) {
        assert_eq!(mount_flags_to_string(M::from_bits_retain(1 << bit)), name);
    }
    assert_eq!(
        mount_flags_to_string(MS_LAZYTIME | M::MS_STRICTATIME),
        "MS_STRICTATIME|MS_LAZYTIME"
    );
    assert_eq!(
        mount_flags_to_string(M::from_bits_retain(u32::MAX.into())),
        format!("{names}|fc000200")
    );
}

#[test]
fn bind_remount_recursive_test() {
    in_mount_namespace(|| {
        let t = TempDir::at(Some("/tmp/XXXXXX"));
        let subdir = t.p("/subdir");
        std::fs::create_dir(&subdir).unwrap();
        for p in ["/usr", "/sys", "/", &t.path] {
            forked(|| {
                assert!(!read_only(&subdir));
                let bind = MsFlags::MS_BIND | MsFlags::MS_REC;
                mount_nofollow(Some(&subdir), &subdir, None, bind, None).unwrap();
                assert!(!read_only(&subdir));
                let deny: &[&str] = if p == "/sys" { &["/sys/kernel"] } else { &[] };
                bind_remount_recursive(p, MsFlags::MS_RDONLY, MsFlags::MS_RDONLY, deny).unwrap();
                assert!(read_only(p));
                // This had an effect on the subdirectory exactly if the path is above it.
                assert_eq!(
                    read_only(&subdir),
                    path_startswith(&subdir, p).is_some(),
                    "{p}"
                );
            });
        }
    });
}

#[test]
fn bind_remount_one_test() {
    in_mount_namespace(|| {
        let (ro, noexec) = (MsFlags::MS_RDONLY, MsFlags::MS_NOEXEC);
        let check = |remount: &dyn Fn(&str, MsFlags, MsFlags) -> Result| {
            remount("/run", ro, ro).unwrap();
            assert!(read_only("/run"));
            remount("/run", noexec, ro | noexec).unwrap();
            assert!(!read_only("/run"));
            assert!(
                statvfs("/run")
                    .unwrap()
                    .flags()
                    .contains(FsFlags::ST_NOEXEC)
            );
            assert_eq!(remount("/proc/idontexist", ro, ro), Err(Errno::ENOENT));
            assert_eq!(remount("/proc/self", ro, ro), Err(Errno::EINVAL));
            remount("/", ro, ro).unwrap();
            assert!(read_only("/"));
        };
        forked(|| {
            let mountinfo = File::open("/proc/self/mountinfo").unwrap();
            check(&|p, flags, mask| bind_remount_one_with_mountinfo(p, flags, mask, &mountinfo));
        });
        forked(|| check(&bind_remount_one));
    });
}

#[test]
fn make_mount_point_inode() {
    let t = TempDir::new();
    let [src_file, src_dir, dst_file, dst_dir] =
        ["/src/file", "/src/dir", "/dst/file", "/dst/dir"].map(|p| t.p(p));
    mkdir_p(&src_dir, 0o755).unwrap();
    mkdir_parents(&dst_file, 0o755).unwrap();
    touch(&src_file).unwrap();
    let check = |make: &dyn Fn(&str, &str) -> Result| {
        make(&src_file, &dst_file).unwrap();
        make(&src_dir, &dst_dir).unwrap();
        assert!(std::fs::metadata(&dst_dir).unwrap().is_dir());
        let st = std::fs::metadata(&dst_file).unwrap();
        assert!(st.is_file());
        assert_eq!(st.mode() & 0o111, 0);
        std::fs::remove_file(&dst_file).unwrap();
        std::fs::remove_dir(&dst_dir).unwrap();
    };
    check(&|src, dst| make_mount_point_inode_from_path(src, dst, 0o755));
    check(&|src, dst| {
        make_mount_point_inode_from_mode(
            AT_FDCWD,
            dst,
            std::fs::metadata(src).unwrap().mode(),
            0o755,
        )
    });
}

#[test]
fn make_mount_switch_root() {
    in_mount_namespace(|| {
        let t = TempDir::new();
        let name = "/somerandomname4711";
        touch(&t.p(name)).unwrap();
        for (path, force_ms_move) in [
            (t.path.as_str(), false),
            (&t.path, true),
            ("/", false),
            ("/", true),
        ] {
            forked(|| {
                make_mount_point(path).unwrap();
                mount_switch_root_full(path, MsFlags::empty(), force_ms_move).unwrap();
                if path != "/" {
                    // Absolute, relative, and no longer where it was.
                    assert!(std::fs::exists(name).unwrap());
                    assert!(std::fs::exists(&name[1..]).unwrap());
                    assert!(!std::fs::exists(t.p(name)).unwrap());
                }
            });
        }
    });
}

#[test]
fn umount_recursive_test() {
    in_mount_namespace(|| {
        let none: &[&str] = &[];
        for (prefix, keep) in [
            (None, none),
            (Some("/run"), none),
            (None, &["/dev/shm"]),
            (Some("/dev"), &["/dev/pts", "/dev/shm"]),
        ] {
            forked(|| {
                umount_recursive_full(prefix, MntFlags::MNT_DETACH, keep).unwrap();
            });
        }
    });
}

/// Upstream only looks at the result by eye. Mounts of the host cannot be unmounted one by one in a
/// user namespace, but our own can.
#[test]
fn umount_recursive_keeps_what_it_is_told_to() {
    in_mount_namespace(|| {
        let t = TempDir::new();
        let [a, sub, b, other] = ["/p/a", "/p/a/sub", "/p/b", "/other"].map(|p| t.p(p));
        let mounted = || [&a, &sub, &b, &other].map(|p| path_is_mount_point(p) == Ok(true));
        for p in [&a, &sub, &b, &other] {
            mkdir_p(p, 0o755).unwrap();
            tmpfs(p);
        }
        assert_eq!(
            umount_recursive_full(Some(&t.p("/p")), MntFlags::MNT_DETACH, &[&sub]),
            Ok(1)
        );
        assert_eq!(mounted(), [true, true, false, true]);
        assert_eq!(umount_recursive(&t.p("/p"), MntFlags::empty()), Ok(2));
        assert_eq!(mounted(), [false, false, false, true]);
        assert_eq!(umount_recursive(&t.path, MntFlags::empty()), Ok(1));
        assert_eq!(umount_recursive(&t.path, MntFlags::empty()), Ok(0));
    });
}

#[test]
fn umount_recursive_stale_path() {
    in_mount_namespace(|| {
        let t = TempDir::new();
        tmpfs(&t.path);
        let [src, victim, parent, child] =
            ["/src", "/outside/y", "/prefix/parent", "/prefix/parent/x/y"].map(|p| t.p(p));
        for p in [&src, &victim, &parent] {
            mkdir_p(p, 0o755).unwrap();
        }
        symlink(t.p("/outside"), t.p("/prefix/parent/x")).unwrap();
        // The mount that ends up below the parent has to be older than it, so that the parent is
        // reached first. Once that is gone, the path of the child leads through the symlink it
        // covered, to a mount outside of the prefix.
        for p in [&src, &victim, &parent] {
            tmpfs(p);
        }
        mkdir_p(&child, 0o755).unwrap();
        mount_nofollow_verbose(LOG_ERR, Some(&src), &child, None, MsFlags::MS_MOVE, None).unwrap();

        assert!(umount_recursive(&t.p("/prefix"), MntFlags::MNT_DETACH).unwrap() > 0);
        assert_eq!(path_is_mount_point(&parent), Ok(false));
        assert_eq!(path_is_mount_point(&victim), Ok(true));
        umount2(t.path.as_str(), MntFlags::MNT_DETACH).unwrap();
    });
}

#[test]
fn umount_recursive_busy() {
    in_mount_namespace(|| {
        let t = TempDir::new();
        tmpfs(&t.path);
        // The busy one is newer, hence reached first. It must not stop the walk.
        let [older, busy] = ["/prefix/older", "/prefix/busy"].map(|p| t.p(p));
        for p in [&older, &busy] {
            mkdir_p(p, 0o755).unwrap();
            tmpfs(p);
        }
        let _fd = File::open(&busy).unwrap();
        assert_eq!(umount_recursive(&t.p("/prefix"), MntFlags::empty()), Ok(1));
        assert_eq!(path_is_mount_point(&older), Ok(false));
        assert_eq!(path_is_mount_point(&busy), Ok(true));
        umount2(t.path.as_str(), MntFlags::MNT_DETACH).unwrap();
    });
}

#[test]
fn fd_make_mount_point_test() {
    in_mount_namespace(|| {
        let t = TempDir::new();
        let s = t.p("/somerandomname");
        std::fs::create_dir(&s).unwrap();
        let open = || {
            nix::fcntl::open(s.as_str(), OFlag::O_PATH | OFlag::O_CLOEXEC, Mode::empty()).unwrap()
        };
        let mounted = |fd: BorrowedFd| {
            crate::mountpoint_util::is_mount_point_at(fd, "", libc::AT_SYMLINK_FOLLOW)
        };
        let fd = open();
        assert_eq!(mounted(fd.as_fd()), Ok(false));
        assert_eq!(fd_make_mount_point(fd.as_fd()), Ok(true));
        // The old one is still that of the directory below.
        let fd2 = open();
        assert_eq!(mounted(fd2.as_fd()), Ok(true));
        assert_eq!(fd_make_mount_point(fd2.as_fd()), Ok(false));
        umount2(s.as_str(), MntFlags::MNT_DETACH).unwrap();
    });
}

#[test]
fn bind_mount_submounts_test() {
    in_mount_namespace(|| {
        let (a, b) = (TempDir::new(), TempDir::new());
        tmpfs(&a.path);
        touch(&a.p("/foo")).unwrap();
        for (dir, file) in [("/x", "/x/xx"), ("/y", "/y/yy")] {
            std::fs::create_dir(a.p(dir)).unwrap();
            tmpfs(&a.p(dir));
            touch(&a.p(file)).unwrap();
        }
        tmpfs(&b.path);
        std::fs::create_dir(b.p("/x")).unwrap();
        std::fs::create_dir(b.p("/y")).unwrap();
        bind_mount_submounts(&a.path, &b.path).unwrap();
        assert!(!std::fs::exists(b.p("/foo")).unwrap());
        for p in ["/x/xx", "/y/yy"] {
            assert!(std::fs::exists(b.p(p)).unwrap());
        }
        for p in ["/x", "/y"] {
            assert_eq!(path_is_mount_point(&b.p(p)), Ok(true));
        }
        assert_eq!(umount_recursive(&a.path, MntFlags::empty()), Ok(3));
        assert_eq!(umount_recursive(&b.path, MntFlags::empty()), Ok(3));
    });
}

#[test]
fn get_sub_mounts_test() {
    in_mount_namespace(|| {
        let t = TempDir::new();
        for p in ["/outer", "/outer/inner"] {
            std::fs::create_dir(t.p(p)).unwrap();
            tmpfs(&t.p(p));
        }
        // The inner one is part of the recursive clone of the outer one.
        let mounts = get_sub_mounts(&t.path).unwrap();
        assert_eq!(
            mounts.iter().map(|m| m.path.as_str()).collect::<Vec<_>>(),
            [t.p("/outer")]
        );
        drop(mounts);
        umount_recursive(&t.path, MntFlags::empty()).unwrap();
    });
}

#[test]
fn path_is_network_fs_harder_test() {
    // What comes out depends on the host.
    let root = File::open("/").unwrap();
    for s in [
        "/",
        "/dev/",
        "/proc/",
        "/run/",
        "/sys/",
        "/tmp/",
        "/usr/",
        "/var/tmp/",
        "",
        ".",
        "../../../",
    ] {
        let _ = path_is_network_fs_harder(s);
        let _ = path_is_network_fs_harder_at(root.as_fd(), s.strip_prefix('/').unwrap_or(s));
    }
    let missing = "/this/path/should/not/exist/for/test-mount-util/";
    assert_eq!(path_is_network_fs_harder(missing), Err(Errno::ENOENT));

    in_mount_namespace(|| {
        let t = TempDir::new();
        tmpfs(&t.path);
        assert_eq!(path_is_network_fs_harder(&t.path), Ok(false));
        umount2(t.path.as_str(), MntFlags::empty()).unwrap();
        // Options for userspace are not passed on to the kernel, which would refuse them.
        let options = Some("x-systemd-growfs,x-systemd-automount");
        mount_nofollow_verbose(
            LOG_ERR,
            Some("tmpfs"),
            &t.path,
            Some("tmpfs"),
            MsFlags::empty(),
            options,
        )
        .unwrap();
        assert_eq!(path_is_network_fs_harder(&t.path), Ok(false));
        umount2(t.path.as_str(), MntFlags::empty()).unwrap();
    });
}

#[test]
fn umountat() {
    in_mount_namespace(|| {
        let t = TempDir::new();
        std::fs::create_dir(t.p("/foo")).unwrap();
        tmpfs(&t.p("/foo"));
        umountat_detach_verbose(LOG_ERR, t.fd(), "foo").unwrap();
        assert_eq!(
            umountat_detach_verbose(LOG_ERR, t.fd(), "foo"),
            Err(Errno::EINVAL)
        );
    });
}

/// The mount belongs to another mount namespace, for which older kernels need the detour.
#[test]
fn mount_fd_clone_test() {
    in_mount_namespace(|| {
        let t = TempDir::new();
        let flags = SockFlag::SOCK_CLOEXEC;
        let (receiver, sender) =
            socketpair(AddressFamily::Unix, SockType::Datagram, None, flags).unwrap();
        forked(|| {
            tmpfs(&t.path);
            touch(&t.p("/marker")).unwrap();
            let fd = open_tree(AT_FDCWD, &t.path, OPEN_TREE_CLONE | OPEN_TREE_CLOEXEC).unwrap();
            send_one_fd(sender.as_fd(), fd.as_fd(), 0).unwrap();
        });
        let foreign = receive_one_fd(receiver.as_fd(), 0).unwrap();
        let mut replaced = foreign.try_clone().unwrap();
        let first = mount_fd_clone(foreign.as_fd(), true, Some(&mut replaced)).unwrap();
        let second = mount_fd_clone(replaced.as_fd(), true, None).unwrap();
        std::fs::create_dir(t.p("/target")).unwrap();
        for clone in [first, second] {
            forked(|| {
                move_mount(
                    clone.as_fd(),
                    "",
                    AT_FDCWD,
                    &t.p("/target"),
                    MOVE_MOUNT_F_EMPTY_PATH,
                )
                .unwrap();
                assert!(std::fs::exists(t.p("/target/marker")).unwrap());
            });
        }
    });
}
