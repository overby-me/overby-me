use super::*;
use crate::dirent_util::read_entries;
use crate::fs_util::open_mkdir_at;
use crate::mkdir::mkdir_p;
use crate::path_util::{path_equal, safe_getcwd};
use crate::rm_rf::{RemoveFlags, rm_rf};
use crate::stat_util::{fd_inode_same, fd_verify_directory, inode_same_at, stat_verify_directory};
use crate::tmpfile_util::{mkdtemp_malloc, mkdtemp_open};
use nix::sched::{CloneFlags, unshare};
use nix::sys::stat::{lstat, mkdirat};
use nix::unistd::symlinkat;
use std::os::unix::fs::symlink;

use ChaseFlags as F;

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

/// Resolves, and checks the path as well as whether it exists.
fn check(path: &str, root: Option<&str>, flags: ChaseFlags, expected: &str, exists: bool) {
    let c = chase(path, root, flags).unwrap_or_else(|e| panic!("{path} below {root:?}: {e}"));
    assert!(
        path_equal(&c.path, expected),
        "{path} below {root:?} is {}, not {expected}",
        c.path
    );
    assert_eq!(c.exists, exists, "{path} below {root:?}");
}

fn fails(path: &str, root: Option<&str>, flags: ChaseFlags, e: Errno) {
    assert_eq!(
        chase(path, root, flags).map(|c| c.path),
        Err(e),
        "{path} below {root:?}"
    );
    assert_eq!(
        chase_fd(path, root, flags).map(drop),
        Err(e),
        "{path} below {root:?}, only the descriptor"
    );
}

fn check_filename(path: &str, root: Option<&str>, expected: &str) {
    assert_eq!(
        chase(path, root, F::EXTRACT_FILENAME).unwrap().path,
        expected
    );
    let resolved = chase(path, root, F::empty()).unwrap().path;
    assert_eq!(chase_extract_filename(&resolved, root).unwrap(), expected);
}

const NONE: ChaseFlags = ChaseFlags::empty();

fn exists_at(fd: impl AsFd, name: &str) -> bool {
    faccessat(fd, name, AccessFlags::F_OK, AtFlags::AT_SYMLINK_NOFOLLOW).is_ok()
}

