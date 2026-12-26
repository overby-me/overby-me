use super::*;
use crate::capability_util::have_effective_cap;
use crate::fd_util::{XAT_FDROOT, fd_get_path};
use crate::mkdir::mkdir_parents;
use crate::path_util::dot_or_dot_dot;
use crate::process_util::{
    ForkFlags, ForkResult, WaitFlags, pidref_safe_fork, pidref_wait_for_terminate_and_check,
};
use crate::rm_rf::{RemoveFlags, rm_rf};
use crate::stat_util::{
    dir_fd_is_root, dir_fd_is_root_or_cwd, fd_inode_same, fd_is_read_only_fs, fd_is_temporary_fs,
    fd_verify_linked, fds_inode_and_mount_same, inode_same_at, path_is_root_at,
};
use crate::time::{now, timespec_load, usec_sub_unsigned};
use crate::tmpfile_util::{mkdtemp_malloc, mkdtemp_open};
use nix::fcntl::{FcntlArg, fcntl};
use nix::sys::stat::{lstat, stat};
use std::os::unix::fs::symlink;

struct TempDir(String);

impl TempDir {
    fn new() -> Self {
        Self(mkdtemp_malloc(None).unwrap())
    }

    fn open() -> (OwnedFd, Self) {
        let (fd, path) = mkdtemp_open(None, OFlag::empty()).unwrap();
        (fd, Self(path))
    }

    fn p(&self, rest: &str) -> String {
        format!("{}{rest}", self.0)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = rm_rf(&self.0, RemoveFlags::ROOT | RemoveFlags::PHYSICAL);
    }
}

fn exists(p: &str) -> bool {
    lstat(p).is_ok()
}

const CLOEXEC: OFlag = OFlag::O_CLOEXEC;

#[test]
fn readlink_and_make_absolute_test() {
    let t = TempDir::new();
    let name = t.p("/dir/original");
    mkdir_parents(&name, 0o755).unwrap();
    touch(&name).unwrap();
    symlink(&name, t.p("/alias")).unwrap();
    assert_eq!(readlink_and_make_absolute(&t.p("/alias")).unwrap(), name);
    symlink("dir/original", t.p("/alias2")).unwrap();
    assert_eq!(readlink_and_make_absolute(&t.p("/alias2")).unwrap(), name);
    assert_eq!(readlink_value(&t.p("/alias2")).unwrap(), "original");
    symlink("dir/", t.p("/alias3")).unwrap();
    assert_eq!(readlink_value(&t.p("/alias3")), Err(Errno::EINVAL));
}

#[test]
fn get_files_in_directory_test() {
    get_files_in_directory("/tmp").unwrap();
    let t = TempDir::new();
    for f in ["/b", "/a", "/.hidden", "/old~"] {
        touch(&t.p(f)).unwrap();
    }
    std::fs::create_dir(t.p("/dir")).unwrap();
    symlink("nowhere", t.p("/link")).unwrap();
    let mut l = get_files_in_directory(&t.0).unwrap();
    l.sort();
    assert_eq!(l, ["a", "b", "link"]);
}

/// In a process of its own, since others read the environment.
#[test]
fn var_tmp() {
    let child = || -> Result {
        let set = |name, value: Option<&str>| crate::env_util::set_unset_env(name, value, true);
        for name in ["TMPDIR", "TEMP", "TMP"] {
            set(name, None)?;
        }
        let expect = |dir: Result<String>, expected| {
            if dir? == expected {
                Ok(())
            } else {
                Err(Errno::EINVAL)
            }
        };
        expect(var_tmp_dir(), "/var/tmp")?;
        set("TMPDIR", Some("/tmp"))?;
        expect(var_tmp_dir(), "/tmp")?;
        set("TMPDIR", Some("/88_does_not_exist_88"))?;
        expect(var_tmp_dir(), "/var/tmp")
    };
    match pidref_safe_fork("(var-tmp)", ForkFlags::DEATHSIG_SIGKILL).unwrap() {
        // SAFETY: a forked child must not run the exit handlers of its parent.
        ForkResult::Child(_) => unsafe { libc::_exit(child().map_or_else(|e| e as i32, |()| 0)) },
        ForkResult::Parent(pidref) => {
            assert_eq!(
                pidref_wait_for_terminate_and_check(None, &pidref, WaitFlags::empty()),
                Ok(0)
            );
        }
    }
}

