use super::*;
use crate::fileio::read_full_file_string;
use crate::path_util::PATH_MAX;
use crate::rm_rf::RemoveOnDrop;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;

/// Compares everything but the random part, which has 16 hexadecimal digits.
fn is_random(got: Result<String>, expected: Result<&str>) {
    let got = got.map(|s| {
        let (name, random) = s.split_at(s.len() - 16);
        assert!(
            random
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "{s}"
        );
        name.to_string()
    });
    assert_eq!(got.as_deref(), expected.as_deref());
}

/// An absolute path of the given length.
fn long_directory(length: usize) -> String {
    let mut dir = "x".repeat(length).into_bytes();
    dir.iter_mut().step_by(NAME_MAX + 1).for_each(|b| *b = b'/');
    String::from_utf8(dir).unwrap()
}

#[test]
fn tempfn_xxxxxx_vectors() {
    let one = |p: &str, extra, expected: Result<&str>| {
        assert_eq!(
            tempfn_xxxxxx(p, extra),
            expected.map(|e| format!("{e}XXXXXX")),
            "{p}"
        );
    };
    one("", None, Err(Errno::EINVAL));
    one(".", None, Err(Errno::EADDRNOTAVAIL));
    one("..", None, Err(Errno::EINVAL));
    one("/", None, Err(Errno::EADDRNOTAVAIL));
    one("foo", Some("hoge/aaa"), Err(Errno::EINVAL));
    one("foo", None, Ok(".#foo"));
    one("foo", Some("bar"), Ok(".#barfoo"));
    one("/tmp/foo", None, Ok("/tmp/.#foo"));
    one("/tmp/foo", Some("bar"), Ok("/tmp/.#barfoo"));
    one("./foo", None, Ok(".#foo"));
    one("./foo", Some("bar"), Ok(".#barfoo"));
    one("../foo", None, Ok("../.#foo"));
    one("../foo", Some("bar"), Ok("../.#barfoo"));
    one("foo/", None, Ok(".#foo"));
    one("foo/", Some("bar"), Ok(".#barfoo"));
    one("/tmp/foo/", None, Ok("/tmp/.#foo"));
    one("/tmp/foo/", Some("bar"), Ok("/tmp/.#barfoo"));
    one("./foo/", None, Ok(".#foo"));
    one("./foo/", Some("bar"), Ok(".#barfoo"));
    one("../foo/", None, Ok("../.#foo"));
    one("../foo/", Some("bar"), Ok("../.#barfoo"));

    // The path may not get longer than PATH_MAX, while a long name is cut.
    let dir = long_directory(PATH_MAX - 11);
    one(&format!("{dir}/a"), None, Ok(&format!("{dir}/.#a")));
    one(&format!("{dir}/a"), Some("b"), Err(Errno::EINVAL));
    let long = "x".repeat(NAME_MAX);
    one(&long, None, Ok(&format!(".#{}", &long[..NAME_MAX - 2 - 6])));
    one(
        &long,
        Some("hoge"),
        Ok(&format!(".#hoge{}", &long[..NAME_MAX - 6 - 6])),
    );
}

#[test]
fn tempfn_random_vectors() {
    let one = |p: &str, extra, expected: Result<&str>| is_random(tempfn_random(p, extra), expected);
    one("", None, Err(Errno::EINVAL));
    one(".", None, Err(Errno::EADDRNOTAVAIL));
    one("..", None, Err(Errno::EINVAL));
    one("/", None, Err(Errno::EADDRNOTAVAIL));
    one("foo", Some("hoge/aaa"), Err(Errno::EINVAL));
    one("foo", None, Ok(".#foo"));
    one("foo", Some("bar"), Ok(".#barfoo"));
    one("/tmp/foo", None, Ok("/tmp/.#foo"));
    one("/tmp/foo", Some("bar"), Ok("/tmp/.#barfoo"));
    one("./foo", None, Ok(".#foo"));
    one("./foo", Some("bar"), Ok(".#barfoo"));
    one("../foo", None, Ok("../.#foo"));
    one("../foo", Some("bar"), Ok("../.#barfoo"));
    one("foo/", None, Ok(".#foo"));
    one("foo/", Some("bar"), Ok(".#barfoo"));
    one("/tmp/foo/", None, Ok("/tmp/.#foo"));
    one("/tmp/foo/", Some("bar"), Ok("/tmp/.#barfoo"));
    one("./foo/", None, Ok(".#foo"));
    one("./foo/", Some("bar"), Ok(".#barfoo"));
    one("../foo/", None, Ok("../.#foo"));
    one("../foo/", Some("bar"), Ok("../.#barfoo"));

    let dir = long_directory(PATH_MAX - 21);
    one(&format!("{dir}/a"), None, Ok(&format!("{dir}/.#a")));
    one(&format!("{dir}/a"), Some("b"), Err(Errno::EINVAL));
    let long = "x".repeat(NAME_MAX);
    one(
        &long,
        None,
        Ok(&format!(".#{}", &long[..NAME_MAX - 2 - 16])),
    );
    one(
        &long,
        Some("hoge"),
        Ok(&format!(".#hoge{}", &long[..NAME_MAX - 6 - 16])),
    );
}

