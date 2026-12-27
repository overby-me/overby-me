//! `src/test/test-bootspec.c`

use super::*;
use sd_basic::tmpfile_util::mkdtemp_malloc;

struct Esp(String);

impl Esp {
    fn new(entries: &[(&str, &str)]) -> Self {
        let d = mkdtemp_malloc(Some("/tmp/bootspec-testXXXXXX")).unwrap();
        std::fs::create_dir_all(format!("{d}/loader/entries")).unwrap();
        for (fname, contents) in entries {
            std::fs::write(format!("{d}/loader/entries/{fname}"), contents).unwrap();
        }
        Self(d)
    }

    fn load(&self) -> BootConfig {
        let mut config = BootConfig::default();
        boot_config_load(&mut config, Some(&self.0), None).unwrap();
        config
    }
}

impl Drop for Esp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn ids(config: &BootConfig) -> Vec<&str> {
    config.entries.iter().map(|e| e.id.as_str()).collect()
}

#[test]
fn bootspec_sort() {
    let esp = Esp::new(&[
        (
            "a-10.conf",
            "title A\nversion 10\nmachine-id dd235d00696545768f6f693bfd23b15f\n",
        ),
        (
            "a-5.conf",
            "title A\nversion 5\nmachine-id dd235d00696545768f6f693bfd23b15f\n",
        ),
        (
            "b.conf",
            "title B\nversion 3\nmachine-id b75451ad92f94feeab50b0b442768dbd\n",
        ),
        (
            "c.conf",
            "title C\nsort-key xxxx\nversion 5\nmachine-id 309de666fd5044268a9a26541ac93176\n",
        ),
        (
            "cx.conf",
            "title C\nsort-key xxxx\nversion 10\nmachine-id 309de666fd5044268a9a26541ac93176\n",
        ),
        (
            "d.conf",
            "title D\nsort-key kkkk\nversion 100\nmachine-id 81c6e3147cf544c19006af023e22b292\n",
        ),
    ]);
    let config = esp.load();
    assert_eq!(
        ids(&config),
        [
            "d.conf",
            "cx.conf",
            "c.conf",
            "b.conf",
            "a-10.conf",
            "a-5.conf"
        ]
    );

    let titles: Vec<_> = config.entries.iter().map(boot_entry_title).collect();
    assert_eq!(titles, ["D", "C (10)", "C (5)", "B", "A (10)", "A (5)"]);
}

#[test]
fn bootspec_extract_tries() {
    let ok = |fname, stripped: &str, left, done| {
        let expected = Tries {
            stripped: stripped.to_owned(),
            left,
            done,
        };
        assert_eq!(boot_filename_extract_tries(fname), Ok(expected), "{fname}");
    };
    ok("foo.conf", "foo.conf", None, None);

    ok("foo+0.conf", "foo.conf", Some(0), None);
    ok("foo+1.conf", "foo.conf", Some(1), None);
    ok("foo+2.conf", "foo.conf", Some(2), None);
    ok("foo+33.conf", "foo.conf", Some(33), None);
    ok("foo+2147483647.conf", "foo.conf", Some(2147483647), None);
    assert_eq!(
        boot_filename_extract_tries("foo+2147483648.conf"),
        Err(Errno::ERANGE)
    );

    ok("foo+33-0.conf", "foo.conf", Some(33), Some(0));
    ok("foo+33-1.conf", "foo.conf", Some(33), Some(1));
    ok("foo+33-107.conf", "foo.conf", Some(33), Some(107));
    ok("foo+33-107.efi", "foo.efi", Some(33), Some(107));
    ok(
        "foo+33-2147483647.conf",
        "foo.conf",
        Some(33),
        Some(2147483647),
    );
    assert_eq!(
        boot_filename_extract_tries("foo+33-2147483648.conf"),
        Err(Errno::ERANGE)
    );

    ok("foo+007-000008.conf", "foo.conf", Some(7), Some(8));

    for unchanged in [
        "foo-1.conf",
        "foo-999.conf",
        "foo-.conf",
        "foo+.conf",
        "+.conf",
        "-.conf",
        "",
        "a+1-2..",
        "abc+0x4.conf",
        "def+1-0x3.conf",
    ] {
        ok(unchanged, unchanged, None, None);
    }

    ok("+1.", ".", Some(1), None);
    ok("+1-7.", ".", Some(1), Some(7));
    ok(
        "some+name+24324-22.efi",
        "some+name.efi",
        Some(24324),
        Some(22),
    );
    ok("sels+2-3+7-6.", "sels+2-3.", Some(7), Some(6));
    ok("ses.sgesge.+4-1.efi", "ses.sgesge..efi", Some(4), Some(1));
}

