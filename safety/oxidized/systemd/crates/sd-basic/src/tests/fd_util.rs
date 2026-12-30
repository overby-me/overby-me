use super::*;
use crate::memfd_util::memfd_new_and_seal_string;
use crate::rm_rf::RemoveOnDrop;
use crate::stat_util::{fd_inode_same, fd_verify_regular};
use crate::tmpfile_util::{mkdtemp_open, mkostemp_safe};
use std::os::fd::{AsFd, IntoRawFd};

#[path = "alone.rs"]
mod alone;
use alone::{alone, forked};

fn open(path: &str, flags: OFlag) -> OwnedFd {
    nix::fcntl::open(path, flags | OFlag::O_CLOEXEC, Mode::empty()).unwrap()
}

fn has(fd: impl AsFd, flag: OFlag) -> bool {
    status_flags(fd.as_fd()).unwrap().contains(flag)
}

fn pipe() -> (OwnedFd, OwnedFd) {
    nix::unistd::pipe2(OFlag::O_CLOEXEC).unwrap()
}

/// For use where nobody else opens or closes descriptors.
fn raw(fd: RawFd) -> BorrowedFd<'static> {
    // SAFETY: a closed one is reported by the kernel, and -1 is never passed.
    unsafe { BorrowedFd::borrow_raw(fd) }
}

// The tests that call these run in a process of their own, where nobody else has descriptors.

fn safe_close(fd: RawFd) {
    // SAFETY: see above.
    unsafe { super::safe_close(fd) }
}

fn move_fd(from: RawFd, to: RawFd, cloexec: Option<bool>) -> Result<RawFd> {
    // SAFETY: see above.
    unsafe { super::move_fd(from, to, cloexec) }
}

fn rearrange_stdio(input: RawFd, output: RawFd, error: RawFd) -> Result {
    // SAFETY: see above.
    unsafe { super::rearrange_stdio(input, output, error) }
}

fn close_all_fds(except: &[RawFd]) -> Result {
    // SAFETY: see above.
    unsafe { super::close_all_fds(except) }
}

fn pack_fds(fds: &mut [RawFd]) -> Result {
    // SAFETY: see above.
    unsafe { super::pack_fds(fds) }
}

/// A file that is removed when dropped, together with its directory.
fn temporary_file() -> (RemoveOnDrop, String) {
    let (_, t) = mkdtemp_open(None, OFlag::O_PATH).unwrap();
    let name = format!("{t}/file");
    std::fs::write(&name, "").unwrap();
    (RemoveOnDrop(Some(t)), name)
}

#[test]
fn closed_descriptors_are_noticed() {
    if !alone(module_path!(), "closed_descriptors_are_noticed") {
        return;
    }
    let opath = open("/dev/null", OFlag::O_PATH);
    let real = open("/dev/null", OFlag::O_RDONLY);
    let fd = open("/dev/null", OFlag::O_RDONLY).into_raw_fd();
    assert_eq!(fd_validate(raw(fd)), Ok(()));
    safe_close(fd);
    let bad = raw(fd);
    assert_eq!(fd_validate(bad), Err(Errno::EBADF));
    assert_eq!(fd_reopen(bad, OFlag::O_RDONLY).err(), Some(Errno::EBADF));
    assert_eq!(fd_is_writable(bad), Err(Errno::EBADF));
    assert_eq!(same_fd(bad, bad), Err(Errno::EBADF));
    for good in [opath, real] {
        assert_eq!(same_fd(bad, good.as_fd()), Err(Errno::EBADF));
        assert_eq!(same_fd(good.as_fd(), bad), Err(Errno::EBADF));
    }
    assert_eq!(fd_validate(raw(-libc::EINVAL)), Err(Errno::EBADF));
    safe_close(-1);
}

#[test]
fn duplicates_are_the_same_descriptor() {
    let (r, w) = pipe();
    let copy = fd_dup(r.as_fd()).unwrap();
    let copy_of_copy = fd_dup(copy.as_fd()).unwrap();
    let file = open("/bin/sh", OFlag::O_RDONLY);
    let opath = open("/bin/sh", OFlag::O_PATH);
    let opath_copy = fd_dup(opath.as_fd()).unwrap();

    let groups: [&[&OwnedFd]; 4] = [
        &[&r, &copy, &copy_of_copy],
        &[&w],
        &[&file],
        &[&opath, &opath_copy],
    ];
    for (i, a) in groups.iter().enumerate() {
        for (j, b) in groups.iter().enumerate() {
            for x in *a {
                for y in *b {
                    assert_eq!(same_fd(x.as_fd(), y.as_fd()), Ok(i == j), "{i} {j}");
                }
            }
        }
    }
}

