use std::os::unix::fs::PermissionsExt;

use sd_basic::memfd_util::memfd_new_and_seal;
use sd_basic::tmpfile_util::mkdtemp_malloc;

use super::*;

#[test]
fn local_names() {
    let none = ImportFlags::empty();
    for (name, flags, expected) in [
        ("foo", none, true),
        ("foo.bar-1", none, true),
        ("foo/bar", none, false),
        ("", none, false),
        (".foo", none, true),
        (".#foo", none, false),
        ("/foo/bar", ImportFlags::DIRECT, true),
        ("foo/bar", ImportFlags::DIRECT, true),
        ("", ImportFlags::DIRECT, false),
    ] {
        assert_eq!(import_validate_local(name, flags), expected, "{name}");
    }
}

#[test]
fn padding() {
    let one = |data: &[u8]| {
        let fd = memfd_new_and_seal(Some("padding"), data).unwrap();
        drain_null_padding(fd.as_fd())
    };
    assert_eq!(one(&[]), Ok(()));
    assert_eq!(one(&[0; 100_000]), Ok(()));
    let mut data = vec![0; 100_000];
    data[99_999] = 1;
    assert_eq!(one(&data), Err(Errno::EBADMSG));
}

#[test]
fn zero_fill() {
    let file = sd_basic::memfd_util::memfd_new(Some("zero-fill")).unwrap();
    sd_basic::io_util::loop_write(file.as_fd(), [0xaa; 100]).unwrap();
    let fd = file.as_fd();
    assert_eq!(import_zero_fill(fd, 10, 5, 6), Err(Errno::EINVAL));
    assert_eq!(
        import_zero_fill(fd, u64::MAX - 1, 5, 2),
        Err(Errno::EOVERFLOW)
    );
    assert_eq!(import_zero_fill(fd, 10, 50, 5), Ok(()));
    let mut b = [0; 100];
    assert_eq!(nix::sys::uio::pread(fd, &mut b, 0), Ok(100));
    for (i, b) in b.iter().enumerate() {
        assert_eq!(*b, if (15..60).contains(&i) { 0 } else { 0xaa }, "{i}");
    }
}

#[test]
fn mangle() {
    let dir = mkdtemp_malloc(None).unwrap();
    let path = |p: &str| format!("{dir}/{p}");
    let mangle = |p: &str| import_mangle_os_tree(&path(p), None, ImportFlags::empty());

    // A single directory with an OS tree in it. A file of its own name in that directory does not get into the way.
    std::fs::create_dir_all(path("a/image/etc")).unwrap();
    std::fs::create_dir_all(path("a/image/image")).unwrap();
    std::fs::write(path("a/image/etc/os-release"), "ID=foo\n").unwrap();
    std::fs::write(path("a/image/.hidden"), "").unwrap();
    std::fs::set_permissions(path("a/image"), std::fs::Permissions::from_mode(0o711)).unwrap();
    let mtime = std::fs::metadata(path("a/image"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(mangle("a"), Ok(()));
    let mut names: Vec<_> = std::fs::read_dir(path("a"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, [".hidden", "etc", "image"]);
    let st = std::fs::metadata(path("a")).unwrap();
    assert_eq!(st.permissions().mode() & 0o7777, 0o711);
    assert_eq!(st.modified().unwrap(), mtime);
    assert_eq!(mangle("a"), Ok(()));

    // Left alone: several children, no OS tree, a file, nothing at all.
    std::fs::create_dir_all(path("b/image/etc")).unwrap();
    std::fs::write(path("b/image/etc/os-release"), "ID=foo\n").unwrap();
    std::fs::write(path("b/other"), "").unwrap();
    std::fs::create_dir_all(path("c/image/etc")).unwrap();
    std::fs::create_dir(path("d")).unwrap();
    std::fs::write(path("d/file"), "").unwrap();
    std::fs::create_dir(path("e")).unwrap();
    for p in ["b", "c", "d", "e"] {
        assert_eq!(mangle(p), Ok(()), "{p}");
    }
    assert!(std::fs::exists(path("b/image/etc/os-release")).unwrap());
    assert!(std::fs::exists(path("c/image/etc")).unwrap());
    assert!(std::fs::exists(path("d/file")).unwrap());
    assert_eq!(mangle("f"), Err(Errno::ENOENT));

    import_remove_tree(&dir, &mut None, ImportFlags::empty()).unwrap();
    assert!(!std::fs::exists(&dir).unwrap());
}
