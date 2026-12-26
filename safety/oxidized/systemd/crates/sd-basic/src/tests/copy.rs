use super::*;
use crate::chase::{ChaseFlags, chase};
use crate::fd_util::AT_FDCWD;
use crate::fs_util::{readlinkat_malloc, xopenat, xopenat_lock};
use crate::lock_util::LockType;
use crate::mkdir::mkdir_parents;
use crate::stat_util::MODE_INVALID;
use crate::xattr_util::lgetxattr_malloc;
use helpers::{TempDir, in_mount_namespace};
use nix::unistd::{Whence, ftruncate};
use std::os::unix::fs::{MetadataExt, symlink};

#[path = "alone.rs"]
mod alone;
use alone::alone;

#[path = "fs_helpers.rs"]
mod helpers;

const NONE: CopyFlags = CopyFlags::empty();

fn read(t: &TempDir, name: &str) -> String {
    std::fs::read_to_string(t.p(&format!("/{name}"))).unwrap()
}

fn create(p: &str) -> OwnedFd {
    let flags = OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_RDWR | OFlag::O_CLOEXEC;
    nix::fcntl::open(p, flags, Mode::from_bits_truncate(0o600)).unwrap()
}

fn size(fd: &OwnedFd) -> u64 {
    fstat(fd).unwrap().st_size as u64
}

#[test]
fn copy_file_test() {
    let t = TempDir::new();
    std::fs::write(t.p("/fn"), "foo bar bar bar foo\n").unwrap();
    std::fs::write(t.p("/copy"), "").unwrap();
    assert!(
        copy_file(&t.p("/fn"), &t.p("/copy"), OFlag::empty(), 0o644, NONE)
            .unwrap()
            .is_none()
    );
    assert_eq!(read(&t, "copy"), "foo bar bar bar foo\n");
}

#[test]
fn copy_tree_replace_file() {
    let t = TempDir::new();
    let (src, dst) = (t.p("/src"), t.p("/dst"));
    std::fs::write(&src, "bar bar\n").unwrap();
    std::fs::write(&dst, "foo foo foo\n").unwrap();
    assert_eq!(copy_tree(&src, &dst, None, None, NONE), Err(Errno::EEXIST));
    assert_eq!(read(&t, "dst"), "foo foo foo\n");
    assert_eq!(
        copy_tree(&src, &dst, None, None, CopyFlags::REPLACE),
        Ok(())
    );
    assert_eq!(read(&t, "dst"), "bar bar\n");
}

#[test]
fn copy_tree_replace_dirs() {
    let (src, dst) = (TempDir::new(), TempDir::new());
    for (t, kind) in [(&src, "src"), (&dst, "dest")] {
        std::fs::write(t.p("/foo"), format!("{kind} file 1\n")).unwrap();
        std::fs::write(t.p("/bar"), format!("{kind} file 2\n")).unwrap();
    }
    let expect = |t: &TempDir, kind: &str| {
        assert_eq!(read(t, "foo"), format!("{kind} file 1\n"));
        assert_eq!(read(t, "bar"), format!("{kind} file 2\n"));
    };
    assert_eq!(
        copy_tree_at(src.fd(), ".", dst.fd(), ".", None, None, NONE),
        Err(Errno::EEXIST)
    );
    expect(&src, "src");
    expect(&dst, "dest");
    let flags = CopyFlags::REPLACE | CopyFlags::MERGE;
    assert_eq!(
        copy_tree_at(src.fd(), ".", dst.fd(), ".", None, None, flags),
        Ok(())
    );
    expect(&src, "src");
    expect(&dst, "src");
}

#[test]
fn copy_file_fd_test() {
    let t = TempDir::new();
    let text = "boohoo\nfoo\n\tbar\n";
    std::fs::write(t.p("/in"), text).unwrap();
    let out = create(&t.p("/out"));
    let missing = copy_file_fd("/a/file/which/does/not/exist/i/guess", out.as_fd(), NONE);
    assert_eq!(missing, Err(Errno::ENOENT));
    copy_file_fd(&t.p("/in"), out.as_fd(), NONE).unwrap();
    assert_eq!(read(&t, "out"), text);
}

