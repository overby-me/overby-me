use super::*;
use crate::fd_util::XAT_FDROOT;
use crate::rm_rf::RemoveOnDrop;
use crate::tmpfile_util::mkdtemp_malloc;
use WriteStringFileFlags as W;
use std::io::{Cursor, Write};
use std::os::unix::fs::PermissionsExt;

#[path = "alone.rs"]
mod alone;
use alone::alone;

/// A directory that is removed when dropped.
struct Directory {
    root: String,
    _cleanup: RemoveOnDrop,
}

impl Directory {
    fn new() -> Self {
        let root = mkdtemp_malloc(None).unwrap();
        Self {
            _cleanup: RemoveOnDrop(Some(root.clone())),
            root,
        }
    }

    fn path(&self, name: &str) -> String {
        format!("{}/{name}", self.root)
    }

    fn file(&self, name: &str, contents: impl AsRef<[u8]>) -> String {
        std::fs::write(self.path(name), contents).unwrap();
        self.path(name)
    }
}

/// For `XAT_FDROOT`.
fn without_slash(path: &str) -> &str {
    path.strip_prefix('/').unwrap()
}

#[test]
fn the_interpreter_is_the_first_word_after_the_shebang() {
    let t = Directory::new();
    let get = |contents: &str| script_get_shebang_interpreter(&t.file("script", contents));
    for line in [
        "#! /bin/script -a -b -c \necho foo\n",
        "#!/bin/script\n",
        "#!   /bin/script -a",
    ] {
        assert_eq!(get(line).as_deref(), Ok("/bin/script"));
    }
    assert_eq!(get("echo"), Err(Errno::EMEDIUMTYPE));
    assert_eq!(get("#"), Err(Errno::EBADMSG));
    assert_eq!(get("#!  \n/bin/script"), Err(Errno::ENOEXEC));
}

#[test]
fn proc_fields_are_read() {
    let number = |key| safe_atou64(&get_proc_field("/proc/meminfo", key).unwrap()).unwrap();
    assert!(number("Buffers") < number("MemTotal"));
    assert_eq!(get_proc_field("/proc/meminfo", "Mem"), Err(Errno::ENODATA));
    assert_eq!(
        get_proc_field("/proc/no/such/file", "Mem"),
        Err(Errno::ENOENT)
    );
}

#[test]
fn read_one_line_file_ends_with_the_first_line() {
    let t = Directory::new();
    for (contents, expected) in [
        ("", ""),
        ("x", "x"),
        ("x\n", "x"),
        ("x\n\n", "x"),
        ("first\nsecond", "first"),
    ] {
        let fn_ = t.file("file", contents);
        assert_eq!(read_one_line_file(&fn_).as_deref(), Ok(expected));
        assert_eq!(
            read_one_line_file_at(XAT_FDROOT, without_slash(&fn_)).as_deref(),
            Ok(expected)
        );
    }
    assert_eq!(
        read_one_line_file_at(XAT_FDROOT, "tmp/this/path/really/should/not/exist"),
        Err(Errno::ENOENT)
    );
    // Not the current directory.
    assert_eq!(read_one_line_file(""), Err(Errno::ENOENT));
    let _socket = std::os::unix::net::UnixListener::bind(t.path("socket")).unwrap();
    assert_eq!(
        read_one_line_file_at(XAT_FDROOT, without_slash(&t.path("socket"))),
        Err(Errno::ENXIO)
    );
}

#[test]
fn a_newline_is_added_where_it_is_missing() {
    let t = Directory::new();
    let path = t.path("file");
    let written = |line, flags| {
        std::fs::write(&path, "").unwrap();
        write_string_file(&path, line, flags).unwrap();
        read_full_file_string(&path).unwrap()
    };
    assert_eq!(written("boohoo", W::empty()), "boohoo\n");
    assert_eq!(written("boohoo\n", W::empty()), "boohoo\n");
    assert_eq!(written("boohoo", W::AVOID_NEWLINE), "boohoo");
    assert_eq!(written("", W::empty()), "\n");
    assert_eq!(written("", W::AVOID_NEWLINE), "");
    assert_eq!(
        written("boohoo", W::CREATE | W::ATOMIC | W::SYNC),
        "boohoo\n"
    );

    let read_only = open_read(AT_FDCWD, &path, OFlag::empty()).unwrap();
    assert_eq!(
        write_string_fd_full(read_only.as_fd(), "boohoo", W::empty(), None),
        Err(Errno::EBADF)
    );

    let ts = libc::timespec {
        tv_sec: 1234,
        tv_nsec: 5,
    };
    write_string_file_full(AT_FDCWD, &path, "x", W::TRUNCATE, Some(&ts)).unwrap();
    let st = nix::sys::stat::stat(path.as_str()).unwrap();
    assert_eq!(
        (st.st_mtime, st.st_mtime_nsec, st.st_atime),
        (1234, 5, 1234)
    );
}

