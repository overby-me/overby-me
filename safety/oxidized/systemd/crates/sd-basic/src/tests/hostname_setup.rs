use super::*;
use crate::tmpfile_util::mkdtemp_malloc;

#[path = "in_child.rs"]
mod in_child;
use in_child::in_child_of;

/// Only for child processes without other threads.
fn setenv(name: &str, value: &str) {
    // SAFETY: up to the caller.
    unsafe { std::env::set_var(name, value) };
}

/// Runs the test in a process of its own, where no configuration of the host has an influence.
fn isolated<F: FnOnce(&str)>(f: F) {
    in_child_of(std::any::type_name::<F>(), || {
        let d = mkdtemp_malloc(None).unwrap();
        setenv("SYSTEMD_ETC_HOSTNAME", &format!("{d}/no-such-file"));
        setenv(
            "SYSTEMD_RUN_DEFAULT_HOSTNAME_PATH",
            &format!("{d}/no-such-file"),
        );
        setenv("SYSTEMD_PROC_CMDLINE", "");
        f(&d);
        std::fs::remove_dir_all(d).unwrap();
    });
}

/// `?` stands for any character.
fn matches(pattern: &str, s: &str) -> bool {
    pattern.len() == s.len()
        && pattern
            .bytes()
            .zip(s.bytes())
            .all(|(p, c)| p == b'?' || p == c)
}

#[test]
fn etc_hostname_contents() {
    isolated(|d| {
        let path = format!("{d}/hostname");
        let read = |contents: &str, substitute| {
            std::fs::write(&path, contents).unwrap();
            read_etc_hostname(Some(&path), substitute)
        };
        for (contents, name) in [
            ("foo", "foo"),
            ("# comment\nfoo", "foo"),
            ("# comment\n\n foo ", "foo"),
            ("!foo/bar.com", "foobar.com"),
            ("foo????????x??????????u", "foo????????x??????????u"),
        ] {
            assert_eq!(read(contents, false).as_deref(), Ok(name));
        }
        if sd_id128_get_machine().is_ok() {
            let pattern = "foo????????x??????????u";
            let name = read(pattern, true).unwrap();
            assert!(!name.contains('?') && matches(pattern, &name), "{name}");
            assert!(hostname_is_valid(&name, ValidHostnameFlags::empty()));
        }
        assert_eq!(read("# nothing here\n", false), Err(Errno::ENOENT));
        assert_eq!(read("..", false), Err(Errno::EBADMSG));
        assert_eq!(read_etc_hostname(None, false), Err(Errno::ENOENT));
    });
}

#[test]
fn wildcards() {
    assert_eq!(hostname_substitute_wildcards("").as_deref(), Ok(""));
    assert_eq!(
        hostname_substitute_wildcards("hogehoge").as_deref(),
        Ok("hogehoge")
    );
    if sd_id128_get_machine().is_err() {
        return;
    }
    let pattern = "hoge??hoge??foo????????????????????";
    let name = hostname_substitute_wildcards(pattern).unwrap();
    assert!(
        matches(pattern, &name) && hostname_is_valid(&name, ValidHostnameFlags::empty()),
        "{name}"
    );

    isolated(|d| {
        std::fs::write(format!("{d}/1"), "happy\nsad\n# comment\n\njolly\n").unwrap();
        std::fs::write(format!("{d}/2"), "octopus\nfalcon\nINVALID_WORD!\nbadger\n").unwrap();
        setenv("SYSTEMD_HOSTNAME_WORDLIST_PATH", d);
        let a = hostname_substitute_wildcards("$-$").unwrap();
        let (first, second) = a.split_once('-').unwrap();
        assert!(
            ["happy", "sad", "jolly"].contains(&first)
                && ["octopus", "falcon", "badger"].contains(&second)
        );
        assert_eq!(hostname_substitute_wildcards("$-$"), Ok(a));
        assert_eq!(hostname_substitute_wildcards("$-$-$"), Err(Errno::ENOENT));

        // Every word is found, and equally often.
        let mut count = std::collections::BTreeMap::new();
        for i in 0..3000u16 {
            let mut mid = Id128::NULL;
            mid.bytes[..2].copy_from_slice(&i.to_ne_bytes());
            *count
                .entry(hostname_pick_word(mid, 1).unwrap())
                .or_insert(0) += 1;
        }
        assert_eq!(count.len(), 3);
        assert!(count.values().all(|n| (850..1150).contains(n)), "{count:?}");
        std::fs::write(format!("{d}/1"), "# only\n# comments\n").unwrap();
        assert_eq!(hostname_pick_word(Id128::ALLF, 1), Err(Errno::ENOENT));
        std::fs::write(format!("{d}/1"), format!("#{}\nlast", "x".repeat(100_000))).unwrap();
        assert_eq!(hostname_pick_word(Id128::ALLF, 1).as_deref(), Ok("last"));
    });
}