#[test]
fn copy_tree_test() {
    let t = TempDir::new();
    let (original, copy) = (t.p("/original"), t.p("/copy"));
    let files = [
        "file",
        "dir1/file",
        "dir1/dir2/file",
        "dir1/dir2/dir3/dir4/dir5/file",
    ];
    let write = |p: &str, data: &str| {
        let p = format!("{original}/{p}");
        mkdir_parents(&p, 0o755).unwrap();
        std::fs::write(&p, data).unwrap();
        p
    };
    // Whether there are extended attributes depends on the file system.
    let mut xattr_worked = None;
    for f in files {
        let p = std::ffi::CString::new(write(f, "file\n")).unwrap();
        // SAFETY: strings with a NUL, and the length of the value.
        let r = unsafe {
            libc::setxattr(
                p.as_ptr(),
                c"user.testxattr".as_ptr(),
                f.as_ptr().cast(),
                f.len(),
                0,
            )
        };
        assert!(xattr_worked.is_none_or(|w| w == (r >= 0)));
        xattr_worked = Some(r >= 0);
    }
    let symlinks = [("link", "file"), ("link2", "dir1/file")];
    for (link, to) in symlinks {
        symlink(format!("{original}/{to}"), format!("{original}/{link}")).unwrap();
    }
    let hardlinks = [("hlink", "file"), ("hlink2", "dir1/file")];
    for (link, to) in hardlinks {
        std::fs::hard_link(format!("{original}/{to}"), format!("{original}/{link}")).unwrap();
    }
    let socket = format!("{original}/unixsock");
    let mode = Mode::from_bits_truncate(0o644);
    nix::sys::stat::mknod(socket.as_str(), nix::sys::stat::SFlag::S_IFSOCK, mode, 0).unwrap();
    write("ignore/file", "ignore\n");
    write("denycontents/file", "denied\n");
    let key = |p: &str| {
        InodeKey::from(&nix::sys::stat::stat(format!("{original}/{p}").as_str()).unwrap())
    };
    let denylist = HashMap::from([
        (key("ignore/file"), DenyType::Inode),
        (key("denycontents"), DenyType::Contents),
    ]);
    let copy_with = |from: &str, flags| {
        let mut options = CopyTreeOptions {
            flags,
            denylist: Some(&denylist),
            ..Default::default()
        };
        copy_tree_at_full(AT_FDCWD, from, AT_FDCWD, &copy, &mut options)
    };
    assert_eq!(
        copy_with(&original, CopyFlags::MERGE | CopyFlags::HARDLINKS),
        Ok(())
    );

    for f in files {
        let p = format!("{copy}/{f}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "file\n");
        let value = lgetxattr_malloc(&p, "user.testxattr");
        assert_eq!(value.is_ok(), xattr_worked.unwrap());
        if let Ok(value) = value {
            assert_eq!(value, f.as_bytes());
        }
    }
    for (link, to) in symlinks {
        let c = chase(&format!("{copy}/{link}"), None, ChaseFlags::empty()).unwrap();
        assert_eq!(
            c.path,
            std::fs::canonicalize(format!("{original}/{to}"))
                .unwrap()
                .to_str()
                .unwrap()
        );
    }
    let inode = |p: &str| {
        std::fs::symlink_metadata(format!("{copy}/{p}"))
            .map(|m| (m.dev(), m.ino()))
            .unwrap()
    };
    for (link, to) in hardlinks {
        assert_eq!(inode(link), inode(to));
    }
    let mode = std::fs::metadata(format!("{copy}/unixsock"))
        .unwrap()
        .mode();
    assert_eq!(mode & libc::S_IFMT, libc::S_IFSOCK);

    assert_eq!(copy_with(&original, NONE), Err(Errno::EEXIST));
    assert_eq!(
        copy_with("/tmp/inexistent/foo/bar/fsdoi", NONE),
        Err(Errno::ENOENT)
    );
    assert!(!std::fs::exists(format!("{copy}/ignore/file")).unwrap());
    // The directory exists in the copy, but nothing in it.
    assert!(
        std::fs::metadata(format!("{copy}/denycontents"))
            .unwrap()
            .is_dir()
    );
    assert!(!std::fs::exists(format!("{copy}/denycontents/file")).unwrap());
}

#[test]
fn copy_tree_at_symlink() {
    let t = TempDir::new();
    let expect = "hgoehogefoobar";
    symlink(expect, t.p("/from")).unwrap();
    let flags = OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let fd = xopenat(t.fd(), "from", flags).unwrap();
    for (i, (dir, from)) in [
        (t.fd(), "from"),
        (AT_FDCWD, &t.p("/from")),
        (fd.as_fd(), ""),
    ]
    .into_iter()
    .enumerate()
    {
        let to = format!("to_{i}");
        copy_tree_at(dir, from, t.fd(), &to, None, None, NONE).unwrap();
        assert_eq!(readlinkat_malloc(t.fd(), &to).unwrap(), expect);
    }
}

/// The mode of the FIFO must not end up at what a symlink in its place points to. Upstream makes
/// 20000 attempts, and only with slow tests enabled.
#[test]
fn copy_tree_fifo_chmod_symlink_race() {
    let (src, dst) = (TempDir::new(), TempDir::new());
    let set_mode = |p: &str, m| {
        std::fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(m)).unwrap()
    };
    nix::unistd::mkfifo(src.p("/fifo").as_str(), Mode::from_bits_truncate(0o777)).unwrap();
    set_mode(&src.p("/fifo"), 0o777);
    std::fs::write(dst.p("/victim"), "victim\n").unwrap();
    set_mode(&dst.p("/victim"), 0o600);
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = std::fs::remove_file(dst.p("/fifo"));
                let _ = symlink("victim", dst.p("/fifo"));
            }
        });
        let changed = (0..2000).any(|_| {
            let _ = copy_tree_at(
                src.fd(),
                "fifo",
                dst.fd(),
                "fifo",
                None,
                None,
                CopyFlags::REPLACE,
            );
            std::fs::metadata(dst.p("/victim")).unwrap().mode() & 0o777 != 0o600
        });
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(!changed);
    });
}