#[test]
fn dot_or_dot_dot_test() {
    for (p, expected) in [
        ("", false),
        ("xxx", false),
        (".", true),
        ("..", true),
        (".foo", false),
        ("..foo", false),
    ] {
        assert_eq!(dot_or_dot_dot(p), expected);
    }
}

#[test]
fn access_fd_test() {
    let t = TempDir::new();
    let fd = open(
        t.0.as_str(),
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | CLOEXEC,
        Mode::empty(),
    )
    .unwrap();
    for m in [libc::R_OK, libc::F_OK, libc::W_OK] {
        access_fd(fd.as_fd(), m).unwrap();
    }
    nix::sys::stat::fchmod(&fd, Mode::empty()).unwrap();
    access_fd(fd.as_fd(), libc::F_OK).unwrap();
    let expected = if nix::unistd::geteuid().is_root() {
        Ok(())
    } else {
        Err(Errno::EACCES)
    };
    assert_eq!(access_fd(fd.as_fd(), libc::R_OK), expected);
    assert_eq!(access_fd(fd.as_fd(), libc::W_OK), expected);
}

#[test]
fn touch_file_test() {
    let root = nix::unistd::geteuid().is_root();
    let test_uid = if root {
        65534
    } else {
        nix::unistd::getuid().as_raw()
    };
    let test_gid = if root {
        65534
    } else {
        nix::unistd::getgid().as_raw()
    };
    let test_mtime = usec_sub_unsigned(now(libc::CLOCK_REALTIME), 7 * 24 * 3600 * USEC_PER_SEC);
    let t = TempDir::new();
    let m = Mode::from_bits_truncate(0o775);

    std::fs::create_dir(t.p("/dir")).unwrap();
    nix::unistd::mkfifo(t.p("/fifo").as_str(), m).unwrap();
    nix::sys::stat::mknod(t.p("/sock").as_str(), SFlag::S_IFSOCK, m, 0).unwrap();
    symlink("target", t.p("/lnk")).unwrap();
    for (a, kind) in [
        ("/regular", libc::S_IFREG),
        ("/dir", libc::S_IFDIR),
        ("/fifo", libc::S_IFIFO),
        ("/sock", libc::S_IFSOCK),
        ("/lnk", libc::S_IFLNK),
    ] {
        touch_file(&t.p(a), false, test_mtime, test_uid, test_gid, 0o640).unwrap();
        let st = lstat(t.p(a).as_str()).unwrap();
        assert_eq!(
            (st.st_uid, st.st_gid, st.st_mode & libc::S_IFMT),
            (test_uid, test_gid, kind),
            "{a}"
        );
        if kind != libc::S_IFLNK {
            assert_eq!(st.st_mode & 0o777, 0o640, "{a}");
        }
        let mtime = libc::timespec {
            tv_sec: st.st_mtime,
            tv_nsec: st.st_mtime_nsec,
        };
        assert_eq!(timespec_load(&mtime), test_mtime, "{a}");
    }
    touch_file(
        &t.p("/x/y/z"),
        true,
        USEC_INFINITY,
        UID_INVALID,
        GID_INVALID,
        MODE_INVALID,
    )
    .unwrap();
    assert!(exists(&t.p("/x/y/z")));
}

#[test]
fn unlinkat_deallocate_test() {
    let t = TempDir::new();
    let p = t.p("/unlink-deallocation");
    let fd = open(
        p.as_str(),
        OFlag::O_WRONLY | CLOEXEC | OFlag::O_CREAT | OFlag::O_EXCL,
        mode(0o600),
    )
    .unwrap();
    nix::unistd::write(&fd, b"hallo\n").unwrap();
    let st = fstat(&fd).unwrap();
    assert_eq!((st.st_size, st.st_nlink), (6, 1));
    unlinkat_deallocate(AT_FDCWD, &p, UnlinkDeallocateFlags::ERASE).unwrap();
    let st = fstat(&fd).unwrap();
    // Punching a hole keeps the size, truncating does not.
    assert!(matches!(st.st_size, 0 | 6));
    assert_eq!((st.st_blocks, st.st_nlink), (0, 0));
    assert_eq!(
        unlinkat_deallocate(AT_FDCWD, &p, UnlinkDeallocateFlags::empty()),
        Err(Errno::ENOENT)
    );
}