#[test]
fn chase_paths() {
    let t = TempDir::new();
    let temp = Some(t.0.as_str());
    mkdir_p(&t.p("/top"), 0o700).unwrap();
    symlink(".", t.p("/top/dot")).unwrap();
    symlink("..", t.p("/top/dotdot")).unwrap();
    symlink("../a", t.p("/top/dotdota")).unwrap();
    symlink("b", t.p("/a")).unwrap();
    symlink("/usr", t.p("/b")).unwrap();
    symlink("top/dot/dotdota", t.p("/start")).unwrap();

    // Paths that use symlinks underneath the "root"
    let start = t.p("/start");
    let slash = t.p("/start/");
    check(&start, None, NONE, "/usr", true);
    check(&start, Some("/.//../../../"), NONE, "/usr", true);
    check(&slash, None, NONE, "/usr/", true);
    fails(&start, temp, NONE, Errno::ENOENT);
    let usr = t.p("/usr");
    check(&start, temp, F::NONEXISTENT, &usr, false);
    check(&slash, temp, F::NONEXISTENT, &usr, false);
    mkdir_p(&usr, 0o700).unwrap();
    check(&start, temp, NONE, &usr, true);
    check(&slash, temp, NONE, &usr, true);
    symlink("/", t.p("/slash")).unwrap();
    check(&t.p("/slash"), None, NONE, "/", true);
    check(&t.p("/slash"), temp, NONE, &t.0, true);

    for root in [None, temp] {
        check_filename(&start, root, "usr");
        check_filename(&slash, root, "usr");
        check_filename(&t.p("/slash"), root, ".");
    }

    // Paths that would "escape" outside of the "root"
    symlink("../../..", t.p("/6dots")).unwrap();
    check(&t.p("/6dots"), temp, NONE, &t.0, true);
    symlink("../../../usr", t.p("/6dotsusr")).unwrap();
    check(&t.p("/6dotsusr"), temp, NONE, &usr, true);
    symlink("../../../../usr", t.p("/top/8dotsusr")).unwrap();
    check(&t.p("/top/8dotsusr"), temp, NONE, &usr, true);

    // Paths that contain repeated slashes, which are guaranteed to be dropped
    symlink("///usr///", t.p("/slashslash")).unwrap();
    assert_eq!(chase(&t.p("/slashslash"), None, NONE).unwrap().path, "/usr");
    check(&t.p("/slashslash"), temp, NONE, &usr, true);

    // Paths using .
    check("/etc/./.././", None, NONE, "/", true);
    check("/etc/./.././", Some("/etc"), NONE, "/etc", true);
    let missing = "/../.././//../../test-chase.fsldajfl";
    for (root, flags) in [(None, NONE), (Some("/"), F::PREFIX_ROOT)] {
        assert_eq!(
            chase("/../.././//../../etc", root, flags).unwrap().path,
            "/etc"
        );
        let c = chase(missing, root, flags | F::NONEXISTENT).unwrap();
        assert_eq!(
            (c.path.as_str(), c.exists, c.fd.is_none()),
            ("/test-chase.fsldajfl", false, true)
        );
    }
    let c = chase("/.path/with/dot", temp, F::PREFIX_ROOT | F::NONEXISTENT).unwrap();
    assert_eq!(c.path, t.p("/.path/with/dot"));
    let r = chase("/etc/machine-id/foo", None, NONE).map(drop);
    assert!(matches!(r, Err(Errno::ENOTDIR | Errno::ENOENT)), "{r:?}");

    // Path that loops back to self
    symlink("recursive-symlink", t.p("/recursive-symlink")).unwrap();
    fails(&t.p("/recursive-symlink"), None, NONE, Errno::ELOOP);

    // Paths which do not exist
    for p in ["/idontexist", "/idontexist/meneither"] {
        fails(&t.p(p), None, NONE, Errno::ENOENT);
        check(&t.p(p), None, F::NONEXISTENT, &t.p(p), false);
    }
    fails(&t.p("/idontexist/.."), None, NONE, Errno::ENOENT);
    fails(&t.p("/idontexist/.."), None, F::NONEXISTENT, Errno::ENOENT);
    symlink(t.p("/top"), t.p("/target")).unwrap();
    fails(&t.p("/target/idontexist"), None, NONE, Errno::ENOENT);

    let link = t.p("/unlink-test");
    symlink("/usr/../etc/./machine-id", &link).unwrap();
    lstat(link.as_str()).unwrap();
    assert!(path_equal(
        &chase_and_unlink(&link, None, NONE, UnlinkatFlags::NoRemoveDir).unwrap(),
        &link
    ));
    assert_eq!(lstat(link.as_str()).map(drop), Err(Errno::ENOENT));

    // Test NOFOLLOW, also for s1 -> s2 -> nonexistent
    symlink(t.p("/target"), t.p("/symlink")).unwrap();
    symlink("s2", t.p("/s1")).unwrap();
    symlink("nonexistent", t.p("/s2")).unwrap();
    for q in ["/symlink", "/s1"] {
        let c = chase(&t.p(q), None, F::NOFOLLOW).unwrap();
        assert!(path_equal(&c.path, &t.p(q)));
        assert_eq!(
            fstat(c.fd.unwrap()).unwrap().st_mode & libc::S_IFMT,
            libc::S_IFLNK
        );
    }

    // Test STEP
    let mut p = t.p("/start");
    for expected in ["/top/dot/dotdota", "/top/dotdota", "/top/../a", "/a", "/b"].map(|e| t.p(e)) {
        let c = chase(&p, None, F::STEP).unwrap();
        assert_eq!((&c.path, c.exists), (&expected, false));
        p = expected;
    }
    let c = chase(&p, None, F::STEP).unwrap();
    assert_eq!((c.path.as_str(), c.exists), ("/usr", false));
    let c = chase("/usr", None, F::STEP).unwrap();
    assert_eq!((c.path.as_str(), c.exists), ("/usr", true));

    // Make sure that symlinks in the "root" path are not resolved, but those below are
    let p = format!("/etc/..{}", t.p("/self"));
    symlink(".", &p).unwrap();
    let c = chase(&format!("{p}/top/dot/dotdota"), Some(&p), NONE).unwrap();
    assert!(
        path_equal(path_startswith(&c.path, &p).unwrap(), "usr"),
        "{}",
        c.path
    );

    for p in ["top/dot", "top/dotdot", "top/dot/dot"] {
        for extra in [NONE, F::WARN] {
            fails(
                p,
                temp,
                F::PREFIX_ROOT | F::PROHIBIT_SYMLINKS | extra,
                Errno::ELOOP,
            );
        }
    }
    assert_eq!(
        chase("/usr", Some("/etc"), NONE).map(drop),
        Err(Errno::ECHRNG)
    );
    assert_eq!(chase("", None, NONE).map(drop), Err(Errno::EINVAL));
}