#[test]
fn flags_are_changed_only_if_needed() {
    let (r, _w) = pipe();
    assert_eq!(fd_nonblock(r.as_fd(), true), Ok(true));
    assert_eq!(fd_nonblock(r.as_fd(), true), Ok(false));
    assert!(has(&r, OFlag::O_NONBLOCK));
    assert_eq!(fd_nonblock(r.as_fd(), false), Ok(true));

    let cloexec = || fcntl(&r, FcntlArg::F_GETFD).unwrap() & libc::FD_CLOEXEC != 0;
    fd_cloexec_many(&[-1, r.as_raw_fd()], false).unwrap();
    assert!(!cloexec());
    fd_cloexec(r.as_fd(), true).unwrap();
    assert!(cloexec());
}

#[test]
fn descriptors_move_out_of_the_stdio_range() {
    if !alone(module_path!(), "descriptors_move_out_of_the_stdio_range") {
        return;
    }
    forked(|| {
        safe_close(0);
        let fd = open("/dev/null", OFlag::O_RDONLY);
        assert_eq!(fd.as_raw_fd(), 0);
        let fd = fd_move_above_stdio(fd);
        assert!(fd.as_raw_fd() >= 3);
        assert_eq!(fd_validate(raw(0)), Err(Errno::EBADF));
        // One that is there already stays.
        let n = fd.as_raw_fd();
        assert_eq!(fd_move_above_stdio(fd).as_raw_fd(), n);

        let from = open("/dev/zero", OFlag::O_RDONLY).into_raw_fd();
        assert_eq!(move_fd(from, 9, None), Ok(9));
        assert!(fcntl(raw(9), FcntlArg::F_GETFD).unwrap() & libc::FD_CLOEXEC != 0);
        assert_eq!(move_fd(9, 9, Some(false)), Ok(9));
        assert_eq!(fcntl(raw(9), FcntlArg::F_GETFD), Ok(0));
        assert_eq!(move_fd(-1, 9, None), Err(Errno::EBADF));
    });
}

#[test]
fn stdio_is_rearranged() {
    if !alone(module_path!(), "stdio_is_rearranged") {
        return;
    }
    forked(|| {
        let is_null = |fd| fd_get_path(raw(fd)).as_deref() == Ok("/dev/null");
        safe_close(2);
        make_null_stdio().unwrap();
        assert!((0..3).all(is_null));

        (0..3).for_each(safe_close);
        let (r, w) = pipe();
        assert_eq!((r.as_raw_fd(), w.into_raw_fd()), (0, 1));
        let pipe_read = fd_move_above_stdio(r);
        assert_eq!(open("/dev/full", OFlag::O_WRONLY).into_raw_fd(), 0);
        assert_eq!(
            memfd_new_and_seal_string(Some("data"), "foobar")
                .unwrap()
                .into_raw_fd(),
            2
        );

        // SAFETY: plain system calls on local buffers; std's I/O functions insist on valid stdio.
        let write =
            |fd: RawFd, c: u8| Errno::result(unsafe { libc::write(fd, (&raw const c).cast(), 1) });
        let mut buf = [0u8; 10];
        let mut read = |fd: RawFd| {
            let n = nix::unistd::read(raw(fd), &mut buf).unwrap();
            buf[..n].to_vec()
        };
        rearrange_stdio(2, 0, 1).unwrap();
        assert_eq!(write(1, b'x'), Err(Errno::ENOSPC));
        assert_eq!(write(2, b'z'), Ok(1));
        assert_eq!(read(pipe_read.as_raw_fd()), b"z");
        assert_eq!(read(0), b"foobar");

        rearrange_stdio(-libc::EBADF, 1, 2).unwrap();
        assert_eq!(write(1, b'a'), Err(Errno::ENOSPC));
        assert_eq!(write(2, b'y'), Ok(1));
        assert_eq!(read(pipe_read.as_raw_fd()), b"y");
        assert!(is_null(0));
    });
}