#[test]
fn rename_noreplace_test() {
    let t = TempDir::new();
    let table = ["/reg", "/dir", "/fifo", "/socket", "/symlink"].map(|a| t.p(a));
    let m = Mode::from_bits_truncate(0o777);
    touch(&table[0]).unwrap();
    std::fs::create_dir(&table[1]).unwrap();
    nix::unistd::mkfifo(table[2].as_str(), m).unwrap();
    nix::sys::stat::mknod(table[3].as_str(), SFlag::S_IFSOCK, m, 0).unwrap();
    symlink("foobar", &table[4]).unwrap();
    let y = t.p("/somethingelse");
    for x in &table {
        for w in &table {
            assert_eq!(
                rename_noreplace(AT_FDCWD, x, AT_FDCWD, w),
                Err(Errno::EEXIST),
                "{x} {w}"
            );
        }
        rename_noreplace(AT_FDCWD, x, AT_FDCWD, &y).unwrap();
        rename_noreplace(AT_FDCWD, &y, AT_FDCWD, x).unwrap();
    }
}

#[test]
fn chmod_and_chown_test() {
    let t = TempDir::new();
    // Without privileges only our own IDs work.
    let root = nix::unistd::geteuid().is_root();
    let (uid, gid) = if root {
        (1, 2)
    } else {
        (
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
    };
    touch(&t.p("/reg")).unwrap();
    std::fs::create_dir(t.p("/dir")).unwrap();
    symlink("idontexist", t.p("/lnk")).unwrap();
    let kinds = [
        ("/reg", libc::S_IFREG),
        ("/dir", libc::S_IFDIR),
        ("/lnk", libc::S_IFLNK),
    ];
    for (p, kind) in kinds {
        let p = t.p(p);
        chmod_and_chown(&p, kind | 0o321, uid, gid).unwrap();
        for (_, other) in kinds.iter().filter(|(_, k)| *k != kind) {
            assert_eq!(
                chmod_and_chown(&p, other | 0o555, uid, gid),
                Err(Errno::EINVAL)
            );
        }
        let st = lstat(p.as_str()).unwrap();
        assert_eq!(st.st_mode & libc::S_IFMT, kind);
        if kind != libc::S_IFLNK {
            assert_eq!(st.st_mode & 0o7777, 0o321);
            assert_eq!(chmod_and_chown(&p, 0o321, uid, gid), Ok(false));
            assert_eq!(chmod_and_chown(&p, 0o4321, uid, gid), Ok(true));
        }
    }
}

#[test]
fn conservative_rename_test() {
    let t = TempDir::new();
    let (p, q) = (t.p("/p"), t.p("/q"));
    let mut buffer = vec![0u8; 16 * 1024 + 4711];
    random_bytes(&mut buffer);
    let create = |name: &str, data: &[u8]| {
        std::fs::write(name, data).unwrap();
        nix::sys::stat::fchmodat(AT_FDCWD, name, mode(0o600), FchmodatFlags::FollowSymlink)
            .unwrap();
    };
    let rename = || {
        let r = conservative_rename(&q, &p).unwrap();
        assert!(!exists(&q));
        r
    };
    create(&p, &buffer);
    // Hard links and copies are detected.
    std::fs::hard_link(&p, &q).unwrap();
    assert!(!rename());
    create(&q, &buffer);
    assert!(!rename());
    // Small changes, longer and shorter files as well.
    buffer[47] = !buffer[47];
    create(&q, &buffer);
    assert!(rename());
    create(&q, &buffer);
    assert!(!rename());
    buffer.push(47);
    create(&q, &buffer);
    assert!(rename());
    buffer.pop();
    create(&q, &buffer);
    assert!(rename());
    // The size of the block that is compared at once.
    create(&p, &buffer[..16 * 1024]);
    create(&q, &buffer[..16 * 1024]);
    assert!(!rename());
}

#[test]
fn rmdir_parents_test() {
    let t = TempDir::new();
    let eee = "/aaa/bbb/ccc/ddd/eee";
    for (path, stop, expected) in [
        ("/aaa/../hoge/foo", "/hoge/foo", None),
        ("/aaa/bbb/ccc", "/hoge/../aaa", None),
        (eee, "/aaa/bbb/ccc/ddd", Some(("/aaa/bbb/ccc/ddd", "/eee"))),
        (eee, "/aaa/bbb/ccc", Some(("/aaa/bbb/ccc", "/ddd"))),
        (eee, "/aaa/bbb", Some(("/aaa/bbb", "/ccc"))),
        (eee, "/aaa", Some(("/aaa", "/bbb"))),
        (eee, "/", Some(("/", "aaa"))),
        (eee, "/aaa/hoge/foo", Some(("/aaa", "/bbb"))),
        (
            "/aaa////bbb/.//ccc//ddd/eee///./.",
            "///././aaa/.",
            Some(("/aaa", "/bbb")),
        ),
    ] {
        let (p, s) = (t.p(path), t.p(stop));
        let Some((exist, nonexist)) = expected else {
            assert_eq!(rmdir_parents(&p, &s), Err(Errno::EINVAL));
            continue;
        };
        mkdir_parents(&p, 0o700).unwrap();
        rmdir_parents(&p, &s).unwrap();
        assert!(exists(&t.p(exist)), "{path} {stop}");
        assert!(
            !exists(&t.p(&format!("{exist}{nonexist}"))),
            "{path} {stop}"
        );
    }
}

#[test]
fn open_mkdir_at_test() {
    let excl = OFlag::O_EXCL | CLOEXEC;
    let t = TempDir::new();
    for p in ["/", ".", "/proc", "/bin/sh", &t.0] {
        assert_eq!(
            open_mkdir_at(AT_FDCWD, p, excl, 0).map(drop),
            Err(Errno::EEXIST),
            "{p}"
        );
    }
    assert_eq!(
        open_mkdir_at(AT_FDCWD, "/bin/sh", CLOEXEC, 0).map(drop),
        Err(Errno::EEXIST)
    );
    assert_eq!(
        open_mkdir_at(AT_FDCWD, &t.0, OFlag::O_PATH | excl, 0).map(drop),
        Err(Errno::EEXIST)
    );
    assert_eq!(
        open_mkdir_at(AT_FDCWD, "/", OFlag::O_RDWR, 0).map(drop),
        Err(Errno::EINVAL)
    );
    for p in ["/", "."] {
        let fd = open_mkdir_at(AT_FDCWD, p, CLOEXEC, 0).unwrap();
        assert!(stat_inode_same(&stat(p).unwrap(), &fstat(&fd).unwrap()));
    }
    open_mkdir_at(AT_FDCWD, "/proc", CLOEXEC, 0).unwrap();
    open_mkdir_at(AT_FDCWD, &t.0, CLOEXEC, 0).unwrap();

    let fd = open_mkdir_at(AT_FDCWD, &t.0, OFlag::O_PATH | CLOEXEC, 0).unwrap();
    let sub = open_mkdir_at(fd.as_fd(), "xxx", OFlag::O_PATH | excl, 0o700).unwrap();
    assert_eq!(
        open_mkdir_at(fd.as_fd(), "xxx", OFlag::O_PATH | excl, 0).map(drop),
        Err(Errno::EEXIST)
    );
    open_mkdir_at(sub.as_fd(), "yyy", excl, 0o700).unwrap();
    assert_eq!(
        open_mkdir_at(sub.as_fd(), "yyy", excl, 0).map(drop),
        Err(Errno::EEXIST)
    );
    assert_eq!(
        open_mkdir_at(fd.as_fd(), "xxx/yyy", excl, 0).map(drop),
        Err(Errno::EEXIST)
    );
    open_mkdir_at(fd.as_fd(), "xxx/yyy", CLOEXEC, 0o700).unwrap();
}

#[test]
fn openat_report_new_test() {
    let (tfd, _t) = TempDir::open();
    let tfd = tfd.as_fd();
    let (rw, create) = (
        OFlag::O_RDWR | CLOEXEC,
        OFlag::O_RDWR | OFlag::O_CREAT | CLOEXEC,
    );
    let report = |name, flags| openat_report_new(tfd, name, flags, 0o666).map(|(_, new)| new);
    let remove = || unlinkat(tfd, "test", UnlinkatFlags::NoRemoveDir).unwrap();

    for _ in 0..2 {
        assert_eq!(report("test", create), Ok(true));
        assert_eq!(report("test", create), Ok(false));
        assert_eq!(report("test", rw), Ok(false));
        assert_eq!(report("test", create | OFlag::O_EXCL), Err(Errno::EEXIST));
        remove();
    }
    assert_eq!(report("test", rw), Err(Errno::ENOENT));
    assert_eq!(report("test", create | OFlag::O_EXCL), Ok(true));

    // Never creates anything through a symlink.
    symlinkat("target", tfd, "link").unwrap();
    assert_eq!(report("link", create), Err(Errno::EEXIST));
    assert_eq!(report("target", create), Ok(true));
    assert_eq!(report("link", create), Ok(false));
}

#[test]
fn xopenat_full_test() {
    let (tfd, _t) = TempDir::open();
    let tfd = tfd.as_fd();
    let open = |name, flags, m| xopenat_full(tfd, name, flags | CLOEXEC, XOpenFlags::empty(), m);
    let dir = OFlag::O_DIRECTORY | OFlag::O_CREAT;
    fd_verify_directory(open("abc", dir | OFlag::O_EXCL, 0o755).unwrap().as_fd()).unwrap();
    assert_eq!(
        open("abc", dir | OFlag::O_EXCL, 0o755).map(drop),
        Err(Errno::EEXIST)
    );
    fd_verify_directory(open("abc", dir, 0o755).unwrap().as_fd()).unwrap();
    fd_verify_regular(
        open("def", OFlag::O_CREAT | OFlag::O_EXCL, 0o644)
            .unwrap()
            .as_fd(),
    )
    .unwrap();
    // An empty path reopens the descriptor.
    let fd = open("def", OFlag::O_PATH, 0).unwrap();
    xopenat_full(
        fd.as_fd(),
        "",
        OFlag::O_RDWR | CLOEXEC,
        XOpenFlags::empty(),
        0o644,
    )
    .unwrap();
}

#[test]
fn xopenat_regular() {
    let t = TempDir::new();
    let open = |p: &str, flags| {
        xopenat_full(AT_FDCWD, p, flags | CLOEXEC, XOpenFlags::REGULAR, 0o600).map(drop)
    };
    let nofollow = OFlag::O_NOFOLLOW;
    assert_eq!(open("/dev/null", OFlag::O_RDWR), Err(Errno::EBADFD));
    assert_eq!(open("/proc", OFlag::O_RDONLY), Err(Errno::EISDIR));
    assert_eq!(open("/proc/self", OFlag::O_RDONLY), Err(Errno::EISDIR));
    assert_eq!(open("/proc/self", nofollow), Err(Errno::ELOOP));
    assert_eq!(open("/proc/mounts", OFlag::O_RDONLY), Ok(()));
    assert_eq!(open("/proc/mounts", nofollow), Err(Errno::ELOOP));
    assert_eq!(open("/proc/mounts", OFlag::O_PATH), Ok(()));
    let p = t.p("/xopenat-regular-test");
    assert_eq!(open(&p, OFlag::O_RDWR | OFlag::O_CREAT), Ok(()));
    assert_eq!(
        open(&p, OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_EXCL),
        Err(Errno::EEXIST)
    );
}

#[test]
fn xopenat_socket() {
    let (tfd, t) = TempDir::open();
    let tfd = tfd.as_fd();
    let _listener = std::os::unix::net::UnixListener::bind(t.p("/test.sock")).unwrap();
    std::fs::create_dir(t.p("/dir")).unwrap();
    touch(&t.p("/reg")).unwrap();
    let flags = OFlag::O_PATH | CLOEXEC;
    for (name, expected) in [
        ("test.sock", Ok(())),
        ("dir", Err(Errno::EISDIR)),
        ("reg", Err(Errno::ENOTSOCK)),
    ] {
        assert_eq!(
            xopenat_full(tfd, name, flags, XOpenFlags::SOCKET, 0).map(drop),
            expected
        );
        let fd = xopenat(tfd, name, flags).unwrap();
        assert_eq!(
            xopenat_full(fd.as_fd(), "", flags, XOpenFlags::SOCKET, 0).map(drop),
            expected
        );
    }
}

#[test]
fn xopenat_trigger_automount() {
    let flags = OFlag::O_PATH | CLOEXEC | OFlag::O_DIRECTORY;
    let fd = xopenat_full(AT_FDCWD, "/usr", flags, XOpenFlags::TRIGGER_AUTOMOUNT, 0).unwrap();
    let fd2 = xopenat(AT_FDCWD, "/usr", flags).unwrap();
    assert!(fd_inode_same(fd.as_fd(), fd2.as_fd()).unwrap());
    let r = xopenat_full(
        AT_FDCWD,
        "/proc/version",
        flags,
        XOpenFlags::TRIGGER_AUTOMOUNT,
        0,
    );
    assert_eq!(r.map(drop), Err(Errno::ENOTDIR));
}

#[test]
fn xopenat_auto_rw_ro() {
    let (tfd, _t) = TempDir::open();
    let tfd = tfd.as_fd();
    let auto = XOpenFlags::AUTO_RW_RO;
    let accmode = |fd: BorrowedFd, name: &str, flags: OFlag, extra: XOpenFlags| {
        let fd = xopenat_full(fd, name, flags | CLOEXEC, auto | extra, 0o644).unwrap();
        OFlag::from_bits_retain(fcntl(&fd, FcntlArg::F_GETFL).unwrap()) & OFlag::O_ACCMODE
    };
    let (plain, regular) = (XOpenFlags::empty(), XOpenFlags::REGULAR);
    let create = OFlag::O_CREAT | OFlag::O_EXCL;
    assert_eq!(accmode(tfd, "rw", create, plain), OFlag::O_RDWR);
    assert_eq!(accmode(tfd, "rw2", create, regular), OFlag::O_RDWR);
    let path_fd = xopenat(tfd, "rw", OFlag::O_PATH | CLOEXEC).unwrap();
    assert_eq!(
        accmode(path_fd.as_fd(), "", OFlag::empty(), plain),
        OFlag::O_RDWR
    );

    // Directories can only be read.
    assert_eq!(
        accmode(tfd, "subdir", OFlag::O_DIRECTORY | OFlag::O_CREAT, plain),
        OFlag::O_RDONLY
    );
    assert_eq!(
        accmode(tfd, "subdir", OFlag::O_DIRECTORY, plain),
        OFlag::O_RDONLY
    );
    let r = xopenat_full(tfd, "rw", OFlag::O_PATH | CLOEXEC, auto, 0);
    assert_eq!(r.map(drop), Err(Errno::EINVAL));

    // Neither can files without the permission, but this one overrides that.
    if have_effective_cap(crate::capability_util::CAP_DAC_OVERRIDE) == Ok(true) {
        return;
    }
    openat(tfd, "ro", create | OFlag::O_WRONLY | CLOEXEC, mode(0o444)).unwrap();
    assert_eq!(accmode(tfd, "ro", OFlag::empty(), plain), OFlag::O_RDONLY);
    assert_eq!(accmode(tfd, "ro", OFlag::empty(), regular), OFlag::O_RDONLY);
    let path_fd = xopenat(tfd, "ro", OFlag::O_PATH | CLOEXEC).unwrap();
    assert_eq!(
        accmode(path_fd.as_fd(), "", OFlag::empty(), plain),
        OFlag::O_RDONLY
    );
}

/// A lock on a directory that is removed before it is released. Threads do, instead of upstream's
/// processes, since these locks belong to the open file.
#[test]
fn xopenat_lock_full_test() {
    let (tfd, t) = TempDir::open();
    let dir = OFlag::O_DIRECTORY | CLOEXEC;
    let lock = |flags, kind, operation| {
        xopenat_lock_full(
            tfd.as_fd(),
            "abc",
            flags,
            XOpenFlags::empty(),
            0o755,
            kind,
            operation,
        )
    };
    let fd = lock(dir | OFlag::O_CREAT, LockType::Bsd, libc::LOCK_EX).unwrap();
    fd_verify_directory(fd.as_fd()).unwrap();
    let busy = || lock(dir, LockType::Bsd, libc::LOCK_EX | libc::LOCK_NB).map(drop);
    assert_eq!(busy(), Err(Errno::EAGAIN));
    std::thread::scope(|s| {
        let waiter = s.spawn(|| {
            let fd = lock(dir | OFlag::O_CREAT, LockType::Bsd, libc::LOCK_EX).unwrap();
            assert!(exists(&t.p("/abc")));
            fd_verify_directory(fd.as_fd()).unwrap();
            assert_eq!(busy(), Err(Errno::EAGAIN));
        });
        // Enough for the other one to open the old directory; if not, there is just less to test.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::remove_dir(t.p("/abc")).unwrap();
        drop(fd);
        waiter.join().unwrap();
    });
    assert_eq!(
        lock(OFlag::empty(), LockType::Posix, libc::LOCK_EX).map(drop),
        Err(Errno::EBADF)
    );
    assert_eq!(
        lock(OFlag::O_DIRECTORY, LockType::Posix, libc::LOCK_EX).map(drop),
        Err(Errno::EBADF)
    );
}

#[test]
fn linkat_replace_test() {
    let (tfd, _t) = TempDir::open();
    let tfd = tfd.as_fd();
    let same =
        |a: &OwnedFd, name| inode_same_at(a.as_fd(), "", tfd, name, libc::AT_EMPTY_PATH).unwrap();
    let create = OFlag::O_CREAT | OFlag::O_RDWR | CLOEXEC;
    let fd1 = openat(tfd, "foo", create, mode(0o600)).unwrap();
    linkat_replace(tfd, Some("foo"), tfd, "bar").unwrap();
    linkat_replace(tfd, Some("foo"), tfd, "bar").unwrap();
    assert!(same(&fd1, "bar"));
    let fd2 = openat(tfd, "baz", create, mode(0o600)).unwrap();
    assert!(!same(&fd1, "baz"));
    linkat_replace(tfd, Some("foo"), tfd, "baz").unwrap();
    assert!(same(&fd1, "baz") && !same(&fd2, "baz"));
    linkat_replace(fd2.as_fd(), None, tfd, "baz").unwrap_err();
    linkat_replace(fd1.as_fd(), None, tfd, "new").unwrap();
    assert!(same(&fd1, "new"));
    assert_eq!(
        linkat_replace(tfd, Some("foo/"), tfd, "bar"),
        Err(Errno::EISDIR)
    );
    assert_eq!(
        linkat_replace(AT_FDCWD, None, tfd, "bar"),
        Err(Errno::EISDIR)
    );
}

#[test]
fn readlinkat_malloc_test() {
    let (tfd, t) = TempDir::open();
    let expect = "hgoehogefoobar";
    symlinkat(expect, &tfd, "linkname").unwrap();
    assert_eq!(readlinkat_malloc(tfd.as_fd(), "linkname").unwrap(), expect);
    let fd = openat(
        &tfd,
        "linkname",
        OFlag::O_PATH | OFlag::O_NOFOLLOW | CLOEXEC,
        Mode::empty(),
    )
    .unwrap();
    assert_eq!(readlinkat_malloc(fd.as_fd(), "").unwrap(), expect);
    assert_eq!(readlink_malloc(&t.p("/linkname")).unwrap(), expect);
    assert_eq!(readlinkat_malloc(AT_FDCWD, ""), Err(Errno::EISDIR));
    assert_eq!(readlink_malloc(&t.0), Err(Errno::EINVAL));
}

#[test]
fn atomic_and_idempotent_creation() {
    let t = TempDir::new();
    let l = t.p("/dir/link");
    mkdir_parents(&l, 0o755).unwrap();
    for _ in 0..2 {
        symlink_idempotent(&t.p("/target"), &l, true).unwrap();
    }
    assert_eq!(readlink_malloc(&l).unwrap(), "../target");
    assert_eq!(symlink_idempotent("other", &l, false), Err(Errno::EEXIST));
    symlink_atomic("other", &l).unwrap();
    assert_eq!(readlink_malloc(&l).unwrap(), "other");
    mkfifo_atomic(&l, 0o600).unwrap();
    assert_eq!(
        lstat(l.as_str()).unwrap().st_mode & libc::S_IFMT,
        libc::S_IFIFO
    );
    assert_eq!(symlink_idempotent("other", &l, false), Err(Errno::EEXIST));
    mknod_atomic(&l, libc::S_IFREG | 0o600, 0).unwrap();
    assert_eq!(
        lstat(l.as_str()).unwrap().st_mode & libc::S_IFMT,
        libc::S_IFREG
    );
    assert_eq!(get_files_in_directory(&t.p("/dir")).unwrap(), ["link"]);
}

#[test]
fn xat_fdroot() {
    let root = XAT_FDROOT;
    assert_eq!(fd_get_path(root).unwrap(), "/");
    let fd = fd_reopen(root, CLOEXEC).unwrap();
    let fd = fd.as_fd();
    for f in [root, fd] {
        for p in ["", ".", "/"] {
            assert_eq!(path_is_root_at(f, p), Ok(true), "{p}");
        }
        assert_eq!(dir_fd_is_root(f), Ok(true));
        assert_eq!(dir_fd_is_root_or_cwd(f), Ok(true));
        access_fd(f, libc::F_OK).unwrap();
        fd_verify_directory(f).unwrap();
        fd_verify_linked(f).unwrap();
        for g in [root, fd] {
            assert_eq!(fds_inode_and_mount_same(f, g), Ok(true));
        }
    }
    assert_eq!(dir_fd_is_root_or_cwd(AT_FDCWD), Ok(true));
    assert_eq!(path_is_root_at(AT_FDCWD, "/tmp"), Ok(false));
    for p in [".", "/"] {
        fd_verify_directory(xopenat(root, p, OFlag::O_RDONLY).unwrap().as_fd()).unwrap();
    }
    assert_eq!(
        fd_is_read_only_fs(fd).unwrap(),
        fd_is_read_only_fs(root).unwrap()
    );
    assert_eq!(
        fd_is_temporary_fs(fd).unwrap(),
        fd_is_temporary_fs(root).unwrap()
    );
}

#[test]
fn parse_cifs_service_test() {
    let ok =
        |h: &str, s: &str, d: Option<&str>| Ok((h.to_owned(), s.to_owned(), d.map(String::from)));
    for (f, expected) in [
        ("//foo/bar/baz", ok("foo", "bar", Some("baz"))),
        ("\\\\foo\\bar\\baz", ok("foo", "bar", Some("baz"))),
        ("//foo/bar", ok("foo", "bar", None)),
        ("\\\\foo\\bar", ok("foo", "bar", None)),
        ("//foo/bar/baz/uuu", ok("foo", "bar", Some("baz/uuu"))),
        ("\\\\foo\\bar\\baz\\uuu", ok("foo", "bar", Some("baz/uuu"))),
    ] {
        assert_eq!(parse_cifs_service(f), expected, "{f}");
    }
    for f in [
        "",
        "abc",
        "abc/cde/efg",
        "//foo/bar/baz/..",
        "//foo///",
        "//foo/.",
        "//foo/a/.",
        "//./a",
    ] {
        assert_eq!(parse_cifs_service(f), Err(Errno::EINVAL), "{f}");
    }
}

#[test]
fn fchmod_umask_test() {
    // The umask of this thread, which is not that of the process.
    nix::sched::unshare(nix::sched::CloneFlags::CLONE_FS).unwrap();
    let t = TempDir::new();
    touch(&t.p("/file")).unwrap();
    let fd = open(
        t.p("/file").as_str(),
        OFlag::O_RDWR | CLOEXEC,
        Mode::empty(),
    )
    .unwrap();
    for (umask, expected) in [(0o022, 0o755), (0o027, 0o750), (0, 0o777)] {
        let guard = UmaskGuard::new(umask);
        fchmod_umask(fd.as_fd(), 0o777).unwrap();
        assert_eq!(fstat(&fd).unwrap().st_mode & 0o7777, expected);
        assert_eq!(UmaskGuard::new(0).saved(), umask);
        drop(guard);
    }
}
