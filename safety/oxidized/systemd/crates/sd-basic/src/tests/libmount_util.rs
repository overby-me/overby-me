use super::*;
use nix::sys::stat::makedev;

#[test]
fn libmount_unescaping() {
    for (line, source, target) in [
        (
            "729 38 0:59 / /tmp/„zupa\\040zębowa” rw,relatime shared:395 - tmpfs die\\040Brühe rw,seclabel",
            "die Brühe",
            "/tmp/„zupa zębowa”",
        ),
        (
            "729 38 0:59 / /tmp/x\\012y rw,relatime shared:395 - tmpfs newline rw,seclabel",
            "newline",
            "/tmp/x\ny",
        ),
        // "mount -t tmpfs '' /tmp/emptysource"
        (
            "760 38 0:60 / /tmp/emptysource rw,relatime shared:410 - tmpfs  rw,seclabel",
            "",
            "/tmp/emptysource",
        ),
        // The kernel leaves this one as it is.
        (
            "790 38 0:61 / /tmp/foo\rbar rw,relatime shared:425 - tmpfs tmpfs rw,seclabel",
            "tmpfs",
            "/tmp/foo\rbar",
        ),
    ] {
        let l = parse_mountinfo_data(line.as_bytes());
        assert_eq!(l.len(), 1, "{line}");
        assert_eq!(
            (l[0].source.as_str(), l[0].target.as_str()),
            (source, target)
        );
        assert_eq!(l[0].options(), "rw,relatime,seclabel");
    }
}

/// What is expected is what findmnt of util-linux 2.42.4 says about the same lines.
#[test]
fn mountinfo_fields() {
    let l = parse_mountinfo_data(
        b"21 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw,errors=remount-ro\n\
        22 21 0:5 / /a\\040b\\134c rw,nosuid master:2 shared:4 - tmpfs  ro,size=4m\n\
        not a mount\n\
        23 21 0:6 / /x\\040(deleted) ro,nosuid - tmpfs none rw\n\
        24 21 0:7 / /y//deleted rw - tmpfs t rw,ro,foo\n\
        25 21 0:8 / /z ro - tmpfs t ro\n\
        27 21 0:9 /sub /v rw - nfs4 a:/b rw\n",
    );
    let fields: Vec<_> = l
        .iter()
        .map(|m| {
            (
                m.id,
                m.target.as_str(),
                m.optional_fields.as_str(),
                m.source.as_str(),
                m.options(),
            )
        })
        .collect();
    let row = |id, target, optional, source, options: &str| {
        (id, target, optional, source, options.to_owned())
    };
    assert_eq!(
        fields,
        [
            row(
                21,
                "/",
                "shared:1",
                "/dev/sda1",
                "rw,relatime,errors=remount-ro"
            ),
            row(22, "/a b\\c", "master:2 shared:4", "", "ro,nosuid,size=4m"),
            row(23, "/x (deleted)", "", "none", "ro,nosuid"),
            row(24, "/y//deleted", "", "t", "rw,ro,foo"),
            row(25, "/z", "", "t", "ro"),
            row(27, "/v", "", "a:/b", "rw"),
        ]
    );
    assert_eq!(
        (l[0].parent, l[0].devno, l[0].fstype.as_str()),
        (1, makedev(8, 1), "ext4")
    );
    assert_eq!((l[5].root.as_str(), l[5].fstype.as_str()), ("/sub", "nfs4"));
}

#[test]
fn options_are_merged_like_libmount_does() {
    for (vfs, fs, expected) in [
        ("rw", "rw", "rw"),
        ("rw", "ro", "ro"),
        ("ro", "rw", "ro"),
        ("ro", "ro", "ro"),
        ("a", "b", "rw,a,b"),
        ("rw,a", "b", "rw,a,b"),
        ("a", "rw,b", "rw,a,b"),
        ("a", "ro,b", "ro,a,b"),
        ("ro,a", "b", "ro,a,b"),
        ("rw,a", "rw,a", "rw,a"),
        ("ro,a", "ro,b", "ro,a,b"),
        // The kernel does not write these.
        ("rw,a", "rw,ro", "rw,a,ro"),
        ("ro,a", "rw,ro,b", "ro,a,ro,b"),
        ("rw,ro", "rw", "rw,ro"),
        ("rw,rw", "a", "rw,a"),
        ("ro,ro", "a", "ro,a"),
        ("ro,a", "ro,ro,b", "ro,a,ro,b"),
    ] {
        assert_eq!(merge_options(vfs, fs), expected, "{vfs} {fs}");
    }
}

