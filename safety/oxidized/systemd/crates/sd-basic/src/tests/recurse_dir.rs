use super::*;
use crate::fs_util::touch;
use crate::mkdir::mkdir_p;
use helpers::TempDir;
use nix::sys::stat::{Mode, SFlag, mknod};
use std::os::unix::fs::symlink;

#[path = "fs_helpers.rs"]
mod helpers;

#[test]
fn must_be_flags() {
    use RecurseDirFlags as F;
    let t = TempDir::new();
    std::fs::create_dir(t.p("/dir")).unwrap();
    touch(&t.p("/reg")).unwrap();
    symlink("reg", t.p("/lnk")).unwrap();
    mknod(
        t.p("/sock").as_str(),
        SFlag::S_IFSOCK,
        Mode::from_bits_truncate(0o666),
        0,
    )
    .unwrap();
    for (flags, expected) in [
        (F::empty(), &["dir", "lnk", "reg", "sock"][..]),
        (F::MUST_BE_DIRECTORY, &["dir"]),
        (F::MUST_BE_REGULAR, &["reg"]),
        (F::MUST_BE_SYMLINK, &["lnk"]),
        (F::MUST_BE_SOCKET, &["sock"]),
        // Combined they mean any of them.
        (F::MUST_BE_REGULAR | F::MUST_BE_SYMLINK, &["lnk", "reg"]),
        (F::MUST_BE_DIRECTORY | F::MUST_BE_SOCKET, &["dir", "sock"]),
    ] {
        // Reading consumes the offset of the descriptor, so take another one each time.
        let entries = readdir_all_at(t.fd(), ".", flags | F::SORT).unwrap();
        let names: Vec<_> = entries.iter().map(|de| de.name.to_str().unwrap()).collect();
        assert_eq!(names, expected, "{flags:?}");
    }
}

/// Directories with a slash at the end, everything else but symlinks without.
fn list_std(p: &std::path::Path, out: &mut Vec<String>) {
    for e in std::fs::read_dir(p).unwrap().map(|e| e.unwrap()) {
        let path = e.path();
        let kind = e.file_type().unwrap();
        if kind.is_dir() {
            out.push(format!("{}/", path.to_string_lossy()));
            list_std(&path, out);
        } else if !kind.is_symlink() {
            out.push(path.to_string_lossy().into_owned());
        }
    }
}

/// Upstream compares with nftw() for /usr/share/man, which not every host has. So this makes a tree.
#[test]
fn same_as_the_standard_library() {
    let t = TempDir::new();
    for d in ["/a/b/c", "/a/d", "/e"] {
        mkdir_p(&t.p(d), 0o755).unwrap();
    }
    for f in ["/a/b/c/1", "/a/b/2", "/a/3", "/e/4", "/5"] {
        touch(&t.p(f)).unwrap();
    }
    symlink("a", t.p("/link")).unwrap();
    let mut roots = vec![t.path.as_str()];
    if std::path::Path::new("/usr/share/man").is_dir() {
        roots.push("/usr/share/man");
    }
    for root in roots {
        let mut expected = Vec::new();
        list_std(root.as_ref(), &mut expected);
        let mut found = Vec::new();
        let mut depth = 0;
        let flags =
            RecurseDirFlags::SORT | RecurseDirFlags::ENSURE_TYPE | RecurseDirFlags::SAME_MOUNT;
        let stopped = recurse_dir_at(
            crate::fd_util::AT_FDCWD,
            Some(root),
            0,
            None,
            flags,
            &mut |event, item| {
                let (path, kind) = (item.path.unwrap(), item.de.unwrap().kind);
                match event {
                    RecurseDirEvent::Entry => {
                        assert!(!matches!(kind, libc::DT_UNKNOWN | libc::DT_DIR));
                        if kind != libc::DT_LNK {
                            found.push(path.to_owned());
                        }
                    }
                    RecurseDirEvent::Enter => {
                        assert_eq!(kind, libc::DT_DIR);
                        found.push(format!("{path}/"));
                        depth += 1;
                    }
                    RecurseDirEvent::Leave => depth -= 1,
                    _ => {}
                }
                Ok(RecurseDirResult::Continue)
            },
        );
        assert_eq!(stopped, Ok(false));
        assert_eq!(depth, 0);
        found.sort();
        expected.sort();
        assert_eq!(found, expected);
    }
}

#[test]
fn what_the_callback_can_ask_for() {
    let t = TempDir::new();
    mkdir_p(&t.p("/a/b"), 0o755).unwrap();
    for f in ["/a/1", "/a/2", "/a/b/3", "/c"] {
        touch(&t.p(f)).unwrap();
    }
    let run = |answer: &dyn Fn(&RecurseDirEvent, &str) -> Result<RecurseDirResult>| {
        let mut seen = Vec::new();
        let r = recurse_dir_at(
            t.fd(),
            Some("."),
            0,
            None,
            RecurseDirFlags::SORT,
            &mut |event, item| {
                let name = item.de.unwrap().name.to_str().unwrap();
                if !matches!(event, RecurseDirEvent::Leave) {
                    seen.push(name.to_owned());
                }
                answer(&event, name)
            },
        );
        (r, seen.join(" "))
    };
    use RecurseDirResult as R;
    let on = |which: &'static str, what| {
        move |_: &RecurseDirEvent, n: &str| Ok(if n == which { what } else { R::Continue })
    };
    assert_eq!(
        run(&|_, _| Ok(R::Continue)),
        (Ok(false), "a 1 2 b 3 c".to_owned())
    );
    assert_eq!(run(&on("a", R::SkipEntry)), (Ok(false), "a c".to_owned()));
    assert_eq!(
        run(&on("1", R::LeaveDirectory)),
        (Ok(false), "a 1 c".to_owned())
    );
    assert_eq!(run(&on("2", R::Stop)), (Ok(true), "a 1 2".to_owned()));
    assert_eq!(
        run(&|_, _| Err(Errno::EUCLEAN)),
        (Err(Errno::EUCLEAN), "a".to_owned())
    );
    assert_eq!(run(&on("1", R::Unlink)).0, Ok(false));
    assert!(!std::fs::exists(t.p("/a/1")).unwrap());
    assert!(std::fs::exists(t.p("/a/2")).unwrap());
}