#[test]
fn copy_bytes_test() {
    let t = TempDir::new();
    let text = "NAME=x\nVERSION=4711\n";
    let file = create(&t.p("/in"));
    nix::unistd::write(&file, text.as_bytes()).unwrap();
    lseek(&file, 0, Whence::SeekSet).unwrap();
    let (r, w) = nix::unistd::pipe2(OFlag::O_CLOEXEC).unwrap();
    assert_eq!(
        copy_bytes(file.as_fd(), w.as_fd(), COPY_ALL, NONE),
        Ok(false)
    );
    let mut buf = [0u8; 1024];
    let n = nix::unistd::read(&r, &mut buf).unwrap();
    assert_eq!(&buf[..n], text.as_bytes());
    // Descriptors that are open the wrong way round.
    for (from, to) in [(&r, &r), (&w, &w), (&w, &file)] {
        assert_eq!(
            copy_bytes(from.as_fd(), to.as_fd(), 1, NONE),
            Err(Errno::EBADF)
        );
    }
}

#[test]
fn copy_bytes_regular_file() {
    let exe = xopenat(AT_FDCWD, "/proc/self/exe", OFlag::O_PATH | OFlag::O_CLOEXEC).unwrap();
    // The limits are smaller and larger than the buffer.
    for max_bytes in [COPY_ALL, 1000, 32000] {
        let t = TempDir::new();
        let (fd2, fd3) = (create(&t.p("/2")), create(&t.p("/3")));
        let truncated = copy_bytes(exe.as_fd(), fd2.as_fd(), max_bytes, NONE).unwrap();
        assert!(!truncated || max_bytes != COPY_ALL);
        assert_eq!(size(&fd2), size(&exe).min(max_bytes));
        if max_bytes != COPY_ALL {
            ftruncate(&fd2, max_bytes as i64 + 1).unwrap();
        }
        // It cannot tell apart whether there is just as much as allowed or more.
        let r = copy_bytes(fd2.as_fd(), fd3.as_fd(), max_bytes, CopyFlags::SEEK0_SOURCE);
        assert_eq!(r, Ok(max_bytes != COPY_ALL));
        assert_eq!(size(&fd3), size(&fd2).min(max_bytes));
    }
}

#[test]
fn copy_atomic() {
    let t = TempDir::new();
    let (from, to) = (t.p("/from"), t.p("/fstab"));
    std::fs::write(&from, "x\n").unwrap();
    copy_file_atomic(&from, &to, 0o644, NONE).unwrap();
    assert_eq!(
        copy_file_atomic(&from, &to, 0o644, NONE),
        Err(Errno::EEXIST)
    );
    std::fs::write(&from, "y\n").unwrap();
    copy_file_atomic(&from, &to, 0o644, CopyFlags::REPLACE).unwrap();
    assert_eq!(read(&t, "fstab"), "y\n");
    let mut names = crate::fs_util::get_files_in_directory(&t.path).unwrap();
    names.sort();
    assert_eq!(names, ["from", "fstab"]);
}

