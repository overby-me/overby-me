use super::*;
use crate::fd_util::AT_FDCWD;
use crate::fs_util::touch;
use crate::mkdir::mkdir_p;
use crate::rm_rf::{RemoveFlags, rm_rf};
use crate::tmpfile_util::mkdtemp_open;
use nix::sched::{CloneFlags, unshare};
use std::os::unix::fs::symlink;

struct TempDir(String);

impl TempDir {
    fn open() -> (OwnedFd, Self) {
        let (fd, path) = mkdtemp_open(Some("/tmp/test-conf-files-XXXXXX"), OFlag::O_PATH).unwrap();
        (fd, Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = rm_rf(&self.0, RemoveFlags::ROOT | RemoveFlags::PHYSICAL);
    }
}

fn paths(prefix: &str, names: &[&str]) -> Vec<String> {
    names.iter().map(|n| format!("{prefix}{n}")).collect()
}

#[test]
fn conf_files_list_test() {
    // Only this thread changes its directory.
    unshare(CloneFlags::CLONE_FS).unwrap();
    nix::unistd::chdir("/tmp").unwrap();

    let (tfd, t) = TempDir::open();
    let (_, t2) = TempDir::open();
    let tfd = tfd.as_fd();
    let (t, t2) = (t.0.as_str(), t2.0.as_str());
    let write = |path: String, data: &str| std::fs::write(path, data).unwrap();
    for d in ["dir1", "dir2", "dir3"] {
        mkdir_p(&format!("{t}/{d}"), 0o755).unwrap();
    }
    for p in paths(&format!("{t}/dir1/"), &["a.conf", "b.conf", "c.foo"]) {
        write(p, "foobar");
    }
    // The second one leads to /dev/null only below the root directory.
    symlink("/dev/null", format!("{t}/dir1/m.conf")).unwrap();
    symlink("../dev/null", format!("{t}/dir1/mm.conf")).unwrap();
    for p in paths(
        &format!("{t}/dir2/"),
        &["a.conf", "aa.conf", "m.conf", "mm.conf"],
    ) {
        write(p, "hogehoge");
    }
    for kind in ["absolute", "relative"] {
        for what in ["empty", "non-empty"] {
            let data = if what == "empty" { "" } else { "x" };
            write(format!("{t2}/{kind}-{what}.real"), data);
            write(format!("{t}/{kind}-{what}-for-root.real"), data);
            let up = if kind == "absolute" { "" } else { "../../.." };
            symlink(
                format!("{up}{t2}/{kind}-{what}.real"),
                format!("{t}/dir3/{kind}-{what}.conf"),
            )
            .unwrap();
            let up = if kind == "absolute" {
                ""
            } else {
                "../../../.."
            };
            let link = format!("{t}/dir3/{kind}-{what}-for-root.conf");
            symlink(format!("{up}/{kind}-{what}-for-root.real"), link).unwrap();
        }
    }
    touch(&format!("{t}/dir1/.hidden.conf")).unwrap();

    let masked = F::FILTER_MASKED;
    let [dir1, dir2, dir3] = ["dir1/", "dir2/", "dir3/"].map(|d| format!("{t}/{d}"));
    let relative1 = dir1.strip_prefix("/tmp/").unwrap();

    // All ways to name the same directory: the root, the directory, the prefix of the result.
    let ways = |dir: &str| {
        let d = format!("{t}/{dir}/");
        [
            (None, d.clone(), d.clone()),
            (Some("/"), d.clone(), d.clone()),
            (Some("///../../././//"), d.clone(), d.clone()),
            (Some(t), format!("/{dir}/"), d.clone()),
            (Some(t), dir.to_owned(), d),
        ]
    };
    for (suffix, names) in [
        (None, &["a.conf", "b.conf", "c.foo"][..]),
        (Some(".conf"), &["a.conf", "b.conf"]),
    ] {
        for (root, dir, prefix) in ways("dir1") {
            assert_eq!(
                conf_files_list(suffix, root, masked, &dir).unwrap(),
                paths(&prefix, names)
            );
        }
        for root in [None, Some("/"), Some("///../../././//")] {
            assert_eq!(
                conf_files_list(suffix, root, masked, relative1).unwrap(),
                paths(&dir1, names)
            );
        }
        for (fd, dir, prefix) in [
            (AT_FDCWD, dir1.as_str(), dir1.as_str()),
            (AT_FDCWD, relative1, relative1),
            (tfd, "/dir1/", "dir1/"),
            (tfd, "dir1", "dir1/"),
        ] {
            assert_eq!(
                conf_files_list_at(suffix, fd, masked, dir).unwrap(),
                paths(prefix, names)
            );
        }
    }

    // Two directories. mm.conf is only masked below the root.
    let two = [dir1.as_str(), dir2.as_str()];
    let below = ["/dir1/", "/dir2/"];
    let conf = Some(".conf");
    let in_two = |a: &str, b: &str, names: &[(u8, &str)]| -> Vec<String> {
        names
            .iter()
            .map(|(d, n)| format!("{}{n}", if *d == 1 { a } else { b }))
            .collect()
    };
    let all = [(1, "a.conf"), (2, "aa.conf"), (1, "b.conf"), (2, "mm.conf")];
    assert_eq!(
        conf_files_list_strv(conf, None, masked, &two).unwrap(),
        in_two(&dir1, &dir2, &all)
    );
    assert_eq!(
        conf_files_list_strv(conf, Some(t), masked, &below).unwrap(),
        in_two(&dir1, &dir2, &all[..3])
    );
    assert_eq!(
        conf_files_list_strv_at(conf, AT_FDCWD, masked, &two).unwrap(),
        in_two(&dir1, &dir2, &all)
    );
    assert_eq!(
        conf_files_list_strv_at(conf, tfd, masked, &below).unwrap(),
        in_two("dir1/", "dir2/", &all[..3])
    );
    let basename = masked | F::BASENAME;
    let names = ["a.conf", "aa.conf", "b.conf", "mm.conf"];
    assert_eq!(
        conf_files_list_strv(conf, None, basename, &two).unwrap(),
        names
    );
    assert_eq!(
        conf_files_list_strv(conf, Some(t), basename, &below).unwrap(),
        names[..3]
    );
    assert_eq!(
        conf_files_list_strv_at(conf, AT_FDCWD, basename, &two).unwrap(),
        names
    );
    assert_eq!(
        conf_files_list_strv_at(conf, tfd, basename, &below).unwrap(),
        names[..3]
    );
    let truncated = conf_files_list_strv(conf, None, basename | F::TRUNCATE_SUFFIX, &two).unwrap();
    assert_eq!(truncated, ["a", "aa", "b", "mm"]);

    // Symlinks to empty files. The ones for the other kind of root dangle.
    for (flags, empty_too) in [
        (F::FILTER_MASKED, false),
        (F::FILTER_MASKED_BY_EMPTY, false),
        (F::FILTER_MASKED_BY_SYMLINK, true),
        (F::REGULAR, true),
    ] {
        let expected = |prefix: &str, suffix: &str| -> Vec<String> {
            [
                "absolute-empty",
                "absolute-non-empty",
                "relative-empty",
                "relative-non-empty",
            ]
            .iter()
            .filter(|n| empty_too || n.contains("non-empty"))
            .map(|n| format!("{prefix}{n}{suffix}.conf"))
            .collect()
        };
        let for_root = "-for-root";
        assert_eq!(
            conf_files_list(None, None, flags, &dir3).unwrap(),
            expected(&dir3, "")
        );
        assert_eq!(
            conf_files_list(None, Some(t), flags, "/dir3/").unwrap(),
            expected(&dir3, for_root)
        );
        assert_eq!(
            conf_files_list_at(None, AT_FDCWD, flags, &dir3).unwrap(),
            expected(&dir3, "")
        );
        assert_eq!(
            conf_files_list_at(None, tfd, flags, "/dir3/").unwrap(),
            expected("dir3/", for_root)
        );
    }
}

#[test]
fn conf_files_list_with_replacement_test() {
    let (_, t) = TempDir::open();
    let t = t.0.as_str();
    for f in ["dir1/a.conf", "dir1/b.conf", "dir2/a.conf", "dir2/aa.conf"] {
        let p = format!("{t}/{f}");
        crate::mkdir::mkdir_parents(&p, 0o755).unwrap();
        std::fs::write(&p, "x").unwrap();
    }
    let host_dirs = [format!("{t}/dir1/"), format!("{t}/dir2/")];
    let below_dirs = ["/dir1/".to_owned(), "/dir2/".to_owned()];

    let default = ["/dir1/a.conf", "/dir2/aa.conf", "/dir1/b.conf"];
    for (replacement, expected, used) in [
        ("/dir1/a.conf", &default[..], true),
        (
            "/dir1/aa.conf",
            &["/dir1/a.conf", "/dir1/aa.conf", "/dir1/b.conf"],
            true,
        ),
        ("/dir2/a.conf", &default, false),
        ("/dir4/a.conf", &default, false),
        (
            "/dir4/x.conf",
            &[
                "/dir1/a.conf",
                "/dir2/aa.conf",
                "/dir1/b.conf",
                "/dir4/x.conf",
            ],
            true,
        ),
    ] {
        let full = format!("{t}{replacement}");
        for (root, dirs, r) in [
            (None, &host_dirs, full.as_str()),
            (Some(t), &below_dirs, replacement),
        ] {
            let (files, inserted) = conf_files_list_with_replacement(root, dirs, Some(r)).unwrap();
            assert_eq!(files, paths(t, expected), "{r}");
            assert_eq!(inserted, used.then(|| full.clone()), "{r}");
        }
    }
}

#[test]
fn conf_file_fields() {
    let (_, t) = TempDir::open();
    let t = t.0.as_str();
    mkdir_p(&format!("{t}/real"), 0o755).unwrap();
    std::fs::write(format!("{t}/real/target"), "x").unwrap();
    symlink("target", format!("{t}/real/a.conf")).unwrap();
    symlink("real", format!("{t}/link")).unwrap();

    let c = conf_file_new("/link/a.conf", Some(t), F::REGULAR).unwrap();
    assert_eq!(c.filename, "a.conf");
    assert_eq!(c.original_path, format!("{t}/link/a.conf"));
    assert_eq!(c.result, format!("{t}/real/a.conf"));
    assert_eq!(c.resolved_path, format!("{t}/real/target"));
    assert_eq!(c.st.unwrap().st_size, 1);
    assert!(c.fd.is_some());

    let c = conf_file_new(&format!("{t}/link/a.conf"), None, F::REGULAR).unwrap();
    assert_eq!(c.result, format!("{t}/real/a.conf"));
    let missing = conf_file_new(&format!("{t}/link/b.conf"), None, F::empty()).unwrap();
    assert!(missing.fd.is_none() && missing.st.is_none());
    assert_eq!(
        conf_file_new(&format!("{t}/real"), None, F::REGULAR).map(drop),
        Err(Errno::EISDIR)
    );
    assert_eq!(
        conf_file_new(&format!("{t}/real/target"), None, F::EXECUTABLE).map(drop),
        Err(Errno::ENOEXEC)
    );
}

#[test]
fn conf_file_read_test() {
    let (_, t) = TempDir::open();
    let path = format!("{}/x.conf", t.0);
    std::fs::write(&path, "# comment\n\n a=1 \nbad\nc=3\n").unwrap();

    let mut seen = Vec::new();
    let mut invalid = false;
    let mut parse = |_: &str, line: u32, s: &str, invalid: Option<&mut bool>| {
        if s == "bad" {
            if let Some(invalid) = invalid {
                *invalid = true;
            }
            return Err(Errno::EBADMSG);
        }
        seen.push((line, s.to_owned()));
        Ok(())
    };
    assert_eq!(
        conf_file_read(None, &[], &path, &mut parse, false, Some(&mut invalid)),
        Ok(true)
    );
    assert!(invalid);
    assert_eq!(
        conf_file_read(None, &[], &path, &mut parse, false, None),
        Err(Errno::EBADMSG)
    );
    let dirs = [t.0.clone()];
    assert_eq!(
        conf_file_read(None, &dirs, "missing.conf", &mut parse, true, None),
        Ok(false)
    );
    assert_eq!(
        conf_file_read(None, &dirs, "missing.conf", &mut parse, false, None),
        Err(Errno::ENOENT)
    );
    let once = [(3, "a=1".to_owned()), (5, "c=3".to_owned())];
    assert_eq!(seen, [once.clone(), once].concat());
}