#[test]
fn all_descriptors_but_some_are_closed() {
    if !alone(module_path!(), "all_descriptors_but_some_are_closed") {
        return;
    }
    forked(|| {
        crate::rlimit_util::rlimit_nofile_bump(None).unwrap();
        let n = (get_max_fd().unwrap() as usize - 20).min(5000) & !1;
        let fds: Vec<RawFd> = (0..n / 2)
            .flat_map(|_| {
                let (r, w) = pipe();
                [r.into_raw_fd(), w.into_raw_fd()]
            })
            .collect();
        let open_fds = || {
            fds.iter()
                .copied()
                .filter(|fd| fd_validate(raw(*fd)).is_ok())
                .collect::<Vec<_>>()
        };
        assert_eq!(open_fds(), fds);

        // In no particular order, with neighbours and gaps.
        let mut keep: Vec<RawFd> = fds
            .iter()
            .copied()
            .filter(|fd| fd % 7 < 3 || fd % 100 < 20)
            .rev()
            .collect();
        keep.push(1);
        close_all_fds(&keep).unwrap();
        keep.pop();
        keep.reverse();
        assert_eq!(open_fds(), keep);

        close_all_fds(&[]).unwrap();
        assert!(open_fds().is_empty());
        assert!((0..3).all(|fd| fd_validate(raw(fd)).is_ok()));
    });
}

#[test]
fn descriptors_are_packed_in_order() {
    if !alone(module_path!(), "descriptors_are_packed_in_order") {
        return;
    }
    forked(|| {
        close_all_fds(&[]).unwrap();
        let paths = ["/dev/null", "/dev/zero", "/dev/full", "/"];
        for order in [
            [0, 1, 2, 3],
            [3, 2, 1, 0],
            [1, 0, 3, 2],
            [2, 3, 0, 1],
            [1, 2, 3, 0],
        ] {
            let fds = paths.map(|p| open(p, OFlag::O_RDONLY).into_raw_fd());
            let mut wanted = order.map(|i| fds[i]);
            pack_fds(&mut wanted).unwrap();
            assert_eq!(wanted, [3, 4, 5, 6]);
            for (i, fd) in order.into_iter().zip(wanted) {
                assert_eq!(fd_get_path(raw(fd)).as_deref(), Ok(paths[i]));
            }
            close_all_fds(&[]).unwrap();
        }
    });
}

#[test]
fn descriptors_are_formatted_as_paths() {
    for (fd, expected) in [
        (0, "/proc/self/fd/0"),
        (3, "/proc/self/fd/3"),
        (i32::MAX, "/proc/self/fd/2147483647"),
    ] {
        assert_eq!(format_proc_fd_path(raw(fd)), expected);
    }
    assert_eq!(format_proc_pid_fd_path(1, 2), "/proc/1/fd/2");
}

#[test]
fn reopening_changes_the_mode_but_not_the_inode() {
    let (path, dir) = (OFlag::O_PATH, OFlag::O_DIRECTORY);
    let fd = open("/proc", dir | path);
    // A symlink in /proc/self/fd/ is what makes it work.
    assert_eq!(
        fd_reopen(fd.as_fd(), OFlag::O_NOFOLLOW).err(),
        Some(Errno::ELOOP)
    );
    assert_eq!(
        fd_reopen(fd.as_fd(), dir | OFlag::O_NOFOLLOW).err(),
        Some(Errno::ELOOP)
    );
    let real = fd_reopen(fd.as_fd(), dir | OFlag::O_CLOEXEC).unwrap();
    assert!(has(&real, dir) && !has(&real, path));
    let again = fd_reopen(real.as_fd(), dir | path | OFlag::O_CLOEXEC).unwrap();
    assert!(has(&again, dir) && has(&again, path));
    assert_eq!(fd_inode_same(fd.as_fd(), real.as_fd()), Ok(true));
    assert_eq!(fd_inode_same(fd.as_fd(), again.as_fd()), Ok(true));

    let fd = open("/proc/version", path);
    assert_eq!(fd_reopen(fd.as_fd(), dir).err(), Some(Errno::ENOTDIR));
    let real = fd_reopen(fd.as_fd(), OFlag::O_CLOEXEC).unwrap();
    assert!(!has(&real, path));
    assert_eq!(
        fd_reopen(real.as_fd(), dir | path).err(),
        Some(Errno::ENOTDIR)
    );
    assert_eq!(fd_inode_same(fd.as_fd(), real.as_fd()), Ok(true));
    assert_eq!(
        fd_is_opath(fd_reopen(real.as_fd(), path).unwrap().as_fd()),
        Ok(true)
    );

    // A pinned symlink cannot be followed.
    let link = open("/proc/self", path | OFlag::O_NOFOLLOW);
    let same = fd_reopen(link.as_fd(), path | OFlag::O_CLOEXEC).unwrap();
    assert_eq!(fd_inode_same(link.as_fd(), same.as_fd()), Ok(true));
    assert_eq!(
        fd_reopen(link.as_fd(), OFlag::O_CLOEXEC).err(),
        Some(Errno::ELOOP)
    );

    let root = fd_reopen(XAT_FDROOT, path | OFlag::O_CLOEXEC).unwrap();
    assert_eq!(fd_get_path(root.as_fd()).as_deref(), Ok("/"));
}