#[test]
fn chase_relative_to_the_working_directory() {
    // Only this thread changes its directory.
    unshare(CloneFlags::CLONE_FS).unwrap();
    let t = TempDir::new();
    nix::unistd::chdir(t.0.as_str()).unwrap();
    for root in [None, Some(t.0.as_str())] {
        check(
            "this/is/a/relative/path",
            root,
            F::NONEXISTENT,
            &t.p("/this/is/a/relative/path"),
            false,
        );
    }

    symlink("/usr", t.p("/abc")).unwrap();
    let c = chaseat(XAT_FDROOT, AT_FDCWD, "abc", NONE).unwrap();
    assert_eq!(c.path, "/usr");
    let only_fd = chaseat_fd(XAT_FDROOT, AT_FDCWD, "abc", NONE).unwrap();
    for fd in [c.fd.unwrap(), only_fd] {
        assert!(inode_same_at(fd.as_fd(), "", AT_FDCWD, "/usr", libc::AT_EMPTY_PATH).unwrap());
    }
    std::fs::write(t.p("/cwd_test"), "").unwrap();
    let fd = chaseat(XAT_FDROOT, AT_FDCWD, "cwd_test", NONE)
        .unwrap()
        .fd
        .unwrap();
    assert!(
        inode_same_at(
            fd.as_fd(),
            "",
            AT_FDCWD,
            &t.p("/cwd_test"),
            libc::AT_EMPTY_PATH
        )
        .unwrap()
    );
}

/// Upstream's tests of `CHASE_SAFE`, which need several users.
#[test]
fn chase_safe() {
    if !nix::unistd::geteuid().is_root() {
        return;
    }
    let t = TempDir::new();
    let nobody = |p: &str| std::os::unix::fs::chown(p, Some(65534), Some(65534)).unwrap();
    mkdir_p(&t.p("/user"), 0o755).unwrap();
    nobody(&t.p("/user"));
    mkdir_p(&t.p("/user/root"), 0o755).unwrap();
    let link = t.p("/user/root/link");
    symlink("/", &link).unwrap();
    // Fail when user-owned directories contain root-owned subdirectories, unless these are above
    // the "root".
    fails(&link, Some(&t.0), F::SAFE, Errno::ENOLINK);
    chase(&link, Some(&t.p("/user/root")), F::SAFE).unwrap();

    let (p, q) = (t.p("/priv1"), t.p("/priv1/priv2"));
    mkdir_p(&q, 0o755).unwrap();
    chase(&q, None, F::SAFE).unwrap();
    nobody(&q);
    chase(&q, None, F::SAFE).unwrap();
    nobody(&p);
    chase(&q, None, F::SAFE).unwrap();
    std::os::unix::fs::chown(&q, Some(0), Some(0)).unwrap();
    fails(&q, None, F::SAFE, Errno::ENOLINK);
}