/// copy_file_range() has had trouble with files whose size is unknown.
#[test]
fn copy_proc() {
    let t = TempDir::new();
    copy_file(
        "/proc/version",
        &t.p("/version"),
        OFlag::empty(),
        MODE_INVALID,
        NONE,
    )
    .unwrap();
    let text = std::fs::read_to_string("/proc/version").unwrap();
    assert!(!text.is_empty());
    assert_eq!(read(&t, "version"), text);
}

/// The size of a block, unless the file system does not support holes.
fn block_size(fd: &OwnedFd) -> Option<i64> {
    use nix::fcntl::{FallocateFlags, fallocate};
    let hole = FallocateFlags::FALLOC_FL_PUNCH_HOLE | FallocateFlags::FALLOC_FL_KEEP_SIZE;
    match fallocate(fd, hole, 0, 1) {
        Err(Errno::EOPNOTSUPP | Errno::ENOSYS | Errno::ENOTTY) => {
            eprintln!("skipped, the file system does not support holes");
            None
        }
        r => {
            r.unwrap();
            Some(fstat(fd).unwrap().st_blksize)
        }
    }
}

#[test]
fn copy_holes() {
    let t = TempDir::at(Some("/var/tmp/test-copy-hole-XXXXXX"));
    let (fd, copy) = (create(&t.p("/a")), create(&t.p("/b")));
    let Some(block) = block_size(&fd) else { return };
    // Multiples of the block size, since others may be rounded silently.
    lseek(&fd, block, Whence::SeekCur).unwrap();
    nix::unistd::write(&fd, &vec![1; block as usize]).unwrap();
    ftruncate(&fd, 3 * block).unwrap();
    copy_bytes(
        fd.as_fd(),
        copy.as_fd(),
        COPY_ALL,
        CopyFlags::SEEK0_SOURCE | CopyFlags::HOLES,
    )
    .unwrap();

    assert_eq!(lseek(&copy, 0, Whence::SeekHole), Ok(0));
    assert_eq!(lseek(&copy, 0, Whence::SeekData), Ok(block));
    assert_eq!(lseek(&copy, block, Whence::SeekHole), Ok(2 * block));
    assert_eq!(lseek(&copy, 2 * block, Whence::SeekData), Err(Errno::ENXIO));
    assert_eq!(size(&copy), 3 * block as u64);
}

#[test]
fn copy_holes_with_gaps() {
    let t = TempDir::new();
    let (fd, copy) = (create(&t.p("/src")), create(&t.p("/dst")));
    let Some(block) = block_size(&fd) else { return };
    let data = vec![1; block as usize];
    // A hole, two blocks of data, two of hole, one of data.
    for offset in [1, 2, 5] {
        assert_eq!(
            nix::sys::uio::pwrite(&fd, &data, offset * block),
            Ok(data.len())
        );
    }
    nix::unistd::fsync(&fd).unwrap();
    let block = block as u64;
    let seek0 = CopyFlags::SEEK0_SOURCE | CopyFlags::SEEK0_TARGET;
    // Up to the start of the second hole, into it, its end, and everything.
    for (max_bytes, expected) in [(3, 3), (4, 4), (5, 5), (u64::MAX, 6)] {
        ftruncate(&copy, 0).unwrap();
        copy_bytes(
            fd.as_fd(),
            copy.as_fd(),
            max_bytes.saturating_mul(block),
            seek0 | CopyFlags::HOLES,
        )
        .unwrap();
        assert_eq!(size(&copy), expected * block);
    }
    assert_eq!(
        std::fs::read(t.p("/src")).unwrap(),
        std::fs::read(t.p("/dst")).unwrap()
    );
}

#[test]
fn copy_lock() {
    let t = TempDir::new();
    let tfd = t.fd();
    std::fs::create_dir(t.p("/abc")).unwrap();
    std::fs::write(t.p("/abc/def"), "abc\n").unwrap();
    let busy = |name| {
        let r = xopenat_lock(
            tfd,
            name,
            OFlag::empty(),
            LockType::Bsd,
            libc::LOCK_EX | libc::LOCK_NB,
        );
        assert_eq!(r.map(drop), Err(Errno::EAGAIN));
    };
    let lock = CopyFlags::LOCK_BSD;
    let fd = copy_directory_at(tfd, "abc", tfd, "qed", None, None, lock).unwrap();
    assert!(fd.is_some());
    assert_eq!(read(&t, "qed/def"), "abc\n");
    busy("qed");
    let fd = copy_file_at(tfd, "abc/def", tfd, "poi", OFlag::empty(), 0o644, lock).unwrap();
    assert!(fd.is_some());
    assert_eq!(read(&t, "poi"), "abc\n");
    busy("poi");
}