#[test]
fn files_are_created_on_request_only() {
    // A umask for this thread only, since others change that of the process.
    nix::sched::unshare(nix::sched::CloneFlags::CLONE_FS).unwrap();
    nix::sys::stat::umask(Mode::from_bits_truncate(0o022));
    let t = Directory::new();
    let path = t.path("a/b/file");
    let mode = || std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        write_string_file(&path, "boohoo", W::CREATE),
        Err(Errno::ENOENT)
    );
    assert_eq!(
        write_string_file(&path, "boohoo", W::MKDIR_0755),
        Err(Errno::ENOENT)
    );
    write_string_file(&path, "boohoo", W::CREATE | W::MODE_0600).unwrap();
    assert_eq!(mode(), 0o600);
    write_string_file(&path, "x", W::empty()).unwrap();
    assert_eq!(read_full_file_string(&path).as_deref(), Ok("x\nohoo\n"));
    write_string_file(&path, "x", W::TRUNCATE).unwrap();
    assert_eq!(read_full_file_string(&path).as_deref(), Ok("x\n"));
    write_string_file(&path, "y", W::CREATE | W::ATOMIC | W::MODE_0444).unwrap();
    assert_eq!(mode(), 0o444);
    assert_eq!(std::fs::read_dir(t.path("a/b")).unwrap().count(), 1);

    std::os::unix::fs::symlink("a/b/file", t.path("link")).unwrap();
    assert_eq!(
        write_string_file(&t.path("link"), "x", W::NOFOLLOW),
        Err(Errno::ELOOP)
    );
}

#[test]
fn a_failure_does_not_matter_if_the_contents_are_right() {
    let Ok(line) = read_one_line_file("/proc/version") else {
        return;
    };
    let write = |line: &str, flags| write_string_file("/proc/version", line, flags);
    let failed = |r| assert!(matches!(r, Err(Errno::EACCES | Errno::EIO)));
    let with_newline = format!("{line}\n");
    failed(write(&line, W::empty()));
    failed(write(&with_newline, W::empty()));
    assert_eq!(write(&line, W::VERIFY_ON_FAILURE), Ok(()));
    assert_eq!(write(&with_newline, W::VERIFY_ON_FAILURE), Ok(()));
    failed(write(&line, W::VERIFY_ON_FAILURE | W::AVOID_NEWLINE));
    assert_eq!(
        write(
            &line,
            W::VERIFY_ON_FAILURE | W::AVOID_NEWLINE | W::VERIFY_IGNORE_NEWLINE
        ),
        Ok(())
    );
    assert_eq!(
        write(&with_newline, W::VERIFY_ON_FAILURE | W::AVOID_NEWLINE),
        Ok(())
    );
}

#[test]
fn redundant_writes_are_suppressed() {
    let t = Directory::new();
    let path = t.file("file", "foo\n");
    let mtime = || std::fs::metadata(&path).unwrap().modified().unwrap();
    let before = mtime();
    for line in ["foo", "foo\n"] {
        write_string_file(&path, line, W::SUPPRESS_REDUNDANT_VIRTUAL).unwrap();
        assert_eq!(mtime(), before);
    }
    write_string_file(&path, "fo", W::SUPPRESS_REDUNDANT_VIRTUAL).unwrap();
    assert_eq!(read_full_file_string(&path).as_deref(), Ok("fo\n\n"));
}

#[test]
fn files_are_compared_including_their_length() {
    let t = Directory::new();
    let path = t.file("file", "foo\n");
    let verify =
        |blob, accept_extra_nl| verify_file_at(AT_FDCWD, &path, blob, accept_extra_nl).unwrap();
    assert!(verify("foo\n", false) && verify("foo\n", true) && verify("foo", true));
    assert!(!verify("foo", false) && !verify("fo", true) && !verify("foo\n\n", true));
}

