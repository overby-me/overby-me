use super::*;

fn u(s: &str) -> CString16 {
    xstr8_to_16(s.as_bytes())
}

fn parse(content: &str) -> Option<BootEntry> {
    let origin = || Some(u("http://host/dir/disk.img"));
    boot_entry_parse_type1(
        content.as_bytes(),
        u("x"),
        origin,
        Some(u!("\\EFI\\us.efi")),
    )
}

#[test]
fn type1() {
    let e = parse(
        "title  A title \nsort-key s\nversion 1\nmachine-id m\nlinux /a//k\ninitrd /i1\ninitrd i2\noptions a \"b\"\n\
         options c\ndevicetree /d\nextra /e.cred\nprofile 7\narchitecture X64\n# comment 1\nunknown x\n",
    )
    .unwrap();
    assert_eq!(e.kind, LoaderType::Linux);
    assert_eq!(e.title, Some(u("A title")));
    assert_eq!(e.sort_key, Some(u("s")));
    assert_eq!(e.version, Some(u("1")));
    assert_eq!(e.machine_id, Some(u("m")));
    assert_eq!(e.loader, Some(u("\\a\\k")));
    assert_eq!(e.initrd, [u("\\i1"), u("i2")]);
    assert_eq!(e.options, Some(u("a \"b\" c")));
    assert_eq!(e.devicetree, Some(u("\\d")));
    assert_eq!(e.extras, [u("\\e.cred")]);
    assert_eq!((e.profile, e.key), (7, b'l'.into()));
}

#[test]
fn type1_kinds() {
    let kind = |s: &str| parse(s).map(|e| e.kind);
    assert_eq!(kind("efi /a\n"), Some(LoaderType::Efi));
    assert_eq!(kind("uki /a\nuki /b\n"), Some(LoaderType::Uki));
    assert_eq!(kind("uki-url http://x/y\n"), Some(LoaderType::UkiUrl));
    // Two kinds, none, ourselves, another architecture
    assert_eq!(kind("linux /a\nefi /b\n"), None);
    assert_eq!(kind("title x\n"), None);
    assert_eq!(kind("efi /efi/US.efi\n"), None);
    assert_eq!(kind("linux /a\narchitecture aa64\n"), None);
    // Upstream leaves the colon in.
    let url = |s: &str| parse(s).unwrap().url;
    assert_eq!(url("uki-url http://x/y\n"), Some(u("http://x/y")));
    assert_eq!(
        url("uki-url :foo.efi\n"),
        Some(u("http://host/dir//:foo.efi"))
    );
    let e = boot_entry_parse_type1(b"uki-url :foo\n", u("x"), || None, None);
    assert!(e.is_none(), "relative to nothing");
}

#[test]
fn tries() {
    let run = |file: &str, suffix| {
        boot_entry_parse_tries(u!("\\dir"), &u(file), suffix)
            .map(|(id, t)| (id.to_string(), t.left, t.done, t.next_name.to_string()))
    };
    for (file, id, left, done, next) in [
        ("foobar+3.efi", "foobar.efi", 3, 0, "foobar+2-1.efi"),
        ("foobar+2-1.EFI", "foobar.efi", 2, 1, "foobar+1-2.efi"),
        ("foobar+0-3.efi", "foobar.efi", 0, 3, "foobar+0-4.efi"),
        ("a+b+1.efi", "a+b.efi", 1, 0, "a+b+0-1.efi"),
        ("+1.efi", ".efi", 1, 0, "+0-1.efi"),
        (
            "x+2147483647-2147483647.efi",
            "x.efi",
            i32::MAX as u32,
            i32::MAX as u32,
            "x+2147483646-2147483647.efi",
        ),
    ] {
        assert_eq!(
            run(file, u!(".efi")),
            Some((id.into(), left, done, next.into())),
            "{file}"
        );
    }
    for file in [
        "foobar.efi",
        "foobar+.efi",
        "foobar+3-.efi",
        "foobar+3-1-1.efi",
        "foobar+3x.efi",
        "foobar+3.conf",
        "foobar+3",
        "foobar+2147483648.efi",
        "foobar+1-2147483648.efi",
        "foobar+1+x.efi",
    ] {
        assert_eq!(run(file, u!(".efi")), None, "{file}");
    }
}