#[test]
fn bootspec_boot_config_find_entry() {
    let contents = "title A\nversion 10\nmachine-id dd235d00696545768f6f693bfd23b15f\n";
    let esp = Esp::new(&[("a-10.conf", contents), ("a-05.conf", contents)]);
    let mut config = esp.load();
    assert_eq!(config.entries.len(), 2);

    let mut find = |id| boot_config_find_entry(&mut config, id).map(|e| e.id.clone());
    assert_eq!(find("a-10.conf").as_deref(), Some("a-10.conf"));
    assert_eq!(find("a-05.conf").as_deref(), Some("a-05.conf"));
    assert_eq!(find("nonexistent.conf"), None);
    assert_eq!(find("A-10.CONF").as_deref(), Some("a-10.conf"));
    assert_eq!(find("a-10").as_deref(), Some("a-10.conf"));
}

#[test]
fn type1_fields() {
    let esp = Esp::new(&[(
        "x+3-1.conf",
        "# comment\n\ntitle T\nlinux /a//linux\ninitrd b/1\ninitrd /b/2\ninitrd /b/../3\nefi /dir/\n\
         options a b\noptions c\noptions\nprofile 2\ndevicetree-overlay /o1 o2\n\
         extra /e/x.cred /e/y.addon.efi /e/z.sysext.raw /e/unknown\nnope 1\n",
    )]);
    let config = esp.load();
    let e = &config.entries[0];
    assert_eq!((e.id.as_str(), e.id_old.as_deref()), ("x.conf", Some("x")));
    assert_eq!(
        (e.tries_left, e.tries_done, e.profile),
        (Some(3), Some(1), Some(2))
    );
    assert_eq!(
        (e.kernel.as_deref(), e.efi.as_deref()),
        (Some("/a/linux"), None)
    );
    assert_eq!(e.initrd, ["/b/1", "/b/2"]);
    assert_eq!(e.options, ["a b", "c"]);
    assert_eq!(e.device_tree_overlay, ["/o1", "/o2"]);
    let extras: Vec<_> = e
        .local_extras
        .iter()
        .map(|x| (x.kind, x.location.as_str()))
        .collect();
    assert_eq!(
        extras,
        [
            (BootEntryExtraType::Credential, "/e/x.cred"),
            (BootEntryExtraType::Sysext, "/e/z.sysext.raw")
        ]
    );
}

#[test]
fn profiles_of_a_uki() {
    use crate::pe_binary::tests::section;
    let names = [".osrel", ".cmdline", ".profile", ".cmdline", ".profile"];
    let sections: Vec<_> = names.iter().map(|n| section(n, 1, 1, 0)).collect();
    let find = |sections, profile| {
        pe_find_profile_section_table(sections, profile)
            .map(|s: &[SectionHeader]| s.iter().map(|s| s.name).collect::<Vec<_>>())
    };
    let expected =
        |r: std::ops::Range<usize>| Some(sections[r].iter().map(|s| s.name).collect::<Vec<_>>());
    assert_eq!(find(&sections, None), expected(0..2));
    assert_eq!(find(&sections, Some(0)), expected(2..4));
    assert_eq!(find(&sections, Some(1)), expected(4..5));
    assert_eq!(find(&sections, Some(2)), None);
    assert_eq!(find(&sections[..2], Some(0)), None);
    assert_eq!(find(&[], None), None);
}