/// The same for fstab, of which it ignores the last line because of a parse error.
#[test]
fn fstab_fields() {
    let l = parse_fstab_data(
        b"# c\n/dev/sda1 /  ext4 defaults,ro 1 2\nLABEL=a\\040b\t/mnt\tauto\n/dev/sdb none swap sw\n\
        UUID=\"x\" /q ext4 a 0 #foo\n",
    );
    let fields: Vec<_> = l
        .iter()
        .map(|m| {
            (
                &*m.source,
                &*m.target,
                &*m.fstype,
                &*m.user_options,
                m.freq,
                m.passno,
            )
        })
        .collect();
    assert_eq!(
        fields,
        [
            ("/dev/sda1", "/", "ext4", "defaults,ro", 1, 2),
            ("LABEL=a b", "/mnt", "auto", "", 0, 0),
            ("/dev/sdb", "none", "swap", "sw", 0, 0),
        ]
    );
}

/// As findmnt of util-linux 2.42 shows them.
#[test]
fn fstab_lines_that_are_odd() {
    let l = |data: &[u8]| {
        parse_fstab_data(data)
            .iter()
            .map(|m| format!("{} {} {}", m.source, m.freq, m.passno))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        l(b"a / x o 99999999999 99999999999\n\
            b / x o 99999999999999999999999 0\n\
            c / x o 1x 0\n\
            d / x o 1 0x\n\
            e / x o +1 -2\n\
            f / x o  1\t2 rest\n\
            g / x o 1 2\r\n\
            h / x o abc\n\
            i / x o 2147483647 2147483648\n\
            j / x o 1 2\r\r\n\
            k / x o 1 2\x0b\n\
            \x0cl / x o 1 2\n"),
        [
            "a 1215752191 1215752191",
            "e 1 -2",
            "f 1 2",
            "g 1 2",
            "i 2147483647 -2147483648",
            "\x0cl 1 2"
        ]
    );
    // A NUL byte
    assert_eq!(
        l(b"a / x o 1 2\nb /\0b x o 1 2\n# c\0c\nd / x o 1 2\n"),
        ["a 1 2", "d 1 2"]
    );
    assert_eq!(l(b"a / x o 1 2\nb / x o 1 2\0rest\n"), ["a 1 2"]);
    assert_eq!(l(b"a / x o 1 2\nb / x o 1 2\0rest"), ["a 1 2", "b 1 2"]);
    assert_eq!(l(b"a / x o 1 2\nb /\0b x o 1 2"), ["a 1 2"]);
}

#[test]
fn our_own_mounts_can_be_parsed() {
    let l = libmount_parse_mountinfo().unwrap();
    let text = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    // Something may be mounted meanwhile, but hardly that much.
    assert!(l.len().abs_diff(text.lines().count()) < 5);
    assert!(l.iter().any(|m| m.target == "/proc" && m.fstype == "proc"));
}