#[test]
fn tempfn_random_child_vectors() {
    let one = |p: &str, extra, expected: Result<&str>| {
        is_random(tempfn_random_child(Some(p), extra), expected)
    };
    one("", None, Ok(".#"));
    one(".", None, Ok(".#"));
    one("..", None, Ok("../.#"));
    one("/", None, Ok("/.#"));
    one("foo", Some("hoge/aaa"), Err(Errno::EINVAL));
    one("foo", None, Ok("foo/.#"));
    one("foo", Some("bar"), Ok("foo/.#bar"));
    one("/tmp/foo", None, Ok("/tmp/foo/.#"));
    one("/tmp/foo", Some("bar"), Ok("/tmp/foo/.#bar"));
    one("./foo", None, Ok("foo/.#"));
    one("./foo", Some("bar"), Ok("foo/.#bar"));
    one("../foo", None, Ok("../foo/.#"));
    one("../foo", Some("bar"), Ok("../foo/.#bar"));
    one("foo/", None, Ok("foo/.#"));
    one("foo/", Some("bar"), Ok("foo/.#bar"));
    one("/tmp/foo/", None, Ok("/tmp/foo/.#"));
    one("/tmp/foo/", Some("bar"), Ok("/tmp/foo/.#bar"));
    one("./foo/", None, Ok("foo/.#"));
    one("./foo/", Some("bar"), Ok("foo/.#bar"));
    one("../foo/", None, Ok("../foo/.#"));
    one("../foo/", Some("bar"), Ok("../foo/.#bar"));

    let dir = long_directory(PATH_MAX - 22);
    one(&format!("{dir}/a"), None, Ok(&format!("{dir}/a/.#")));
    one(&format!("{dir}/a"), Some("b"), Err(Errno::EINVAL));
    let long = "x".repeat(NAME_MAX);
    one(&long, None, Ok(&format!("{long}/.#")));
    one(&long, Some("hoge"), Ok(&format!("{long}/.#hoge")));

    let own = tempfn_random_child(None, None).unwrap();
    assert!(own.starts_with(&tmp_dir().unwrap()));
}

#[test]
fn unlinkable_files_have_no_name() {
    // A umask for this thread only, which does not matter here.
    nix::sched::unshare(nix::sched::CloneFlags::CLONE_FS).unwrap();
    nix::sys::stat::umask(Mode::from_bits_truncate(0o777));
    let (fd, name) = mkostemp_safe("/tmp/systemd-test-XXXXXX").unwrap();
    assert_eq!(nix::sys::stat::fstat(&fd).unwrap().st_mode & 0o7777, 0o600);
    std::fs::remove_file(name).unwrap();
    let nameless = open_tmpfile_unlinkable(Some("/tmp"), OFlag::O_RDWR | OFlag::O_CLOEXEC).unwrap();
    for fd in [fd, nameless] {
        assert!(
            crate::fd_util::fd_get_path(fd.as_fd())
                .unwrap()
                .ends_with(" (deleted)")
        );
    }
    assert_eq!(
        open_tmpfile_unlinkable(Some(""), OFlag::O_RDWR).err(),
        Some(Errno::EINVAL)
    );
}

#[test]
fn files_are_linked_when_they_are_complete() {
    let t = mkdtemp_malloc(None).unwrap();
    let _cleanup = RemoveOnDrop(Some(t.clone()));
    let d = format!("{t}/target");
    let none = LinkTmpfileFlags::empty();
    let flags = OFlag::O_RDWR | OFlag::O_CLOEXEC;

    let (fd, tmp) = open_tmpfile_linkable(&d, flags).unwrap();
    nix::unistd::write(&fd, b"foobar\n").unwrap();
    std::fs::write(&d, "").unwrap();
    assert_eq!(
        link_tmpfile(fd.as_fd(), tmp.as_deref(), &d, none),
        Err(Errno::EEXIST)
    );
    std::fs::remove_file(&d).unwrap();
    assert_eq!(link_tmpfile(fd.as_fd(), tmp.as_deref(), &d, none), Ok(()));
    assert_eq!(read_full_file_string(&d).as_deref(), Ok("foobar\n"));

    let (fd, tmp) = open_tmpfile_linkable(&d, flags).unwrap();
    nix::unistd::write(&fd, b"waumiau\n").unwrap();
    assert_eq!(
        link_tmpfile(fd.as_fd(), tmp.as_deref(), &d, none),
        Err(Errno::EEXIST)
    );
    let replace = LinkTmpfileFlags::REPLACE | LinkTmpfileFlags::SYNC;
    assert_eq!(
        link_tmpfile(fd.as_fd(), tmp.as_deref(), &d, replace),
        Ok(())
    );
    assert_eq!(read_full_file_string(&d).as_deref(), Ok("waumiau\n"));
    assert_eq!(std::fs::read_dir(&t).unwrap().count(), 1);
}

#[test]
fn named_temporary_files_are_removed_unless_disarmed() {
    let t = mkdtemp_malloc(None).unwrap();
    let _cleanup = RemoveOnDrop(Some(t.clone()));
    let exists = |p: &str| std::path::Path::new(p).exists();
    let at = crate::fd_util::AT_FDCWD;

    let (mut f, name) = fopen_temporary(&format!("{t}/foo")).unwrap();
    assert!(name.starts_with(&format!("{t}/.#foo")));
    f.write_all(b"x").unwrap();
    assert_eq!(f.metadata().unwrap().permissions().mode() & 0o7777, 0o600);
    drop(TmpfileCleanup::new(at, Some(name.clone())));
    assert!(!exists(&name));

    let (_, name) = fopen_temporary_child_at(at, Some(&t)).unwrap();
    assert!(name.starts_with(&format!("{t}/.#")));
    TmpfileCleanup::new(at, Some(name.clone())).disarm();
    assert!(exists(&name));
}