#[test]
fn chase_and_open_combinations() {
    let t = TempDir::new();
    mkdir_p(&t.p("/usr/lib"), 0o755).unwrap();
    mkdir_p(&t.p("/etc"), 0o755).unwrap();
    std::fs::write(t.p("/usr/lib/os-release"), "ID=x\n").unwrap();
    symlink("../usr/lib/os-release", t.p("/etc/os-release")).unwrap();
    symlink("/", t.p("/to_root")).unwrap();
    let dir = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let (lib, link) = (t.p("/usr/lib"), t.p("/etc/os-release"));
    let open = |p: &str, flags, oflags| chase_and_open_full(p, None, flags, oflags).unwrap();

    let (path, fd) = open(&lib, NONE, dir);
    fd_verify_directory(fd.as_fd()).unwrap();
    assert_eq!(path, lib);

    // PARENT opens the parent, but the path is that of the target.
    let (path, fd) = open(&lib, F::PARENT, dir);
    assert!(exists_at(&fd, "lib"));
    assert_eq!(path, lib);
    let create = OFlag::O_RDONLY | OFlag::O_CREAT | OFlag::O_CLOEXEC;
    assert_eq!(
        chase_and_open(&lib, None, F::PARENT, create).map(drop),
        Err(Errno::EISDIR)
    );

    let (path, fd) = open(&lib, F::PARENT | F::EXTRACT_FILENAME, dir);
    assert!(exists_at(&fd, "lib"));
    assert_eq!(path, "lib");

    // EXTRACT_FILENAME alone opens the target itself.
    let (path, fd) = open(&lib, F::EXTRACT_FILENAME, dir);
    assert!(exists_at(&fd, "os-release"));
    assert_eq!(path, "lib");
    let (path, fd) = open(&link, F::EXTRACT_FILENAME, OFlag::O_PATH | OFlag::O_CLOEXEC);
    fd_verify_regular(fd.as_fd()).unwrap();
    assert_eq!(path, "os-release");

    // Through a symlink the parent is that of the target, unless it is not to be followed.
    let (path, fd) = open(&link, F::PARENT, dir);
    assert!(inode_same_at(fd.as_fd(), "", AT_FDCWD, &lib, libc::AT_EMPTY_PATH).unwrap());
    assert_eq!(path, t.p("/usr/lib/os-release"));
    let (path, fd) = open(&link, F::PARENT | F::NOFOLLOW, dir);
    assert!(inode_same_at(fd.as_fd(), "", AT_FDCWD, &t.p("/etc"), libc::AT_EMPTY_PATH).unwrap());
    assert_eq!(path, link);
    assert_eq!(
        open(&link, F::PARENT | F::NOFOLLOW | F::EXTRACT_FILENAME, dir).0,
        "os-release"
    );

    // If the target is the root itself the name is ".", not that of the root.
    let (path, fd) = chase_and_open_full(&t.p("/to_root"), Some(&t.0), NONE, dir).unwrap();
    fd_verify_directory(fd.as_fd()).unwrap();
    assert!(path_equal(&path, &t.0));
}

