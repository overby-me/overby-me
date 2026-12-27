//! What a reader makes of the archives is compared with C's in the tests of systemd-dissect and systemd-import.

use std::io::{Read, Seek};
use std::os::fd::AsFd;
use std::os::unix::fs::symlink;

use super::*;

/// Name, type and size of the entries, without those that only carry attributes of the next.
fn entries(tar: &[u8]) -> Vec<(String, char, usize)> {
    let mut l = Vec::new();
    let mut at = 0;
    while tar[at] != 0 {
        let h = &tar[at..at + 512];
        let text = |r: std::ops::Range<usize>| {
            let s = h[r].split(|b| *b == 0).next().unwrap_or_default();
            String::from_utf8_lossy(s).trim().to_owned()
        };
        let size = usize::from_str_radix(&text(124..136), 8).unwrap();
        let kind = char::from(h[156]);
        assert!(h[257..].starts_with(b"ustar"));
        if kind != 'x' {
            l.push((text(0..100), kind, size));
        }
        at += 512 + size.next_multiple_of(512);
    }
    l
}

#[test]
fn tree_with_links() {
    if dlopen_libarchive(LOG_DEBUG).is_err() {
        eprintln!("There is no libarchive, nothing tested.");
        return;
    }
    let (dir_fd, dir) = mkdtemp_open(None, OFlag::empty()).unwrap();
    let path = |name: &str| format!("{dir}/{name}");
    std::fs::create_dir(path("sub")).unwrap();
    std::fs::write(path("file"), "hello").unwrap();
    std::fs::hard_link(path("file"), path("sub/hard")).unwrap();
    symlink("file", path("link")).unwrap();

    let out = sd_basic::tmpfile_util::open_tmpfile_unlinkable(None, OFlag::O_RDWR).unwrap();
    tar_c(dir_fd.as_fd(), out.as_fd(), None, None, TarFlags::empty()).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();

    let mut f = File::from(out);
    f.rewind().unwrap();
    let mut tar = Vec::new();
    f.read_to_end(&mut tar).unwrap();
    let expected = [
        ("./", '5', 0),
        ("./file", '0', 5),
        ("./link", '2', 0),
        ("./sub/", '5', 0),
        ("./sub/hard", '1', 0),
    ];
    assert_eq!(
        entries(&tar),
        expected.map(|(name, kind, size)| (name.to_owned(), kind, size))
    );
}

#[test]
fn users_above_64k_are_nobody() {
    let squash = TarFlags::SQUASH_UIDS_ABOVE_64K;
    assert_eq!(maybe_squash_id(65535, squash), 65535);
    assert_eq!(maybe_squash_id(65536, squash), UID_NOBODY);
    assert_eq!(maybe_squash_id(65536, TarFlags::empty()), 65536);
    assert_eq!(maybe_squash_id(UID_INVALID, squash), UID_INVALID);
}

fn tmpfile() -> OwnedFd {
    sd_basic::tmpfile_util::open_tmpfile_unlinkable(None, OFlag::O_RDWR).unwrap()
}

/// Removes the directory at the end, also after a failure.
struct TempDir(OwnedFd, String);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

impl TempDir {
    fn new() -> Self {
        let (fd, path) = mkdtemp_open(None, OFlag::empty()).unwrap();
        Self(fd, path)
    }

    fn path(&self, name: &str) -> String {
        format!("{}/{name}", self.1)
    }
}

#[test]
fn there_and_back() {
    if dlopen_libarchive(LOG_DEBUG).is_err() {
        eprintln!("There is no libarchive, skipping.");
        return;
    }
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let from = TempDir::new();
    std::fs::create_dir_all(from.path("a/b")).unwrap();
    std::fs::write(from.path("a/file"), "hello").unwrap();
    std::fs::hard_link(from.path("a/file"), from.path("a/b/hard")).unwrap();
    symlink("../nowhere", from.path("a/link")).unwrap();
    nix::unistd::mkfifo(from.path("fifo").as_str(), Mode::from_bits_truncate(0o600)).unwrap();
    let sparse = File::create(from.path("sparse")).unwrap();
    sparse.set_len(1 << 20).unwrap();
    std::os::unix::fs::FileExt::write_at(&sparse, b"x", 1 << 19).unwrap();
    let read_only = std::fs::Permissions::from_mode(0o555);
    std::fs::set_permissions(from.path("a/b"), read_only).unwrap();
    let then = [
        TIMESPEC_OMIT,
        libc::timespec {
            tv_sec: 1000,
            tv_nsec: 5,
        },
    ];
    let a = File::open(from.path("a")).unwrap();
    futimens_opath(a.as_fd(), Some(&then)).unwrap();
    let xattrs = xsetxattr(a.as_fd(), "", libc::AT_EMPTY_PATH, "user.test", "value").is_ok();

    let tar = tmpfile();
    tar_c(from.0.as_fd(), tar.as_fd(), None, None, TarFlags::empty()).unwrap();
    lseek(&tar, 0, Whence::SeekSet).unwrap();
    let to = TempDir::new();
    tar_x(tar.as_fd(), to.0.as_fd(), TarFlags::empty()).unwrap();

    assert_eq!(std::fs::read(to.path("a/file")).unwrap(), b"hello");
    let stat = |name: &str| std::fs::symlink_metadata(to.path(name)).unwrap();
    assert_eq!(stat("a/file").ino(), stat("a/b/hard").ino());
    assert_eq!(stat("a/b").mode(), libc::S_IFDIR | 0o555);
    assert_eq!((stat("a").mtime(), stat("a").mtime_nsec()), (1000, 5));
    assert!(
        !std::fs::exists(to.path("fifo")).unwrap(),
        "tar_c() leaves them out"
    );
    assert_eq!(stat("sparse").len(), 1 << 20);
    assert!(stat("sparse").blocks() < 2048, "the holes are gone");
    let link = std::fs::read_link(to.path("a/link")).unwrap();
    assert_eq!(link.to_str(), Some("../nowhere"));
    if xattrs {
        let a = File::open(to.path("a")).unwrap();
        assert_eq!(fgetxattr_malloc(a.as_fd(), "user.test").unwrap(), b"value");
    }
}