#[test]
fn relative_paths_are_searched() {
    let t = Directory::new();
    let name = t.file("file", "x");
    let dirs = [t.path("no"), t.path("")];
    let found = |path: &str, root| {
        search_and_fopen(path, root, &dirs).map(|(mut f, p)| {
            assert_eq!(std::io::read_to_string(&mut f).unwrap(), "x");
            p
        })
    };
    for root in [None, Some("/")] {
        assert_eq!(found("file", root), Ok(name.clone()));
        assert_eq!(found(&name, root), Ok(name.clone()));
        assert_eq!(
            found("/a/file/which/does/not/exist/i/guess", root),
            Err(Errno::ENOENT)
        );
        assert_eq!(
            found("afilewhichdoesnotexistiguess", root),
            Err(Errno::ENOENT)
        );
    }
    // The directories to search are below the root.
    let (_, p) = search_and_fopen("file", Some(&t.root), &["/no".into(), "/".into()]).unwrap();
    assert_eq!(p, name);
}

#[test]
fn read_line_knows_many_line_ends() {
    let buffer = "Some test data\n\
                  루Non-ascii chars: ąę„”\n\
                  terminators\r\n\
                  and even more\n\r\
                  now the same with a NUL\n\0\
                  and more\r\0\
                  and even more\r\n\0\
                  and yet even more\n\r\0\
                  With newlines, and a NUL byte\0\
                  \n\
                  an empty line\n\
                  and a very long line that is supposed to be truncated, because it is so long\n";
    let mut f = Cursor::new(buffer);
    for expected in [
        "Some test data",
        "루Non-ascii chars: ąę„”",
        "terminators",
        "and even more",
        "now the same with a NUL",
        "and more",
        "and even more",
        "and yet even more",
        "With newlines, and a NUL byte",
        "",
        "an empty line",
    ] {
        assert_eq!(read_line(&mut f, 1024).unwrap().as_deref(), Some(expected));
    }
    assert_eq!(read_line(&mut f, 16), Err(Errno::ENOBUFS));
    // Reading goes on after what was within the limit.
    let rest = "line that is supposed to be truncated, because it is so long";
    assert_eq!(read_line(&mut f, 1024).unwrap().as_deref(), Some(rest));
    assert_eq!(read_line(&mut f, 1024), Ok(None));

    for eol in [
        "", "\n", "\r", "\0", "\n\0", "\r\0", "\r\n", "\n\r", "\r\n\0", "\n\r\0",
    ] {
        let mut f = Cursor::new(format!("foo{eol}"));
        assert_eq!(
            read_line(&mut f, usize::MAX).unwrap().as_deref(),
            Some("foo")
        );
        assert_eq!(read_line(&mut f, usize::MAX), Ok(None), "{eol:?}");
    }

    // On a terminal nothing after the first character is waited for.
    let mut f = Cursor::new("foo\n\rbar");
    assert_eq!(
        read_line_full(&mut f, 1024, ReadLineFlags::IS_A_TTY)
            .unwrap()
            .as_deref(),
        Some(&b"foo"[..])
    );
    assert_eq!(f.position(), 4);

    assert_eq!(
        read_stripped_line(&mut Cursor::new("  a b \nc"), 1024)
            .unwrap()
            .as_deref(),
        Some("a b")
    );
}

#[test]
fn nul_strings_may_contain_newlines() {
    let mut f = Cursor::new(
        b"string nr. 1\0string nr. 2\n\0\xffempty string follows\0\0final string\n is empty\0\0",
    );
    for expected in [
        &b"string nr. 1"[..],
        b"string nr. 2\n",
        b"\xffempty string follows",
        b"",
        b"final string\n is empty",
        b"",
    ] {
        assert_eq!(
            read_nul_string(&mut f, LONG_LINE_MAX).unwrap().as_deref(),
            Some(expected)
        );
    }
    assert_eq!(read_nul_string(&mut f, LONG_LINE_MAX), Ok(None));
}