#[test]
fn chaseat_starting_points() {
    let (tfd, t) = TempDir::open();
    let tfd = tfd.as_fd();
    symlinkat("/usr", tfd, "abc").unwrap();
    let p = t.p("/abc");
    let is_usr =
        |fd: OwnedFd| inode_same_at(fd.as_fd(), "", AT_FDCWD, "/usr", libc::AT_EMPTY_PATH).unwrap();
    let path = |root, dir, p: &str, flags| chaseat(root, dir, p, flags).map(|c| c.path);
    let ok = |s: &str| Ok(s.to_owned());

    // Relative to the root the result is absolute, whichever way that is expressed.
    let root = open(
        "/",
        OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_PATH,
        Mode::empty(),
    )
    .unwrap();
    assert_eq!(path(XAT_FDROOT, AT_FDCWD, &p, NONE), ok("/usr"));
    for (root_fd, dir_fd) in [
        (XAT_FDROOT, root.as_fd()),
        (root.as_fd(), root.as_fd()),
        (XAT_FDROOT, XAT_FDROOT),
    ] {
        for p in [p.as_str(), "usr"] {
            let c = chaseat(root_fd, dir_fd, p, NONE).unwrap();
            assert_eq!(c.path, "/usr");
            assert!(is_usr(c.fd.unwrap()));
            assert!(is_usr(chaseat_fd(root_fd, dir_fd, p, NONE).unwrap()));
        }
    }

    // Else it is relative, unless it is outside of the directory.
    assert_eq!(path(XAT_FDROOT, tfd, "abc", NONE), ok("/usr"));
    for p in ["abc", "/abc"] {
        assert_eq!(chaseat_fd(tfd, tfd, p, NONE).map(drop), Err(Errno::ENOENT));
        assert_eq!(path(tfd, tfd, p, NONE), Err(Errno::ENOENT));
        assert_eq!(path(tfd, tfd, p, F::NONEXISTENT), ok("usr"));
    }
    std::fs::write(t.p("/def"), "").unwrap();
    symlinkat("/def", tfd, "qed").unwrap();
    assert_eq!(path(tfd, tfd, "qed", NONE), ok("def"));
    assert_eq!(path(tfd, tfd, "/qed", NONE), ok("def"));
    // An absolute path belongs to the root of the host then.
    assert_eq!(path(XAT_FDROOT, tfd, "/qed", NONE), Err(Errno::ENOENT));

    // PARENT is about the target of a symlink, unless that is not to be followed.
    let fd = open_mkdir_at(tfd, "chase", OFlag::O_CLOEXEC, 0o755).unwrap();
    symlinkat("/def", &fd, "parent").unwrap();
    for (p, flags, expected, sibling) in [
        ("chase/parent", F::PARENT, "def", "def"),
        (
            "chase/parent",
            F::PARENT | F::NOFOLLOW,
            "chase/parent",
            "parent",
        ),
        ("chase", F::PARENT, "chase", "chase"),
        (
            "chase/parent",
            F::PARENT | F::NOFOLLOW | F::EXTRACT_FILENAME,
            "parent",
            "parent",
        ),
        ("chase", F::PARENT | F::EXTRACT_FILENAME, "chase", "chase"),
        ("/", F::PARENT, ".", "chase"),
        (".", F::PARENT, ".", "chase"),
        ("/", F::PARENT | F::EXTRACT_FILENAME, ".", "chase"),
        (".", F::PARENT | F::EXTRACT_FILENAME, ".", "chase"),
        ("", F::PARENT | F::EXTRACT_FILENAME, ".", "chase"),
    ] {
        let c = chaseat(tfd, tfd, p, flags).unwrap();
        assert_eq!(c.path, expected, "{p}");
        assert!(exists_at(c.fd.unwrap(), sibling), "{p}");
    }

    // MKDIR_0755 does not create the last component if it may be missing.
    let mkdir = F::MKDIR_0755 | F::NONEXISTENT;
    assert_eq!(path(XAT_FDROOT, tfd, "m/k/d/i/r", mkdir), ok("m/k/d/i/r"));
    assert!(exists_at(tfd, "m/k/d/i") && !exists_at(tfd, "m/k/d/i/r"));
    assert_eq!(path(XAT_FDROOT, tfd, "m/../q", mkdir), ok("q"));
    assert!(exists_at(tfd, "m") && !exists_at(tfd, "q"));
    assert_eq!(path(XAT_FDROOT, tfd, "i/../p", mkdir), Err(Errno::ENOENT));
    let c = chaseat(
        XAT_FDROOT,
        tfd,
        "mkp/a/r/e/n/t/file",
        F::MKDIR_0755 | F::PARENT,
    )
    .unwrap();
    assert!(exists_at(tfd, "mkp/a/r/e/n/t") && !exists_at(tfd, "mkp/a/r/e/n/t/file"));
    fd_verify_directory(c.fd.unwrap().as_fd()).unwrap();
    assert_eq!(c.path, "mkp/a/r/e/n/t/file");

    // Only one of these can be true.
    let both = F::MUST_BE_REGULAR | F::MUST_BE_SOCKET;
    assert_eq!(path(tfd, tfd, "def", both), Err(Errno::EBADSLT));
    assert_eq!(
        path(tfd, tfd, "def/", F::MUST_BE_REGULAR),
        Err(Errno::EBADSLT)
    );
    assert_eq!(path(tfd, tfd, "def", F::MUST_BE_REGULAR), ok("def"));
    assert_eq!(
        path(tfd, tfd, "def", F::MUST_BE_DIRECTORY),
        Err(Errno::ENOTDIR)
    );
    assert_eq!(
        path(tfd, tfd, "def", F::MUST_BE_SOCKET),
        Err(Errno::ENOTSOCK)
    );
    assert_eq!(
        path(tfd, tfd, "chase", F::MUST_BE_REGULAR),
        Err(Errno::EISDIR)
    );
    assert_eq!(path(tfd, tfd, "chase/", F::TRAIL_SLASH), ok("chase/"));
    assert_eq!(path(tfd, tfd, "chase/", NONE), ok("chase"));
}

