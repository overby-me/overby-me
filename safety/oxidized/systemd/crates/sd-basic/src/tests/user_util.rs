use super::*;
use alone::alone;

#[path = "alone.rs"]
mod alone;

#[test]
fn names_of_ids() {
    for name in [uid_to_name, gid_to_name] {
        assert_eq!(name(0), "root");
        assert_eq!(name(0xffff), "65535");
        assert_eq!(name(0xffff_ffff), "4294967295");
    }
    if synthesize_nobody() {
        assert_eq!(uid_to_name(UID_NOBODY), NOBODY_USER_NAME);
        assert_eq!(gid_to_name(GID_NOBODY), NOBODY_GROUP_NAME);
    }
}

#[test]
fn parse_one_uid() {
    for (s, uid) in [
        ("0", 0),
        ("1", 1),
        ("100", 100),
        ("65534", 65534),
        ("65536", 65536),
    ] {
        assert_eq!(parse_uid(s), Ok(uid));
    }
    for s in ["65535", "4294967295"] {
        assert_eq!(parse_uid(s), Err(Errno::ENXIO));
    }
    assert_eq!(parse_uid("01"), Err(Errno::EINVAL));
    assert_eq!(parse_uid("001"), Err(Errno::EINVAL));
    assert_eq!(parse_uid("0x1234"), Err(Errno::EINVAL));
    assert_eq!(parse_uid("0o1234"), Err(Errno::EINVAL));
    assert_eq!(parse_uid("0b1234"), Err(Errno::EINVAL));
    assert_eq!(parse_uid("+1234"), Err(Errno::EINVAL));
    assert_eq!(parse_uid("-1234"), Err(Errno::EINVAL));
    assert_eq!(parse_uid(" 1234"), Err(Errno::EINVAL));
    assert_eq!(parse_uid("01234"), Err(Errno::EINVAL));
    assert_eq!(parse_uid("001234"), Err(Errno::EINVAL));
    assert_eq!(parse_uid("0001234"), Err(Errno::EINVAL));
    assert_eq!(parse_uid("-0"), Err(Errno::EINVAL));
    assert_eq!(parse_uid("+0"), Err(Errno::EINVAL));
    assert_eq!(parse_uid("00"), Err(Errno::EINVAL));
    assert_eq!(parse_uid("000"), Err(Errno::EINVAL));
    assert_eq!(parse_uid("asdsdas"), Err(Errno::EINVAL));
}