#[test]
fn sockets_are_read_on_request() {
    use std::os::linux::net::SocketAddrExt;
    let t = Directory::new();
    let listener = std::os::unix::net::UnixListener::bind(t.path("socket")).unwrap();
    // A path that does not fit into an address.
    let path = t.path(&"a_very_long_path".repeat(8));
    std::fs::rename(t.path("socket"), &path).unwrap();

    let read = |dir_fd, path: &str, flags, bind_name: Option<&str>| {
        read_full_file_full(dir_fd, path, None, None, flags, bind_name)
    };
    assert_eq!(
        read(AT_FDCWD, &path, ReadFullFileFlags::empty(), None),
        Err(Errno::ENXIO)
    );

    let name = format!("{:x}/test-bindname", crate::random_util::random_u64());
    let expected = name.clone();
    let server = std::thread::spawn(move || {
        for name in [Some(expected), None] {
            let (mut connection, peer) = listener.accept().unwrap();
            assert_eq!(peer.as_abstract_name(), name.as_ref().map(|n| n.as_bytes()));
            connection.write_all(b"This is a test\nreally.").unwrap();
        }
    });
    let connect = ReadFullFileFlags::CONNECT_SOCKET;
    let text = &b"This is a test\nreally."[..];
    assert_eq!(
        read(AT_FDCWD, &path, connect, Some(&format!("@{name}"))).as_deref(),
        Ok(text)
    );
    assert_eq!(
        read(XAT_FDROOT, without_slash(&path), connect, None).as_deref(),
        Ok(text)
    );
    server.join().unwrap();
}

#[test]
fn parts_of_files_are_read() {
    let t = Directory::new();
    let data: Vec<u8> = (0..4711u32).map(|i| ((i * 7919) >> 5) as u8).collect();
    let path = t.file("file", &data);
    let n = data.len();
    let read =
        |offset, size, flags| read_full_file_full(AT_FDCWD, &path, offset, size, flags, None);
    let none = ReadFullFileFlags::empty();
    for (offset, size, expected) in [
        (None, None, &data[..]),
        (None, Some(128), &data[..128]),
        (Some(1234), None, &data[1234..]),
        (Some(2345), Some(777), &data[2345..2345 + 777]),
        (Some(4700), Some(20), &data[4700..]),
        (Some(10000), Some(99), &[]),
    ] {
        assert_eq!(read(offset, size, none).unwrap(), expected);
    }

    let fail = ReadFullFileFlags::FAIL_WHEN_LARGER;
    for (offset, size) in [
        (None, 128),
        (None, n - 1),
        (Some(47), 128),
        (Some(47), n - 47 - 1),
    ] {
        assert_eq!(read(offset, Some(size), fail), Err(Errno::E2BIG));
    }
    assert_eq!(read(None, Some(n), fail).unwrap(), data);
    assert_eq!(
        read(None, Some(n + 1), fail | ReadFullFileFlags::SECURE).unwrap(),
        data
    );
    assert_eq!(read(Some(47), Some(n - 47), fail).unwrap(), data[47..]);
    assert_eq!(read_full_file("/"), Err(Errno::EISDIR));
    assert_eq!(
        read_full_file_string(&t.file("nul", "a\0b")),
        Err(Errno::EBADMSG)
    );
}

#[test]
fn encoded_files_are_decoded() {
    let t = Directory::new();
    let read =
        |path: &str, size, flags| read_full_file_full(AT_FDCWD, path, None, size, flags, None);
    let base64 = t.path("base64");
    write_base64_file_at(AT_FDCWD, &base64, b"foobar", W::CREATE).unwrap();
    assert_eq!(read_full_file_string(&base64).as_deref(), Ok("Zm9vYmFy\n"));
    assert_eq!(
        read(&base64, None, ReadFullFileFlags::UNBASE64).as_deref(),
        Ok(&b"foobar"[..])
    );

    let hex = t.file("hex", "66 6f 6f\n");
    let flags = ReadFullFileFlags::UNHEX | ReadFullFileFlags::FAIL_WHEN_LARGER;
    assert_eq!(read(&hex, Some(3), flags).as_deref(), Ok(&b"foo"[..]));
    assert_eq!(read(&hex, Some(2), flags), Err(Errno::E2BIG));
}