#[test]
fn chase_and_operations_at() {
    let (tfd, t) = TempDir::open();
    let tfd = tfd.as_fd();
    let create = OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC;
    let dir = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let readonly = OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    let openat = |p: &str, flags, oflags| chase_and_openat(XAT_FDROOT, tfd, p, flags, oflags);
    let full =
        |p: &str, flags, oflags| chase_and_openat_full(XAT_FDROOT, tfd, p, flags, oflags).unwrap();

    let file = "o/p/e/n/f/i/l/e";
    fd_verify_regular(openat(file, F::MKDIR_0755, create).unwrap().as_fd()).unwrap();
    let r = "o/p/e/n/d/i/r";
    let fd = openat(r, F::MKDIR_0755, create | OFlag::O_DIRECTORY).unwrap();
    fd_verify_directory(fd.as_fd()).unwrap();
    assert_eq!(full("", F::PARENT | F::EXTRACT_FILENAME, dir).0, ".");

    let fd = openat("mkopen/p/a/r/file.txt", F::MKDIR_0755 | F::PARENT, readonly).unwrap();
    fd_verify_directory(fd.as_fd()).unwrap();
    assert!(exists_at(tfd, "mkopen/p/a/r") && !exists_at(tfd, "mkopen/p/a/r/file.txt"));
    let target = "mkopen/d/i/r/target";
    let fd = openat(
        target,
        F::MKDIR_0755 | F::MUST_BE_DIRECTORY,
        readonly | OFlag::O_CREAT,
    )
    .unwrap();
    fd_verify_directory(fd.as_fd()).unwrap();

    // Creating the directory itself: either the parent, or through a symlink to the root.
    symlinkat("/", tfd, "mkopen/toroot").unwrap();
    for (p, flags) in [
        (target, F::PARENT),
        ("mkopen/toroot", NONE),
        ("mkopen/toroot", F::PARENT),
    ] {
        let r = chase_and_openat(tfd, tfd, p, flags, readonly | OFlag::O_CREAT);
        assert_eq!(r.map(drop), Err(Errno::EISDIR), "{p}");
    }

    for (flags, expected, has_r) in [
        (NONE, r, false),
        (F::PARENT, r, true),
        (F::PARENT | F::EXTRACT_FILENAME, "r", true),
        (F::EXTRACT_FILENAME, "r", false),
    ] {
        let (path, fd) = full(r, flags, dir);
        assert_eq!((path.as_str(), exists_at(fd, "r")), (expected, has_r));
    }

    std::fs::write(t.p("/def"), "").unwrap();
    mkdirat(tfd, "chase", Mode::from_bits_truncate(0o755)).unwrap();
    symlinkat("/def", tfd, "chase/parent").unwrap();
    for (flags, expected, sibling) in [
        (F::PARENT, "def", "def"),
        (F::PARENT | F::EXTRACT_FILENAME, "def", "def"),
        (F::PARENT | F::NOFOLLOW, "chase/parent", "parent"),
        (
            F::PARENT | F::NOFOLLOW | F::EXTRACT_FILENAME,
            "parent",
            "parent",
        ),
    ] {
        let (path, fd) = chase_and_openat_full(tfd, tfd, "chase/parent", flags, dir).unwrap();
        assert_eq!(path, expected);
        assert!(exists_at(fd, sibling));
    }

    let (path, mut d) = chase_and_opendirat_full(XAT_FDROOT, tfd, "o/p/e/n/d/i", NONE).unwrap();
    let names: Vec<_> = read_entries(&mut d)
        .unwrap()
        .iter()
        .map(|de| de.name().unwrap().to_owned())
        .collect();
    assert_eq!(
        (path.as_str(), names),
        ("o/p/e/n/d/i", vec!["r".to_owned()])
    );
    let (path, st) = chase_and_statat_full(XAT_FDROOT, tfd, "o/p", NONE).unwrap();
    stat_verify_directory(&st).unwrap();
    assert_eq!(path, "o/p");
    assert_eq!(
        chase_and_accessat_full(XAT_FDROOT, tfd, "o/p/e", NONE, libc::F_OK).unwrap(),
        "o/p/e"
    );
    let path = chase_and_unlinkat(XAT_FDROOT, tfd, file, NONE, UnlinkatFlags::NoRemoveDir).unwrap();
    assert_eq!(path, file);
    assert!(!exists_at(tfd, file));

    for (p, flags, expected) in [
        ("chase/parent", F::NOFOLLOW, "parent"),
        ("chase", NONE, "chase"),
        ("/", NONE, "."),
        (".", NONE, "."),
    ] {
        let (name, fd) = chase_and_open_parent_at(XAT_FDROOT, tfd, p, flags).unwrap();
        assert_eq!(name, expected);
        assert!(exists_at(fd, &name));
    }
}