/// `id` with a sort key, a version, a machine ID, tries, and a profile
fn entry(
    id: &str,
    sort_key: &str,
    version: &str,
    machine_id: &str,
    tries: Option<(u32, u32)>,
    profile: u32,
) -> BootEntry {
    let text = |s: &str| (!s.is_empty()).then(|| u(s));
    let mut e = BootEntry::new(LoaderType::Linux, u(id), |_, _, _| Ok(()));
    e.sort_key = text(sort_key);
    e.version = text(version);
    e.machine_id = text(machine_id);
    e.profile = profile;
    if profile > 0 {
        e.id_without_profile = Some(u(id));
        e.id = u(&format!("{id}@{profile}"));
    }
    e.tries = tries.map(|(left, done)| Tries {
        left,
        done,
        directory: u(""),
        current_name: u(""),
        next_name: u(""),
    });
    e
}

#[test]
fn order() {
    let sorted = [
        entry("1", "a", "", "", None, 0),
        entry("2", "b", "10", "", None, 0),
        entry("3", "b", "9", "", None, 0),
        entry("4", "b", "9", "m1", None, 0),
        entry("5", "b", "10", "m2", None, 0),
        // A higher ID comes first.
        entry("7", "c", "1", "", None, 0),
        entry("6", "c", "1", "", None, 0),
        entry("x-5.10", "", "", "", None, 0),
        entry("x-5.9", "", "", "", Some((3, 0)), 0),
        entry("x-5.9", "", "", "", Some((2, 0)), 0),
        entry("x-5.9", "", "", "", Some((2, 1)), 0),
        entry("a", "", "", "", None, 0),
        // Whatever it is, if it has no tries left
        entry("0", "a", "", "", Some((0, 1)), 0),
        entry("z", "", "", "", Some((0, 1)), 0),
    ];
    for (i, a) in sorted.iter().enumerate() {
        for (j, b) in sorted.iter().enumerate() {
            assert_eq!(boot_entry_compare(a, b), i.cmp(&j), "{} {}", a.id, b.id);
        }
    }
    // Profiles of an image stay in their order.
    let profile = |n| entry("p", "k", "1", "", None, n);
    assert!(boot_entry_compare(&profile(1), &profile(2)).is_lt(), "1, 2");
    assert!(boot_entry_compare(&profile(0), &profile(1)).is_lt(), "0, 1");
}

#[test]
fn titles() {
    let run = |entries: &[(&str, &str, &str, &str)]| -> Vec<String> {
        let mut c = Config::default();
        for (id, title, version, machine_id) in entries {
            let mut e = entry(id, "", version, machine_id, None, 0);
            e.title = (!title.is_empty()).then(|| u(title));
            c.entries.push(e);
        }
        generate_boot_entry_titles(&mut c);
        c.entries.iter().map(|e| e.title_show.to_string()).collect()
    };
    assert_eq!(run(&[("a", "T", "1", ""), ("b", "", "2", "")]), ["T", "b"]);
    assert_eq!(
        run(&[
            ("a", "T", "1", ""),
            ("b", "T", "2", ""),
            ("c", "X", "1", "")
        ]),
        ["T (1)", "T (2)", "X"]
    );
    assert_eq!(
        run(&[("a", "T", "1", "0123456789"), ("b", "T", "1", "ab")]),
        ["T (1) (01234567)", "T (1) (ab)"]
    );
    assert_eq!(
        run(&[("a", "T", "", ""), ("b", "T", "", ""), ("c", "T", "1", "")]),
        ["T (a)", "T (b)", "T (1)"]
    );
}

#[test]
fn filenames() {
    for (name, valid) in [
        ("a.conf", true),
        ("a.CONF", true),
        (".conf", false),
        (".a.conf", false),
        ("", false),
        ("a.con", false),
        ("Auto-a.conf", false),
        ("auto.conf", true),
    ] {
        assert_eq!(valid_type1_filename(&u(name)), valid, "{name}");
    }
}

#[test]
fn osrel() {
    let pick = |s: &str| {
        let (name, version, key) = bootspec_pick_name_version_sort_key(&parse_osrel(s.as_bytes()))?;
        let text = |s: Option<CString16>| s.map(|s| s.to_string());
        Some((name.to_string(), text(version), text(key)))
    };
    let s = |s: &str| Some(String::from(s));
    let all = "ID=i\nNAME=\"N\"\nPRETTY_NAME='P N'\nIMAGE_ID=img\nIMAGE_VERSION=7\nVERSION=v\nVERSION_ID=2\nBUILD_ID=b\n";
    assert_eq!(pick(all), Some(("P N".into(), s("7"), s("img"))));
    assert_eq!(
        pick("ID=i\nBUILD_ID=b\n"),
        Some(("i".into(), s("b"), s("i")))
    );
    assert_eq!(pick("NAME=N\n"), Some(("N".into(), None, None)));
    assert_eq!(pick("VERSION=1\n"), None);
}