#[test]
fn reopening_happens_only_if_the_flags_differ() {
    let (path, dir) = (OFlag::O_PATH, OFlag::O_DIRECTORY);
    let fd = open("/usr/", dir);
    assert!(
        fd_reopen_condition(fd.as_fd(), dir, dir | path)
            .unwrap()
            .is_none()
    );
    let fd = fd_reopen_condition(fd.as_fd(), dir | path, dir | path)
        .unwrap()
        .unwrap();
    assert!(has(&fd, dir | path));
    assert!(
        fd_reopen_condition(fd.as_fd(), dir | path, dir | path)
            .unwrap()
            .is_none()
    );
    let fd = fd_reopen_condition(fd.as_fd(), dir, dir | path)
        .unwrap()
        .unwrap();
    assert!(has(&fd, dir) && !has(&fd, path));
}

#[test]
fn nonblocking_copies_leave_the_original_alone() {
    use nix::unistd::{Whence, lseek, read, write};
    let (_cleanup, name) = temporary_file();
    let nonblock = OFlag::O_NONBLOCK;

    // Output to regular files shares the offset and needs no O_NONBLOCK.
    let fd = open(&name, OFlag::O_RDWR);
    let copy = fd_dup_or_reopen_stdio_nonblock(fd.as_fd(), OFlag::O_WRONLY).unwrap();
    assert_eq!(write(&copy, b"hello"), Ok(5));
    assert_eq!(lseek(&fd, 0, Whence::SeekCur), Ok(5));
    assert!(!has(&fd, nonblock) && !has(&copy, nonblock));

    let fd = open(&name, OFlag::O_WRONLY | OFlag::O_APPEND);
    assert!(has(
        fd_dup_or_reopen_stdio_nonblock(fd.as_fd(), OFlag::O_WRONLY).unwrap(),
        OFlag::O_APPEND
    ));

    // Reading ahead must not move the offset of the original.
    let fd = open(&name, OFlag::O_RDONLY);
    lseek(&fd, 2, Whence::SeekSet).unwrap();
    let copy = fd_dup_or_reopen_stdio_nonblock(fd.as_fd(), OFlag::O_RDONLY).unwrap();
    let mut buf = [0; 4];
    assert_eq!(read(&copy, &mut buf), Ok(3));
    assert_eq!(&buf, b"llo\0");
    assert_eq!(lseek(&fd, 0, Whence::SeekCur), Ok(2));
    assert!(has(&copy, nonblock) && !has(&fd, nonblock));

    let (r, w) = pipe();
    for (fd, mode) in [(r, OFlag::O_RDONLY), (w, OFlag::O_WRONLY)] {
        let copy = fd_dup_or_reopen_stdio_nonblock(fd.as_fd(), mode).unwrap();
        assert!(has(&copy, nonblock) && !has(&fd, nonblock));
    }
}