#[test]
fn copy_verify_linked() {
    let t = TempDir::new();
    std::fs::write(t.p("/hoge"), "bar bar\n").unwrap();
    let open = || {
        xopenat(
            t.fd(),
            "hoge",
            OFlag::O_RDONLY | OFlag::O_NOCTTY | OFlag::O_CLOEXEC,
        )
        .unwrap()
    };
    let (fd1, fd2) = (open(), open());
    std::fs::remove_file(t.p("/hoge")).unwrap();
    copy_file_at(fd1.as_fd(), "", t.fd(), "to_1", OFlag::empty(), 0o644, NONE).unwrap();
    assert_eq!(read(&t, "to_1"), "bar bar\n");
    let r = copy_file_at(
        fd2.as_fd(),
        "",
        t.fd(),
        "to_2",
        OFlag::O_EXCL,
        0o644,
        CopyFlags::VERIFY_LINKED,
    );
    assert_eq!(r.map(drop), Err(Errno::EIDRM));
    assert!(std::fs::symlink_metadata(t.p("/to_2")).is_err());
}

fn enable_verity(t: &TempDir, name: &str, algorithm: u32, salt: &[u8]) -> bool {
    /// `struct fsverity_enable_arg`
    #[repr(C)]
    struct Arg {
        version: u32,
        hash_algorithm: u32,
        block_size: u32,
        salt_size: u32,
        salt_ptr: u64,
        sig_size: u32,
        reserved1: u32,
        sig_ptr: u64,
        reserved2: [u64; 11],
    }
    let fd = xopenat(t.fd(), name, OFlag::O_RDONLY | OFlag::O_CLOEXEC).unwrap();
    let arg = Arg {
        version: 1,
        hash_algorithm: algorithm,
        block_size: 4096,
        salt_size: salt.len() as u32,
        salt_ptr: salt.as_ptr() as u64,
        sig_size: 0,
        reserved1: 0,
        sig_ptr: 0,
        reserved2: [0; 11],
    };
    // SAFETY: the structure the FS_IOC_ENABLE_VERITY expects, whose pointers are valid.
    match Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), 0x4080_6685, &raw const arg) }) {
        Ok(_) => true,
        Err(e) => {
            assert!(matches!(e, Errno::EOPNOTSUPP | Errno::ENOTTY), "{e}");
            false
        }
    }
}

/// Algorithm and digest, if there are any.
fn measure_verity(t: &TempDir, name: &str) -> Option<(u16, Vec<u8>)> {
    let fd = xopenat(t.fd(), name, OFlag::O_RDONLY | OFlag::O_CLOEXEC).unwrap();
    // struct fsverity_digest: algorithm, size, digest
    let mut digest = [0u16; 2 + 32];
    digest[1] = 64;
    // SAFETY: the buffer is as large as FS_IOC_MEASURE_VERITY is told.
    match Errno::result(unsafe { libc::ioctl(fd.as_raw_fd(), 0xc004_6686, digest.as_mut_ptr()) }) {
        Ok(_) => {
            let bytes: Vec<u8> = digest[2..]
                .iter()
                .flat_map(|w| w.to_ne_bytes())
                .take(digest[1].into())
                .collect();
            Some((digest[0], bytes))
        }
        Err(e) => {
            assert!(
                matches!(e, Errno::ENODATA | Errno::EOPNOTSUPP | Errno::ENOTTY),
                "{e}"
            );
            None
        }
    }
}

