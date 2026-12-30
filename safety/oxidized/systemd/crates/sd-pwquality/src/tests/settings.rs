use super::*;
use fuzz_harness::Target;

fn parse(text: &str) -> (Settings, Result) {
    let mut settings = Settings::default();
    let r = settings.parse(text.as_bytes());
    (settings, r)
}

#[test]
fn lines() {
    let line = |s: &'static str| split_line(s.as_bytes()).map(|(n, v)| (n, v));
    for (text, name, value) in [
        ("a=b\n", "a", "b"),
        ("  a = b c  # d", "a", "b c"),
        ("a b", "a", "b"),
        ("a\t=b", "a", "b"),
        ("a==b", "a", "=b"),
        ("a = = b", "a", "= b"),
        ("a", "a", ""),
        ("a = # b", "a", ""),
        ("= b", "", "b"),
    ] {
        assert_eq!(
            line(text),
            Some((name.as_bytes(), value.as_bytes())),
            "{text}"
        );
    }
    for text in ["", "\n", " \t\n", "# a = b", "  # a"] {
        assert_eq!(line(text), None, "{text}");
    }
}

#[test]
fn values() {
    let (settings, r) = parse("minlen = 3\nMinClass=9\ndcredit -2\n\nbadwords = foo Bar\nretry=x");
    // What comes before a mistake counts.
    assert_eq!(r, Err(Error::Integer("retry".into())));
    let expected = Settings {
        min_length: BASE_MIN_LENGTH,
        min_class: NUM_CLASSES,
        dig_credit: -2,
        bad_words: b"foo Bar".to_vec(),
        ..Settings::default()
    };
    assert_eq!(settings, expected);

    assert_eq!(parse("Foo = 1").1, Err(Error::UnknownSetting("Foo".into())));
    for bad in [
        "",
        "x",
        "1x",
        "0x10",
        "2147483647",
        "-2147483648",
        "99999999999999999999",
    ] {
        let r = parse(&format!("difok={bad}")).1;
        assert_eq!(r, Err(Error::Integer("difok".into())), "{bad}");
    }
    for good in ["+5", "-5", "2147483646"] {
        assert_eq!(parse(&format!("difok={good}")).1, Ok(()), "{good}");
    }
    assert_eq!(
        parse("enforce_for_root\nlocal_users_only = whatever").1,
        Ok(())
    );
}

#[test]
fn long_lines() {
    let line = |len: usize, end: &str| format!("badwords={}{end}", "x".repeat(len - 9 - end.len()));
    assert_eq!(parse(&line(1023, "\n")).1, Ok(()));
    assert_eq!(parse(&line(1022, "")).1, Ok(()));
    for text in [line(1023, ""), line(1024, "\n"), "a\0b\n".into()] {
        assert_eq!(parse(&text).1, Err(Error::CfgfileMalformed));
    }
}

#[test]
fn files() {
    let dir = sd_basic::tmpfile_util::mkdtemp_malloc(None).unwrap();
    let path = format!("{dir}/pwq.conf");
    let read = || {
        let mut settings = Settings::default();
        let r = settings.read_config(Some(&path));
        (settings.min_length, settings.min_class, r)
    };
    assert_eq!(read(), (8, 0, Err(Error::CfgfileOpen)));

    std::fs::create_dir(format!("{path}.d")).unwrap();
    for (name, text) in [
        ("10.conf", "minlen=10\nminclass=1"),
        ("20.conf", "minlen=20"),
        ("30.conf.conf", "minlen=30"),
        ("40.conf~", "minlen=40"),
    ] {
        std::fs::write(format!("{path}.d/{name}"), text).unwrap();
    }
    assert_eq!(read(), (20, 1, Err(Error::CfgfileOpen)));
    std::fs::write(&path, "minlen=12").unwrap();
    assert_eq!(read(), (12, 1, Ok(())));
    // The files after a mistake are not read.
    std::fs::write(format!("{path}.d/15.conf"), "x=1").unwrap();
    assert_eq!(read(), (10, 1, Err(Error::UnknownSetting("x".into()))));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Damaged configurations, see `fuzz-harness`.
#[test]
#[ignore = "takes long"]
fn fuzz_pwquality_conf() {
    Target::without_corpus("fuzz-pwquality-conf")
        .seeds([
            "# comment\ndifok = 5\nminlen = 9\nminclass = 2\n",
            "dcredit = -1\nucredit = 1\nlcredit=2\nocredit = -2147483647\n",
            "maxrepeat = 3\nmaxclassrepeat = 2\nmaxsequence = 4\ngecoscheck = 1\n",
            "usercheck = 1\nusersubstr = 3\nenforcing = 1\nbadwords = tea coffee\ndictpath = /nowhere\n",
        ])
        .run(|data| {
            let mut settings = Settings::default();
            let _ = settings.parse(data);
            // The dictionary may be any file.
            settings.disable_dict_check();
            for password in ["", "coffee", "Tr0ub4dor&3 is well known"] {
                let _ = settings.check(password.as_bytes(), Some(b"Tr0ub4dor&2"), None);
            }
        });
}