/// An archive made of names, types and contents, or the targets of links.
fn archive(entries: &[(&str, char, &str)]) -> OwnedFd {
    let lib = dlopen_libarchive(LOG_DEBUG).unwrap();
    let fd = tmpfile();
    let w = ArchiveWriter::new(lib).unwrap();
    w.set_format(None).unwrap();
    w.open_fd(fd.as_fd()).unwrap();
    for (name, kind, data) in entries {
        let e = ArchiveEntry::new(lib).unwrap();
        e.set_pathname(name).unwrap();
        e.set_perm(0o755);
        e.set_uid(nix::unistd::getuid().as_raw());
        e.set_gid(nix::unistd::getgid().as_raw());
        match kind {
            'd' => e.set_filetype(libc::S_IFDIR),
            'p' => e.set_filetype(libc::S_IFIFO),
            'h' => e.set_hardlink(data).unwrap(),
            _ => {
                e.set_filetype(libc::S_IFREG);
                e.set_size(data.len() as u64);
            }
        }
        w.write_header(&e).unwrap();
        if *kind == 'f' && !data.is_empty() {
            w.write_data(data.as_bytes()).unwrap();
        }
    }
    w.close().unwrap();
    drop(w);
    lseek(&fd, 0, Whence::SeekSet).unwrap();
    fd
}

#[test]
fn hostile_archives() {
    if dlopen_libarchive(LOG_DEBUG).is_err() {
        eprintln!("There is no libarchive, skipping.");
        return;
    }
    let extract = |entries: &[(&str, char, &str)], flags| {
        let to = TempDir::new();
        let r = tar_x(archive(entries).as_fd(), to.0.as_fd(), flags);
        (r, to)
    };
    let none = TarFlags::empty();
    let bad = Err(Errno::EBADMSG);
    assert_eq!(extract(&[("../x", 'f', "")], none).0, bad);
    assert_eq!(extract(&[("x", 'h', "../../etc/passwd")], none).0, bad);
    let missing = Err(Errno::ENOENT);
    assert_eq!(extract(&[("x", 'h', "y")], none).0, missing);
    let dir = Err(Errno::EBADF);
    assert_eq!(extract(&[("d/", 'd', ""), ("x", 'h', "d")], none).0, dir);
    let deep = "d/".repeat(130);
    assert_eq!(extract(&[(&deep, 'd', "")], none).0, Err(Errno::E2BIG));

    // Directories nobody mentions, a file that comes twice, and one that replaces a directory's place in the stack.
    let (r, to) = extract(
        &[("a/b/c", 'f', "1"), ("a/b/c", 'f', "22"), ("a/d", 'f', "3")],
        none,
    );
    assert_eq!(r, Ok(()));
    assert_eq!(std::fs::read(to.path("a/b/c")).unwrap(), b"22");
    assert_eq!(std::fs::read(to.path("a/d")).unwrap(), b"3");

    let entries = [("d/.wh.gone", 'f', ""), ("e/.wh..wh..opq", 'f', "")];
    let (r, to) = extract(&entries, none);
    assert_eq!(r, Ok(()));
    assert!(std::fs::exists(to.path("d/.wh.gone")).unwrap());
    let (r, to) = extract(&entries, TarFlags::OCI_WHITEOUTS);
    if r.is_err_and(errno_is_not_supported) {
        eprintln!("No extended attributes here, skipping.");
        return;
    }
    assert_eq!(r, Ok(()));
    let xattr = |path: &str, name: &str| {
        let f = File::open(to.path(path)).unwrap();
        fgetxattr_malloc(f.as_fd(), name).unwrap()
    };
    assert_eq!(xattr("d/gone", "user.overlay.whiteout"), b"y");
    assert_eq!(xattr("d", "user.overlay.opaque"), b"x");
    assert_eq!(xattr("e", "user.overlay.opaque"), b"y");
    assert!(!std::fs::exists(to.path("e/.wh..wh..opq")).unwrap());
}