#[test]
fn copy_with_verity() {
    // Enabling it is ETXTBSY while a child that another test forks has the file open for writing.
    if !alone(module_path!(), "copy_with_verity") {
        return;
    }
    const SHA256: u32 = 1;
    const SHA512: u32 = 2;
    let files = ["disabled", "simple", "bigsha", "salty"];
    let fill = |t: &TempDir| {
        files
            .iter()
            .for_each(|f| std::fs::write(t.p(&format!("/{f}")), "src file\n").unwrap())
    };
    // More likely to be supported there than on a tmpfs.
    let src = TempDir::at(Some("/var/tmp/test-copy_file-src.XXXXXX"));
    let dst = TempDir::at(Some("/var/tmp/test-copy_file-dst.XXXXXX"));
    fill(&src);
    if !enable_verity(&src, "simple", SHA256, b"") {
        eprintln!("skipped, /var/tmp does not support fs-verity");
        return;
    }
    assert!(enable_verity(&src, "bigsha", SHA512, b""));
    assert!(enable_verity(&src, "salty", SHA512, b"edamame\0"));

    let merge = CopyFlags::REPLACE | CopyFlags::MERGE;
    let copy =
        |a: &TempDir, b: &TempDir, flags| copy_tree_at(a.fd(), ".", b.fd(), ".", None, None, flags);
    copy(&src, &dst, merge).unwrap();
    for f in files {
        assert_eq!(measure_verity(&dst, f), None);
    }
    let verity = merge | CopyFlags::PRESERVE_FS_VERITY;
    match copy(&src, &dst, verity) {
        Err(Errno::ESOCKTNOSUPPORT) => {
            eprintln!("skipped, fs-verity is supported, but its metadata cannot be read");
            return;
        }
        r => r.unwrap(),
    }
    for f in files {
        assert_eq!(measure_verity(&dst, f), measure_verity(&src, f));
        assert_eq!(measure_verity(&dst, f).is_some(), f != "disabled");
    }
}

/// At the source, the target, and both.
#[test]
fn copy_with_verity_where_it_is_not_supported() {
    in_mount_namespace(|| {
        let (verity, memory) = (
            TempDir::at(Some("/var/tmp/test-copy_file-src.XXXXXX")),
            TempDir::new(),
        );
        for name in ["/from", "/to"] {
            std::fs::create_dir(verity.p(name)).unwrap();
        }
        std::fs::write(verity.p("/from/simple"), "src file\n").unwrap();
        if !enable_verity(&verity, "from/simple", 1, b"") {
            eprintln!("skipped, /var/tmp does not support fs-verity");
            return;
        }
        let flags = nix::mount::MsFlags::empty();
        nix::mount::mount(
            Some("tmpfs"),
            memory.path.as_str(),
            Some("tmpfs"),
            flags,
            None::<&str>,
        )
        .unwrap();
        for name in ["/from", "/to", "/to2"] {
            std::fs::create_dir(memory.p(name)).unwrap();
        }
        std::fs::write(memory.p("/from/simple"), "src file\n").unwrap();
        let flags = CopyFlags::REPLACE | CopyFlags::MERGE | CopyFlags::PRESERVE_FS_VERITY;
        for (from, to) in [
            (memory.p("/from"), verity.p("/to")),
            (verity.p("/from"), memory.p("/to")),
            (memory.p("/from"), memory.p("/to2")),
        ] {
            assert_eq!(
                copy_tree(&from, &to, None, None, flags),
                Err(Errno::ESOCKTNOSUPPORT),
                "{from} {to}"
            );
        }
        nix::mount::umount(memory.path.as_str()).unwrap();
    });
}

#[test]
fn copy_times_clamp() {
    let ts = |tv_sec, tv_nsec| libc::timespec { tv_sec, tv_nsec };
    let (before, epoch, after) = (1_600_000_000, 1_700_000_000, 1_750_000_000);
    let clamp = epoch as u64 * crate::time::USEC_PER_SEC;
    let t = TempDir::new();
    let (from, to) = (create(&t.p("/in")), create(&t.p("/out")));
    for (source, clamp, expected) in [
        (
            [(before, 0), (before, 0)],
            clamp,
            [(before, 0), (before, 0)],
        ),
        ([(after, 0), (after, 0)], clamp, [(epoch, 0), (epoch, 0)]),
        // Compared in microseconds, so this is not later.
        ([(epoch, 1), (epoch, 1)], clamp, [(epoch, 1), (epoch, 1)]),
        ([(after, 0), (before, 0)], clamp, [(epoch, 0), (before, 0)]),
        ([(before, 0), (after, 0)], clamp, [(before, 0), (epoch, 0)]),
        ([(-1, 0), (-1, 0)], clamp, [(-1, 0), (-1, 0)]),
        (
            [(after, 0), (after, 0)],
            USEC_INFINITY,
            [(after, 0), (after, 0)],
        ),
    ] {
        crate::fs_util::futimens_opath(from.as_fd(), Some(&source.map(|(s, n)| ts(s, n)))).unwrap();
        copy_times_full(from.as_fd(), to.as_fd(), NONE, clamp).unwrap();
        let st = fstat(&to).unwrap();
        assert_eq!(
            [
                (st.st_atime, st.st_atime_nsec),
                (st.st_mtime, st.st_mtime_nsec)
            ],
            expected
        );
    }
}