#[test]
fn name_is_valid() {
    let valid = |name: &str, flags: &[ValidUserFlags]| {
        valid_user_group_name(
            name,
            flags.iter().fold(ValidUserFlags::empty(), |a, b| a | *b),
        )
    };
    const RELAX: ValidUserFlags = ValidUserFlags::RELAX;
    const ALLOW_NUMERIC: ValidUserFlags = ValidUserFlags::ALLOW_NUMERIC;
    assert!(!valid("", &[RELAX]));
    assert!(!valid("1", &[RELAX]));
    assert!(!valid("65535", &[RELAX]));
    assert!(!valid("-1", &[RELAX]));
    assert!(!valid("foo\nbar", &[RELAX]));
    assert!(!valid("0123456789012345678901234567890123456789", &[RELAX]));
    assert!(!valid("aaa:bbb", &[RELAX, ALLOW_NUMERIC]));
    assert!(!valid(".aaa:bbb", &[RELAX, ALLOW_NUMERIC]));
    assert!(!valid(".", &[RELAX]));
    assert!(!valid("..", &[RELAX]));
    assert!(valid("root", &[RELAX]));
    assert!(valid("lennart", &[RELAX]));
    assert!(valid("LENNART", &[RELAX]));
    assert!(valid("_kkk", &[RELAX]));
    assert!(valid("kkk-", &[RELAX]));
    assert!(valid("kk-k", &[RELAX]));
    assert!(valid("eff.eff", &[RELAX]));
    assert!(valid("eff.", &[RELAX]));
    assert!(valid("-kkk", &[RELAX]));
    assert!(valid("rööt", &[RELAX]));
    assert!(valid(".eff", &[RELAX]));
    assert!(valid(".1", &[RELAX]));
    assert!(valid(".65535", &[RELAX]));
    assert!(valid(".-1", &[RELAX]));
    assert!(valid(".-kkk", &[RELAX]));
    assert!(valid(".rööt", &[RELAX]));
    assert!(valid("...", &[RELAX]));
    assert!(valid("some5", &[RELAX]));
    assert!(valid("5some", &[RELAX]));
    assert!(valid("INNER5NUMBER", &[RELAX]));
    assert!(valid("piff.paff@ad.domain.example", &[RELAX]));
    assert!(valid("Dāvis", &[RELAX]));
    assert!(!valid("", &[]));
    assert!(!valid("1", &[]));
    assert!(!valid("65535", &[]));
    assert!(!valid("-1", &[]));
    assert!(!valid("-kkk", &[]));
    assert!(!valid("rööt", &[]));
    assert!(!valid(".", &[]));
    assert!(!valid(".eff", &[]));
    assert!(!valid("foo\nbar", &[]));
    assert!(!valid("0123456789012345678901234567890123456789", &[]));
    assert!(!valid("aaa:bbb", &[ALLOW_NUMERIC]));
    assert!(!valid(".", &[]));
    assert!(!valid("..", &[]));
    assert!(!valid("...", &[]));
    assert!(!valid(".1", &[]));
    assert!(!valid(".65535", &[]));
    assert!(!valid(".-1", &[]));
    assert!(!valid(".-kkk", &[]));
    assert!(!valid(".rööt", &[]));
    assert!(!valid(".aaa:bbb", &[ALLOW_NUMERIC]));
    assert!(valid("root", &[]));
    assert!(valid("lennart", &[]));
    assert!(valid("LENNART", &[]));
    assert!(valid("_kkk", &[]));
    assert!(valid("kkk-", &[]));
    assert!(valid("kk-k", &[]));
    assert!(!valid("eff.eff", &[]));
    assert!(!valid("eff.", &[]));
    assert!(valid("some5", &[]));
    assert!(!valid("5some", &[]));
    assert!(valid("INNER5NUMBER", &[]));
    assert!(!valid("piff.paff@ad.domain.example", &[]));
    assert!(!valid("Dāvis", &[]));
    assert!(!valid("", &[ALLOW_NUMERIC, RELAX]));
    assert!(valid("0", &[ALLOW_NUMERIC, RELAX]));
    assert!(valid("1", &[ALLOW_NUMERIC, RELAX]));
    assert!(valid("65534", &[ALLOW_NUMERIC, RELAX]));
    assert!(!valid("65535", &[ALLOW_NUMERIC, RELAX]));
    assert!(valid("65536", &[ALLOW_NUMERIC, RELAX]));
    assert!(!valid("-1", &[ALLOW_NUMERIC, RELAX]));
    assert!(!valid("foo\nbar", &[ALLOW_NUMERIC, RELAX]));
    assert!(!valid(
        "0123456789012345678901234567890123456789",
        &[ALLOW_NUMERIC, RELAX]
    ));
    assert!(!valid("aaa:bbb", &[ALLOW_NUMERIC, RELAX]));
    assert!(!valid(".", &[ALLOW_NUMERIC, RELAX]));
    assert!(!valid("..", &[ALLOW_NUMERIC, RELAX]));
    assert!(valid("root", &[ALLOW_NUMERIC, RELAX]));
    assert!(valid("lennart", &[ALLOW_NUMERIC, RELAX]));
    assert!(valid("LENNART", &[ALLOW_NUMERIC, RELAX]));
    assert!(valid("_kkk", &[ALLOW_NUMERIC, RELAX]));
    assert!(valid("kkk-", &[ALLOW_NUMERIC, RELAX]));
    assert!(valid("kk-k", &[ALLOW_NUMERIC, RELAX]));
    assert!(valid("-kkk", &[ALLOW_NUMERIC, RELAX]));
    assert!(valid("rööt", &[ALLOW_NUMERIC, RELAX]));
    assert!(valid(".eff", &[ALLOW_NUMERIC, RELAX]));
    assert!(valid("eff.eff", &[ALLOW_NUMERIC, RELAX]));
    assert!(valid("eff.", &[ALLOW_NUMERIC, RELAX]));
    assert!(valid("...", &[ALLOW_NUMERIC, RELAX]));
    assert!(valid("some5", &[ALLOW_NUMERIC, RELAX]));
    assert!(valid("5some", &[ALLOW_NUMERIC, RELAX]));
    assert!(valid("INNER5NUMBER", &[ALLOW_NUMERIC, RELAX]));
    assert!(valid(
        "piff.paff@ad.domain.example",
        &[ALLOW_NUMERIC, RELAX]
    ));
    assert!(valid("Dāvis", &[ALLOW_NUMERIC, RELAX]));
    assert!(!valid("", &[ALLOW_NUMERIC]));
    assert!(valid("0", &[ALLOW_NUMERIC]));
    assert!(valid("1", &[ALLOW_NUMERIC]));
    assert!(valid("65534", &[ALLOW_NUMERIC]));
    assert!(!valid("65535", &[ALLOW_NUMERIC]));
    assert!(valid("65536", &[ALLOW_NUMERIC]));
    assert!(!valid("-1", &[ALLOW_NUMERIC]));
    assert!(!valid("-kkk", &[ALLOW_NUMERIC]));
    assert!(!valid("rööt", &[ALLOW_NUMERIC]));
    assert!(!valid(".", &[ALLOW_NUMERIC]));
    assert!(!valid("..", &[ALLOW_NUMERIC]));
    assert!(!valid("...", &[ALLOW_NUMERIC]));
    assert!(!valid(".eff", &[ALLOW_NUMERIC]));
    assert!(!valid("eff.eff", &[ALLOW_NUMERIC]));
    assert!(!valid("eff.", &[ALLOW_NUMERIC]));
    assert!(!valid("foo\nbar", &[ALLOW_NUMERIC]));
    assert!(!valid(
        "0123456789012345678901234567890123456789",
        &[ALLOW_NUMERIC]
    ));
    assert!(!valid("aaa:bbb", &[ALLOW_NUMERIC]));
    assert!(valid("root", &[ALLOW_NUMERIC]));
    assert!(valid("lennart", &[ALLOW_NUMERIC]));
    assert!(valid("LENNART", &[ALLOW_NUMERIC]));
    assert!(valid("_kkk", &[ALLOW_NUMERIC]));
    assert!(valid("kkk-", &[ALLOW_NUMERIC]));
    assert!(valid("kk-k", &[ALLOW_NUMERIC]));
    assert!(valid("some5", &[ALLOW_NUMERIC]));
    assert!(!valid("5some", &[ALLOW_NUMERIC]));
    assert!(valid("INNER5NUMBER", &[ALLOW_NUMERIC]));
    assert!(!valid("piff.paff@ad.domain.example", &[ALLOW_NUMERIC]));
    assert!(!valid("Dāvis", &[ALLOW_NUMERIC]));
}