#[test]
fn shorten() {
    let one = |s: &str, expected: Result<(&str, bool)>| {
        assert_eq!(
            shorten_overlong(s),
            expected.map(|(h, b)| (h.to_owned(), b)),
            "{s}"
        );
    };
    one("foo.bar", Ok(("foo.bar", false)));
    let label = "x".repeat(60);
    one(&format!("{label}.example.com"), Ok((&label, true)));
    one(&"x".repeat(70), Ok((&"x".repeat(64), true)));
    one("a_b.c", Err(Errno::EDOM));
}

#[test]
fn setup_without_effect() {
    isolated(|d| {
        hostname_setup(false).unwrap();
        // The word list is missing, so the name on the kernel command line is ignored.
        setenv("SYSTEMD_PROC_CMDLINE", "systemd.hostname=$-????");
        setenv("SYSTEMD_HOSTNAME_WORDLIST_PATH", d);
        assert_eq!(acquire_hostname_from_cmdline(), Err(Errno::ENOENT));
        hostname_setup(false).unwrap();
        if sd_id128_get_machine().is_ok() {
            std::fs::write(format!("{d}/1"), "happy\nsad\n").unwrap();
            let (name, source) = choose_hostname();
            assert!(
                matches("happy-????", &name) || matches("sad-????", &name),
                "{name}"
            );
            assert_eq!(source, Some(HostnameSource::Transient));
        }
        setenv("SYSTEMD_PROC_CMDLINE", "systemd.hostname=a_b");
        assert_eq!(acquire_hostname_from_cmdline(), Err(Errno::EBADMSG));
    });
}

/// Needs a UTS namespace, and gets it from a user namespace if we are not root.
#[test]
fn default_is_derived_again() {
    isolated(|d| {
        // SAFETY: plain system calls.
        let unshared = unsafe {
            libc::unshare(libc::CLONE_NEWUTS) == 0
                || libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWUTS) == 0
        };
        if !unshared || sd_id128_get_machine().is_err() {
            return;
        }
        let hint = format!("{d}/default-hostname");
        setenv("SYSTEMD_RUN_DEFAULT_HOSTNAME_PATH", &hint);
        setenv("SYSTEMD_DEFAULT_HOSTNAME", "test-????");
        let setup_from = |name: &str| {
            if sethostname_idempotent(name) == Err(Errno::EPERM) {
                return None;
            }
            hostname_setup(true).unwrap();
            Some(gethostname_malloc())
        };

        // Nobody remembered a default, so the name is somebody else's.
        match setup_from("no-hint") {
            None => return,
            Some(h) => assert_eq!(h, "no-hint"),
        }
        std::fs::write(&hint, "some-other-name").unwrap();
        assert_eq!(setup_from("stale-hint").as_deref(), Some("stale-hint"));
        std::fs::write(&hint, "ours-dead").unwrap();
        let h = setup_from("ours-dead").unwrap();
        assert!(matches("test-????", &h), "{h}");
        assert_eq!(read_one_line_file(&hint), Ok(h));
        // Without a word list the name stays.
        std::fs::write(&hint, "ours-nolist").unwrap();
        setenv("SYSTEMD_DEFAULT_HOSTNAME", "test-$");
        setenv("SYSTEMD_HOSTNAME_WORDLIST_PATH", d);
        assert_eq!(setup_from("ours-nolist").as_deref(), Some("ours-nolist"));
        assert_eq!(get_default_hostname_or_fallback(), FALLBACK_HOSTNAME);

        // And the name in the namespace of another process.
        sethostname_idempotent("hogehoge.example.com").unwrap();
        let me = crate::pidref::pidref_set_self().unwrap();
        assert_eq!(
            pidref_gethostname_full(&me, GetHostnameFlags::empty()).as_deref(),
            Ok("hogehoge.example.com")
        );
        assert_eq!(
            pidref_gethostname_full(&me, GetHostnameFlags::SHORT).as_deref(),
            Ok("hogehoge")
        );
        match crate::pidref::pidref_set_parent().and_then(|p| pidref_gethostname_full(&p, ANY)) {
            Ok(h) => assert_ne!(h, "hogehoge.example.com"),
            Err(e) => assert!(matches!(e, Errno::EPERM | Errno::EACCES), "{e}"),
        }
    });
}

#[test]
fn this_system() {
    assert!(hostname_is_valid(
        FALLBACK_HOSTNAME,
        ValidHostnameFlags::empty()
    ));
    assert!(hostname_is_valid(
        &get_default_hostname_raw(),
        HOSTNAME_WILDCARDS
    ));
    assert!(hostname_is_valid(
        &get_default_hostname_or_fallback(),
        ValidHostnameFlags::empty()
    ));
    assert!(gethostname_malloc().starts_with(&gethostname_short_malloc()));
    match get_pretty() {
        Ok(name) => assert!(!name.is_empty()),
        Err(e) => assert!(matches!(e, Errno::ENXIO | Errno::ENOENT), "{e}"),
    }
}

fn get_pretty() -> Result<String> {
    crate::hostname_util::get_pretty_hostname()
}