#[test]
fn chaseat_separate_root_and_dir() {
    let (root, t) = TempDir::open();
    let root = root.as_fd();
    mkdirat(root, "sub", Mode::from_bits_truncate(0o755)).unwrap();
    std::fs::write(t.p("/outside"), "").unwrap();
    std::fs::write(t.p("/sub/inside"), "").unwrap();
    let sub = nix::fcntl::openat(
        root,
        "sub",
        OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_PATH,
        Mode::empty(),
    );
    let sub = sub.unwrap();
    let sub = sub.as_fd();
    symlinkat("/outside", sub, "escape_abs").unwrap();
    symlinkat("../../../../../outside", sub, "escape_rel").unwrap();
    symlinkat("/etc", sub, "escape_host").unwrap();

    for (dir, p, expected, target) in [
        (sub, "inside", "inside", "sub/inside"),
        (sub, "../outside", "../outside", "outside"),
        (sub, "../../../outside", "../outside", "outside"),
        (sub, "escape_abs", "/outside", "outside"),
        (sub, "escape_rel", "../outside", "outside"),
        (root, "..", ".", ""),
        // XAT_FDROOT as directory is the root given, and the result relative to it.
        (XAT_FDROOT, "sub/inside", "sub/inside", "sub/inside"),
        (XAT_FDROOT, "/sub/inside", "sub/inside", "sub/inside"),
        (XAT_FDROOT, "/outside", "outside", "outside"),
        (XAT_FDROOT, "sub/escape_abs", "outside", "outside"),
    ] {
        let c = chaseat(root, dir, p, NONE).unwrap();
        assert_eq!(c.path, expected, "{p}");
        assert!(
            inode_same_at(c.fd.unwrap().as_fd(), "", root, target, libc::AT_EMPTY_PATH).unwrap(),
            "{p}"
        );
    }
    for (dir, p) in [
        (sub, "/inside"),
        (sub, "escape_host/hosts"),
        (XAT_FDROOT, "/nonexistent"),
    ] {
        assert_eq!(
            chaseat(root, dir, p, NONE).map(drop),
            Err(Errno::ENOENT),
            "{p}"
        );
        assert!(
            !chaseat(root, dir, p, F::NONEXISTENT).unwrap().exists,
            "{p}"
        );
    }
    assert_eq!(
        chaseat(root, XAT_FDROOT, "/nonexistent", F::NONEXISTENT)
            .unwrap()
            .path,
        "nonexistent"
    );
}