#[test]
fn fields_are_valid() {
    assert!(valid_gecos(""));
    assert!(valid_gecos("test"));
    assert!(valid_gecos("Ümläüt"));
    assert!(!valid_gecos("In\nvalid"));
    assert!(!valid_gecos("In:valid"));
    assert!(!valid_home(""));
    assert!(!valid_home("."));
    assert!(!valid_home("/home/.."));
    assert!(!valid_home("/home/../"));
    assert!(!valid_home("/home\n/foo"));
    assert!(!valid_home("./piep"));
    assert!(!valid_home("piep"));
    assert!(!valid_home("/home/user:lennart"));
    assert!(valid_home("/"));
    assert!(valid_home("/home"));
    assert!(valid_home("/home/foo"));
    assert!(valid_home("/home/foo/"));
    assert!(!valid_shell(""));
    assert!(!valid_shell("."));
    assert!(!valid_shell("/shell/.."));
    assert!(!valid_shell("/shell/../"));
    assert!(!valid_shell("/shell\n/foo"));
    assert!(!valid_shell("./piep"));
    assert!(!valid_shell("piep"));
    assert!(!valid_shell("/shell/user:lennart"));
    assert!(!valid_shell("/"));
    assert!(!valid_shell("/bin/sh/"));
    assert!(valid_shell("/shell"));
    assert!(valid_shell("/shell/foo"));
    assert!(valid_shell("/bin/sh"));
}

#[test]
fn mangle() {
    for (input, expected) in [
        ("", ""),
        ("root", "root"),
        ("wuff\nwuff", "wuff wuff"),
        ("wuff:wuff", "wuff wuff"),
        ("wuff\r\n:wuff", "wuff   wuff"),
        ("\n--wüff-wäff-wöff::", " --wüff-wäff-wöff  "),
    ] {
        assert_eq!(mangle_gecos(input), expected);
        assert!(valid_gecos(&mangle_gecos(input)));
    }
}