#[test]
fn fd_get_path_follows_no_final_symlink() {
    if !alone(module_path!(), "fd_get_path_follows_no_final_symlink") {
        return;
    }
    let (tfd, t) = mkdtemp_open(None, OFlag::O_PATH).unwrap();
    let _cleanup = RemoveOnDrop(Some(t.clone()));
    assert_eq!(fd_get_path(tfd.as_fd()), Ok(t.clone()));
    std::env::set_current_dir(&t).unwrap();
    assert_eq!(fd_get_path(AT_FDCWD), Ok(t.clone()));
    assert_eq!(fd_get_path(XAT_FDROOT).as_deref(), Ok("/"));

    let regular = format!("{t}/regular");
    std::fs::write(&regular, "").unwrap();
    std::fs::create_dir(format!("{t}/subdir")).unwrap();
    std::os::unix::fs::symlink("../regular", format!("{t}/subdir/symlink")).unwrap();
    std::os::unix::fs::symlink("subdir", format!("{t}/symdir")).unwrap();
    for dir in [tfd.as_fd(), AT_FDCWD] {
        for path in ["regular", "subdir/symlink", "symdir//./symlink"] {
            let fd = nix::fcntl::openat(dir, path, OFlag::O_CLOEXEC | OFlag::O_PATH, Mode::empty())
                .unwrap();
            assert_eq!(fd_verify_regular(fd.as_fd()), Ok(()));
            assert_eq!(fd_get_path(fd.as_fd()), Ok(regular.clone()));
        }
        for path in ["subdir/symlink", "symdir//./symlink"] {
            let flags = OFlag::O_CLOEXEC | OFlag::O_PATH | OFlag::O_NOFOLLOW;
            let fd = nix::fcntl::openat(dir, path, flags, Mode::empty()).unwrap();
            assert_eq!(fd_verify_regular(fd.as_fd()), Err(Errno::ELOOP));
            assert_eq!(fd_get_path(fd.as_fd()), Ok(format!("{t}/subdir/symlink")));
        }
    }
}

#[test]
fn access_modes_are_vetted() {
    let (_cleanup, name) = temporary_file();
    let (ro, wo, rw) = (OFlag::O_RDONLY, OFlag::O_WRONLY, OFlag::O_RDWR);
    let other = Err(Errno::EPROTOTYPE);
    for (flags, expected, writable) in [
        (rw, [Ok(false), Ok(false), Ok(true)], true),
        (ro, [Ok(true), other, other], false),
        (wo, [other, Ok(true), other], true),
        (OFlag::O_PATH, [Err(Errno::EBADFD); 3], false),
    ] {
        let fd = open(&name, flags);
        assert_eq!(
            [ro, wo, rw].map(|mode| fd_vet_accmode(fd.as_fd(), mode)),
            expected,
            "{flags:?}"
        );
        assert_eq!(fd_is_writable(fd.as_fd()), Ok(writable), "{flags:?}");
    }
    let dir = open("/", OFlag::O_DIRECTORY);
    assert_eq!(fd_vet_accmode(dir.as_fd(), ro), Err(Errno::EISDIR));
    assert_eq!(fd_is_writable(dir.as_fd()), Ok(false));
}

#[test]
fn unusual_flags_are_refused() {
    let (fd, name) = mkostemp_safe("/tmp/test-fd-util.XXXXXX").unwrap();
    assert_eq!(fd_verify_safe_flags(fd.as_fd()), Ok(OFlag::O_RDWR));
    let append = open(&name, OFlag::O_WRONLY | OFlag::O_APPEND);
    std::fs::remove_file(&name).unwrap();
    assert_eq!(fd_verify_safe_flags(append.as_fd()), Err(Errno::EREMOTEIO));
    assert_eq!(
        fd_verify_safe_flags_full(append.as_fd(), OFlag::O_APPEND),
        Ok(OFlag::O_WRONLY | OFlag::O_APPEND)
    );
}

#[test]
fn fdnames_are_printable_without_colon() {
    for (name, valid) in [
        ("", true),
        ("foo", true),
        ("foo bar", true),
        ("foo:bar", false),
        ("foo\n", false),
        ("föö", false),
    ] {
        assert_eq!(fdname_is_valid(name), valid, "{name:?}");
    }
    assert!(fdname_is_valid(&"x".repeat(FDNAME_MAX)));
    assert!(!fdname_is_valid(&"x".repeat(FDNAME_MAX + 1)));
}

#[test]
fn paths_below_the_root_descriptor_become_absolute() {
    let fd = open("/usr", OFlag::O_PATH);
    let resolve = |fd, path| {
        let (fd, path) = resolve_xat_fdroot(fd, path);
        (is_fdcwd(fd), path)
    };
    assert_eq!(resolve(XAT_FDROOT, "usr"), (true, "/usr".into()));
    assert_eq!(resolve(XAT_FDROOT, "/usr"), (true, "/usr".into()));
    assert_eq!(resolve(AT_FDCWD, "usr"), (true, "usr".into()));
    assert_eq!(resolve(fd.as_fd(), "bin"), (false, "bin".into()));
}

#[test]
fn the_kernel_has_a_limit_on_descriptors() {
    assert!(read_nr_open() >= 1024);
    assert!(get_max_fd().unwrap() >= 1023);
}