#[test]
fn chaseat_prefix_root_test() {
    let cwd = safe_getcwd().unwrap();
    let prefix = |p, root| chaseat_prefix_root(p, root).unwrap();
    assert_eq!(prefix("/hoge", None), "/hoge");
    assert_eq!(prefix("/hoge", Some("a/b/c")), "/hoge");
    assert_eq!(prefix("hoge", Some("/a/b//./c///")), "/a/b/c/hoge");
    assert_eq!(
        prefix("hoge", Some("a/b//./c///")),
        format!("{cwd}/a/b/c/hoge")
    );
    assert_eq!(
        prefix("./hoge/aaa/../././b", Some("/a/b//./c///")),
        "/a/b/c/hoge/aaa/../././b"
    );
    assert_eq!(
        prefix("./hoge/aaa/../././b", Some("a/b//./c///")),
        format!("{cwd}/a/b/c/hoge/aaa/../././b")
    );
    assert_eq!(chaseat_prefix_root("hoge", None), Err(Errno::EINVAL));
}

#[test]
fn trailing_dot_dot() {
    let c = chase("/usr/..", None, F::PARENT).unwrap();
    assert!(path_equal(&c.path, "/"));
    assert_eq!(fd_get_path(c.fd.unwrap().as_fd()).unwrap(), "/");

    let t = TempDir::new();
    mkdir_p(&t.p("/a/b/c/d"), 0o700).unwrap();
    let c = chase(&t.p("/a/b/c/d/.."), None, F::PARENT).unwrap();
    assert!(path_equal(&c.path, &t.p("/a/b/c")));
    assert!(path_equal(
        &fd_get_path(c.fd.unwrap().as_fd()).unwrap(),
        &t.p("/a/b")
    ));
}

#[test]
fn trailing_dot_dot_below_root() {
    let t = TempDir::new();
    mkdir_p(&t.p("/a/b"), 0o700).unwrap();
    let flags = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let root = open(t.0.as_str(), flags, Mode::empty()).unwrap();
    let a = nix::fcntl::openat(&root, "a", flags, Mode::empty()).unwrap();
    symlinkat("..", &root, "a/up").unwrap();
    let (root, a) = (root.as_fd(), a.as_fd());

    // The parent of the root is the root itself. A result of "." is about the directory.
    for (dir, p, expected, fd) in [
        (root, "..", ".", root),
        (root, "a/..", ".", root),
        (root, "/a/..", ".", root),
        (root, "a/up", ".", root),
        (a, "..", "..", root),
        (a, "b/..", ".", a),
        (root, "a/b/..", "a", root),
    ] {
        let c = chaseat(root, dir, p, F::PARENT).unwrap();
        assert_eq!(c.path, expected, "{p}");
        assert!(fd_inode_same(c.fd.unwrap().as_fd(), fd).unwrap(), "{p}");
    }
}

#[test]
fn use_chase_as_mkdir_p() {
    let t = TempDir::new();
    let p = t.p("/a/b/c");
    let flags = F::PREFIX_ROOT | F::MKDIR_0755;
    let fd = chase_fd(&p, None, flags).unwrap();
    assert!(inode_same_at(AT_FDCWD, &p, fd.as_fd(), "", libc::AT_EMPTY_PATH).unwrap());
    let fd = chase_fd(&p, Some(&p), flags).unwrap();
    assert!(
        inode_same_at(
            AT_FDCWD,
            &format!("{p}{p}"),
            fd.as_fd(),
            "",
            libc::AT_EMPTY_PATH
        )
        .unwrap()
    );
}