#[test]
fn user_creds() {
    let get = |name| get_user_creds(name, UserCredsFlags::empty()).unwrap();
    for name in ["root", "0"] {
        let creds = get(name);
        assert_eq!(
            (creds.username.as_deref(), creds.uid, creds.gid),
            (Some("root"), 0, 0)
        );
        assert_eq!(creds.home.as_deref(), Some("/root"));
        assert!(matches!(
            creds.shell.as_deref(),
            Some(DEFAULT_USER_SHELL | "/bin/sh")
        ));
    }
    if synthesize_nobody() {
        for name in [NOBODY_USER_NAME, "65534"] {
            let creds = get(name);
            assert_eq!(
                (creds.username.as_deref(), creds.uid, creds.gid),
                (Some(NOBODY_USER_NAME), UID_NOBODY, GID_NOBODY)
            );
            assert_eq!(
                (creds.home.as_deref(), creds.shell.as_deref()),
                (Some("/"), Some(NOLOGIN))
            );
            let creds = get_user_creds(name, UserCredsFlags::SUPPRESS_PLACEHOLDER).unwrap();
            assert_eq!((creds.home, creds.shell), (None, None));
        }
    }

    let missing = |flags| get_user_creds("4200000001", flags);
    assert_eq!(missing(UserCredsFlags::empty()), Err(Errno::ESRCH));
    assert_eq!(missing(UserCredsFlags::ALLOW_MISSING), Err(Errno::ESRCH));
    assert_eq!(
        get_user_creds_uid("4200000001", UserCredsFlags::ALLOW_MISSING),
        Ok((None, 4_200_000_001))
    );
    assert_eq!(
        get_user_creds("no-such-user", UserCredsFlags::ALLOW_MISSING),
        Err(Errno::ESRCH)
    );
    assert_eq!(
        get_user_creds("", UserCredsFlags::empty()),
        Err(Errno::EINVAL)
    );

    if let Ok(me) = getpwuid_malloc(getuid()) {
        let creds = get(&me.name);
        assert_eq!(
            (creds.uid, creds.home.as_deref()),
            (getuid(), Some(me.dir.as_str()))
        );
        assert_eq!(get(&getuid().to_string()).username, Some(me.name.clone()));
        assert_eq!(is_this_me(&me.name), Ok(true));
        assert!(
            getgrouplist_malloc(&me.name, me.gid)
                .unwrap()
                .contains(&me.gid)
        );
    }
}

#[test]
fn group_creds() {
    let get = |name| get_group_creds(name, UserCredsFlags::empty());
    for name in ["root", "0"] {
        assert_eq!(get(name), Ok((Some("root".to_owned()), 0)));
    }
    if synthesize_nobody() {
        for name in [NOBODY_GROUP_NAME, "65534"] {
            assert_eq!(
                get(name),
                Ok((Some(NOBODY_GROUP_NAME.to_owned()), GID_NOBODY))
            );
        }
    }
    assert_eq!(get("4200000001"), Err(Errno::ESRCH));
    assert_eq!(
        get_group_creds("4200000001", UserCredsFlags::ALLOW_MISSING),
        Ok((None, 4_200_000_001))
    );
}

#[test]
fn own_groups() {
    assert_eq!(in_gid(nix::unistd::getgid().as_raw()), Ok(true));
    assert_eq!(in_gid(GID_INVALID), Err(Errno::EINVAL));
    getgroups_alloc().unwrap();
}

#[test]
fn merge_gids() {
    let l1 = [5, 10, 15, 20, 25];
    let l2 = [1, 2, 3, 15, 20, 25];
    let l3 = [5, 10, 15, 20, 25, 26, 27];
    let l4 = [25, 26, 20, 15, 5, 27, 10];
    assert_eq!(
        merge_gid_lists(&l2, &l3),
        [1, 2, 3, 15, 20, 25, 5, 10, 26, 27]
    );
    assert_eq!(merge_gid_lists(&[], &l2), l2);
    assert_eq!(merge_gid_lists(&l1, &l1), l1);
    assert_eq!(merge_gid_lists(&l1, &l4), l3);
}