/// Runs again with a utab of its own, which only the environment can name.
#[test]
fn options_of_utab() {
    const INNER: &str = "TEST_LIBMOUNT_INNER";
    if std::env::var_os(INNER).is_none() {
        let dir = std::env::temp_dir().join(format!("test-libmount.{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let utab = dir.join("utab");
        std::fs::write(
            &utab,
            "SRC=proc TARGET=/proc ROOT=/ OPTS=_netdev,x-a=b\\040c\n",
        )
        .unwrap();
        let status = std::process::Command::new("/proc/self/exe")
            .args(["--exact", "libmount_util::tests::options_of_utab"])
            .env(INNER, "1")
            .env("LIBMOUNT_UTAB", &utab)
            .status()
            .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(status.success());
        return;
    }

    let own = libmount_parse_mountinfo().unwrap();
    let with_utab = libmount_parse_with_utab().unwrap();
    let proc = with_utab
        .iter()
        .rposition(|fs| fs.target == "/proc")
        .unwrap();
    assert_eq!(
        with_utab[proc].options(),
        format!("{},_netdev,x-a=b c", own[proc].options())
    );

    // Apart from that nothing changes.
    assert_eq!(with_utab.len(), own.len());
    for (i, (with_utab, own)) in with_utab.into_iter().zip(own).enumerate() {
        let user_options = if i == proc { "_netdev,x-a=b c" } else { "" };
        assert_eq!(with_utab.user_options, user_options);
        let without = MountFs {
            user_options: String::new(),
            ..with_utab
        };
        assert_eq!(without, own);
    }
}

#[test]
fn lines_of_utab_and_their_mounts() {
    let mounts = parse_mountinfo_data(
        b"21 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
        22 21 0:5 / /a\\040b rw - tmpfs tmpfs rw\n\
        23 21 0:6 / /a\\040b rw - tmpfs tmpfs rw\n\
        24 21 0:7 /sub /c rw - nfs4 h:/x rw\n",
    );
    let options = |utab: &str| {
        let mut mounts = mounts.clone();
        merge_utab(&mut mounts, utab.as_bytes());
        let options = mounts.iter().map(|fs| fs.user_options.clone());
        options.collect::<Vec<_>>().join("|")
    };
    let tmpfs = "SRC=tmpfs TARGET=/a\\040b ROOT=/";
    // The one on top comes first, and each mount only once.
    assert_eq!(options(&format!("{tmpfs} OPTS=x\n")), "||x|");
    assert_eq!(
        options(&format!("{tmpfs} OPTS=x\n{tmpfs} OPTS=y\n{tmpfs} OPTS=z\n")),
        "|y|z|"
    );
    assert_eq!(options(&format!("ID=22 {tmpfs} OPTS=x\\040y")), "|x y||");
    // The ID decides, if there is one.
    assert_eq!(options("OPTS=x ID=21 ROOT=/z SRC=z TARGET=/z"), "x|||");
    assert_eq!(options(&format!("ID=5 {tmpfs} OPTS=x")), "|||");
    assert_eq!(
        options("SRC=h:/x ROOT=/sub TARGET=//c/ OPTS=x NEW=y\n"),
        "|||x"
    );
    for bad in [
        "SRC=h:/x ROOT=/ TARGET=/c OPTS=x",
        "SRC=h:/x ROOT=/sub TARGET=/c",
        "SRC=h:/x ROOT=/sub OPTS=x",
        "SRC= ROOT=/sub TARGET=/c OPTS=x",
        "ID=x SRC=h:/x ROOT=/sub TARGET=/c OPTS=x",
        "# SRC=h:/x ROOT=/sub TARGET=/c OPTS=x",
        "UUID=1 ID=24 SRC=UUID=1 ROOT=/sub TARGET=/c OPTS=x",
    ] {
        assert_eq!(options(bad), "|||", "{bad}");
    }
}

#[test]
fn root_on_the_kernel_command_line() {
    assert_eq!(root_to_node("/dev/null").as_deref(), Some("/dev/null"));
    assert_eq!(
        root_to_node("/dev/../dev/null").as_deref(),
        Some("/dev/null")
    );
    assert_eq!(
        root_to_node("/dev/not/there").as_deref(),
        Some("/dev/not/there")
    );
    assert_eq!(root_to_node("PARTUUID=not-there"), None);
    // Of the first disk, if there is one: as in /proc/partitions, and as lilo wrote it.
    let partitions = std::fs::read_to_string("/proc/partitions").unwrap();
    let Some(line) = partitions.lines().nth(2) else {
        return;
    };
    let words: Vec<_> = line.split_ascii_whitespace().collect();
    let (major, minor) = (
        words[0].parse::<u32>().unwrap(),
        words[1].parse::<u32>().unwrap(),
    );
    let node = root_to_node(&format!("{major}:{minor}"));
    assert_eq!(node, devnum_to_node(makedev(major.into(), minor.into())));
    assert_eq!(node, root_to_node(&format!("{major:x}{minor:02x}")));
}