#[test]
fn virtual_files_are_read_at_once() {
    for size in [
        Some(0),
        Some(1),
        Some(2),
        Some(20),
        Some(4096),
        Some(4097),
        None,
    ] {
        for path in [
            "/proc/1/cmdline",
            "/etc/nsswitch.conf",
            "/sys/kernel/uevent_seqnum",
            "/proc/kcore",
            "/proc/kallsyms",
            "/proc/self/exe",
            "/proc/self/pagemap",
        ] {
            match read_virtual_file(path, size) {
                Ok((data, complete)) => {
                    assert!(size.is_none_or(|s| data.len() <= s), "{path} {size:?}");
                    assert!(complete || size == Some(data.len()), "{path} {size:?}");
                }
                // Not there, not for us, too large, or the reads are too small for pagemap.
                Err(e) => assert!(
                    crate::errno::errno_is_privilege(e)
                        || matches!(
                            e,
                            Errno::ENOENT | Errno::EINVAL | Errno::EFBIG | Errno::EBADF
                        ),
                    "{path} {size:?} {e}"
                ),
            }
        }
    }

    let t = Directory::new();
    let path = t.file("file", "x".repeat(10000));
    assert_eq!(
        read_virtual_file(&path, Some(9999)).unwrap(),
        (vec![b'x'; 9999], false)
    );
    assert_eq!(
        read_virtual_file(&path, Some(10000)).unwrap(),
        (vec![b'x'; 10000], true)
    );
    assert_eq!(read_full_virtual_file(&path).unwrap().len(), 10000);
}

#[test]
fn data_files_are_replaced_atomically() {
    if !alone(module_path!(), "data_files_are_replaced_atomically") {
        return;
    }
    let t = Directory::new();
    let (path, nested) = (t.path("wdfa"), t.path("zzz/wdfa"));
    let none = WriteDataFileFlags::empty();
    let write =
        |dir_fd, path: &str, flags| write_data_file_atomic_at(dir_fd, path, b"hallo", flags);
    std::env::set_current_dir(&t.root).unwrap();
    for (dir_fd, p) in [
        (AT_FDCWD, path.as_str()),
        (XAT_FDROOT, without_slash(&path)),
        (AT_FDCWD, "wdfa"),
    ] {
        assert_eq!(write(dir_fd, p, none), Ok(()));
        assert_eq!(read_full_file(&path).as_deref(), Ok(&b"hallo"[..]));
        assert_eq!(write(dir_fd, p, none), Ok(()));
        std::fs::remove_file(&path).unwrap();
    }
    assert_eq!(write(AT_FDCWD, "", none), Err(Errno::EINVAL));
    for p in ["/", ".", &t.path("")] {
        assert_eq!(write(AT_FDCWD, p, none), Err(Errno::EISDIR));
    }

    assert_eq!(
        write(XAT_FDROOT, without_slash(&nested), none),
        Err(Errno::ENOENT)
    );
    let flags = WriteDataFileFlags::MKDIR_0755 | WriteDataFileFlags::MODE_0400;
    assert_eq!(write(XAT_FDROOT, without_slash(&nested), flags), Ok(()));
    assert_eq!(read_full_file(&nested).as_deref(), Ok(&b"hallo"[..]));
    assert_eq!(
        std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777,
        0o400
    );
    assert!(matches!(
        write(AT_FDCWD, &t.path("zzz"), none),
        Err(Errno::EEXIST | Errno::EISDIR)
    ));
}

#[test]
fn booleans_and_timestamps_are_read() {
    let t = Directory::new();
    let dfd = open_read(AT_FDCWD, &t.root, OFlag::O_DIRECTORY).unwrap();
    for (contents, expected) in [
        ("yes\n", Ok(true)),
        ("0\n", Ok(false)),
        ("true\nignored\n", Ok(true)),
        ("off", Ok(false)),
        ("garbage", Err(Errno::EINVAL)),
    ] {
        let path = t.file("boolean", contents);
        assert_eq!(read_boolean_file(&path), expected);
        assert_eq!(
            read_boolean_file_at(XAT_FDROOT, without_slash(&path)),
            expected
        );
        assert_eq!(read_boolean_file_at(dfd.as_fd(), "boolean"), expected);
    }
    assert_eq!(read_boolean_file(&t.path("no")), Err(Errno::ENOENT));

    let path = t.path("timestamp");
    write_timestamp_file_atomic(&path, 4711).unwrap();
    assert_eq!(read_timestamp_file(&path), Ok(4711));
    for n in [0, USEC_INFINITY] {
        assert_eq!(write_timestamp_file_atomic(&path, n), Err(Errno::ERANGE));
        assert_eq!(
            read_timestamp_file(&t.file("bad", n.to_string())),
            Err(Errno::ERANGE)
        );
    }
}