#[test]
fn uid_range() {
    for (s, range) in [
        ("0", (0, 0)),
        ("1", (1, 1)),
        ("2-2", (2, 2)),
        ("4-5", (4, 5)),
    ] {
        assert_eq!(parse_uid_range(s), Ok(range));
    }
    assert_eq!(parse_uid_range(""), Err(Errno::EINVAL));
    assert_eq!(parse_uid_range(" "), Err(Errno::EINVAL));
    assert_eq!(parse_uid_range("x"), Err(Errno::EINVAL));
    assert_eq!(parse_uid_range("7-6"), Err(Errno::EINVAL));
    assert_eq!(parse_uid_range("-1"), Err(Errno::EINVAL));
    assert_eq!(parse_uid_range("01"), Err(Errno::EINVAL));
    assert_eq!(parse_uid_range("001"), Err(Errno::EINVAL));
    assert_eq!(parse_uid_range("+1"), Err(Errno::EINVAL));
    assert_eq!(parse_uid_range("1--1"), Err(Errno::EINVAL));
    assert_eq!(parse_uid_range(" 1"), Err(Errno::EINVAL));
    assert_eq!(parse_uid_range(" 1-2"), Err(Errno::EINVAL));
    assert_eq!(parse_uid_range("1 -2"), Err(Errno::EINVAL));
    assert_eq!(parse_uid_range("1- 2"), Err(Errno::EINVAL));
    assert_eq!(parse_uid_range("1-2 "), Err(Errno::EINVAL));
    assert_eq!(parse_uid_range("01-2"), Err(Errno::EINVAL));
    assert_eq!(parse_uid_range("1-02"), Err(Errno::EINVAL));
    assert_eq!(parse_uid_range("001-2"), Err(Errno::EINVAL));
    assert_eq!(parse_uid_range("1-002"), Err(Errno::EINVAL));
    assert_eq!(parse_uid_range(" 01"), Err(Errno::EINVAL));
}

struct TempFile(String);

impl TempFile {
    fn new(name: &str, contents: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("test-user-util-{name}-{}", std::process::id()));
        std::fs::write(&path, contents).unwrap();
        Self(path.into_os_string().into_string().unwrap())
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn passwd_files() {
    let f = TempFile::new(
        "passwd",
        "testuser1:x:1234:5678:Test User 1:/home/test1:/bin/sh\n\
         # testuser2:x:1:1::/:\n\
         broken\n\
         testuser2:x:5678:9999:Test User 2:/home/test2:/bin/bash\n",
    );
    let files = [f.0.as_str()];
    let user1 = Passwd {
        name: "testuser1".to_owned(),
        passwd: "x".to_owned(),
        uid: 1234,
        gid: 5678,
        gecos: "Test User 1".to_owned(),
        dir: "/home/test1".to_owned(),
        shell: "/bin/sh".to_owned(),
    };
    assert_eq!(
        lookup_pwent_in_files(&files, Some("testuser1"), UID_INVALID).as_ref(),
        Ok(&user1)
    );
    let user2 = lookup_pwent_in_files(&[&f.0, &f.0, &f.0], Some("testuser2"), UID_INVALID).unwrap();
    assert_eq!((user2.uid, user2.shell.as_str()), (5678, "/bin/bash"));
    assert_eq!(
        lookup_pwent_in_files(&files, Some("nosuchuser"), UID_INVALID),
        Err(Errno::ESRCH)
    );
    assert_eq!(
        lookup_pwent_in_files(&files, None, 1234).as_ref(),
        Ok(&user1)
    );
    assert_eq!(
        lookup_pwent_in_files(&files, None, 5678).as_ref(),
        Ok(&user2)
    );
    assert_eq!(
        lookup_pwent_in_files(&files, None, 424_242),
        Err(Errno::ESRCH)
    );
    let missing = "/nonexistent-dir/passwd";
    assert_eq!(
        lookup_pwent_in_files(&[missing, &f.0], Some("testuser1"), UID_INVALID),
        Ok(user1)
    );
    assert_eq!(
        lookup_pwent_in_files(&[missing], Some("testuser1"), UID_INVALID),
        Err(Errno::ESRCH)
    );

    let f2 = TempFile::new("passwd2", "testuser1:x:111:222:First:/h/first:/bin/zsh\n");
    let first = lookup_pwent_in_files(&[&f2.0, &f.0], Some("testuser1"), UID_INVALID).unwrap();
    assert_eq!((first.uid, first.gecos.as_str()), (111, "First"));
}

#[test]
fn group_files() {
    let f = TempFile::new(
        "group",
        "testgroup1:x:100:testuser1,testuser2\n\
         testgroup2:x:200:testuser1\n\
         testgroup3:x:300:\n\
         testgroup4:x:400:root,somebody,testuser1\n",
    );
    let files = [f.0.as_str()];
    let gr = lookup_grent_in_files(&files, Some("testgroup1"), GID_INVALID).unwrap();
    assert_eq!(
        (gr.gid, gr.mem.as_slice()),
        (
            100,
            ["testuser1".to_owned(), "testuser2".to_owned()].as_slice()
        )
    );
    let gr = lookup_grent_in_files(&["/nonexistent-dir/group", &f.0], None, 300).unwrap();
    assert_eq!((gr.name.as_str(), gr.mem.len()), ("testgroup3", 0));
    assert_eq!(
        lookup_grent_in_files(&files, Some("nosuchgroup"), GID_INVALID),
        Err(Errno::ESRCH)
    );
    assert_eq!(
        lookup_grent_in_files(&files, None, 424_242),
        Err(Errno::ESRCH)
    );

    assert_eq!(
        lookup_groups_in_files(&files, "testuser1", 100),
        Ok(vec![100, 200, 400])
    );
    assert_eq!(
        lookup_groups_in_files(&files, "testuser1", 0),
        Ok(vec![0, 100, 200, 400])
    );
    assert_eq!(
        lookup_groups_in_files(&files, "testuser3", 300),
        Ok(vec![300])
    );
}

#[test]
fn records_round_trip() {
    fn check<T: PartialEq + std::fmt::Debug>(
        line: &str,
        get: fn(&mut dyn BufRead) -> Result<Option<T>>,
        put: fn(&T, &mut dyn Write) -> Result,
    ) {
        let record = get(&mut line.as_bytes()).unwrap().unwrap();
        let mut out = Vec::new();
        put(&record, &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), line);
    }
    check(
        "root:x:0:0:Super User:/root:/bin/sh\n",
        fgetpwent_sane,
        putpwent_sane,
    );
    check("wheel:x:10:a,b\n", fgetgrent_sane, putgrent_sane);
    check("root:!*:19000::::::\n", fgetspent_sane, putspent_sane);
    check("joe:$y$x:1:2:3:4:5:6:7\n", fgetspent_sane, putspent_sane);
    check("wheel:!:a:b,c\n", fgetsgent_sane, putsgent_sane);
    let evil = Passwd {
        gecos: "a:b".to_owned(),
        ..Passwd::default()
    };
    assert_eq!(putpwent_sane(&evil, &mut Vec::new()), Err(Errno::EINVAL));
}

#[test]
fn lock_and_shell_below_a_root() {
    // A child that another test forks meanwhile would hold on to the lock until it executes.
    if !alone(module_path!(), "lock_and_shell_below_a_root") {
        return;
    }
    let root = crate::tmpfile_util::mkdtemp_malloc(None).unwrap();
    let lock = take_etc_passwd_lock(Some(&root)).unwrap();
    let path = format!("{root}{ETC_PASSWD_LOCK_PATH}");
    let other = std::fs::File::open(&path).unwrap();
    assert_eq!(
        unposix_lock(other.as_fd(), libc::LOCK_SH | libc::LOCK_NB),
        Err(Errno::EAGAIN)
    );
    drop(lock);
    unposix_lock(other.as_fd(), libc::LOCK_SH | libc::LOCK_NB).unwrap();

    assert_eq!(default_root_shell(Some(&root)), "/bin/sh");
    std::fs::create_dir(format!("{root}/bin")).unwrap();
    std::fs::write(format!("{root}/bin/bash"), "").unwrap();
    assert_eq!(default_root_shell(Some(&root)), DEFAULT_USER_SHELL);
    std::fs::remove_dir_all(root).unwrap();
}

/// Rust takes these characters for valid UTF-8, upstream does not.
#[test]
fn noncharacters_are_refused() {
    for c in ['\u{fffe}', '\u{ffff}', '\u{1fffe}', '\u{fdd0}'] {
        assert!(!valid_user_group_name(
            &format!("a{c}b"),
            ValidUserFlags::RELAX
        ));
        assert!(!valid_gecos(&format!("a{c}b")));
        assert!(!valid_home(&format!("/home/a{c}b")));
    }
    assert!(valid_user_group_name("a\u{fffd}b", ValidUserFlags::RELAX));
}

/// What glibc does with entries for NIS.
#[test]
fn nis_entries() {
    let mut f = &b"+\nroot:x:0:0::/:\n:\n-foo::::::/bin/sh\nbad::::::\n"[..];
    let mut out = Vec::new();
    while let Some(pw) = fgetpwent_sane(&mut f).unwrap() {
        putpwent_sane(&pw, &mut out).unwrap();
    }
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "+::::::\nroot:x:0:0::/:\n-foo::::::/bin/sh\n"
    );

    let mut f = &b"+:::\n-bar:x::a,b\nfoo::5:\n"[..];
    let mut out = Vec::new();
    while let Some(gr) = fgetgrent_sane(&mut f).unwrap() {
        putgrent_sane(&gr, &mut out).unwrap();
    }
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "+:::\n-bar:x::a,b\nfoo::5:\n"
    );
}
