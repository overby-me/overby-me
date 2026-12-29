use super::*;
use crate::strv::strv_new;
use crate::time::{NSEC_PER_MSEC, NSEC_PER_SEC, USEC_PER_MSEC, USEC_PER_SEC};
use std::rc::Rc;

fn context(rvalue: &str, ltype: i32) -> ParseContext<'_> {
    ParseContext {
        unit: Some("unit"),
        filename: "filename",
        line: 1,
        section: Some("section"),
        section_line: 1,
        lvalue: "lvalue",
        ltype,
        rvalue,
    }
}

fn parse<T>(parser: ConfigParserCallback<T>, rvalue: &str, ltype: i32, mut data: T) -> T {
    parser(&context(rvalue, ltype), &mut data).unwrap();
    data
}

#[test]
fn values_are_parsed_or_ignored() {
    for (rvalue, expected) in [
        ("/path", Some("/path")),
        ("/path//////////", Some("/path")),
        ("///path/foo///bar////bar//", Some("/path/foo/bar/bar")),
        ("/path//./////hogehoge///.", Some("/path/hogehoge")),
        ("/path/\u{c0}", Some("/path/\u{c0}")),
        ("not_absolute/path", None),
    ] {
        assert_eq!(
            parse(config_parse_path, rvalue, 0, None).as_deref(),
            expected,
            "{rvalue:?}"
        );
    }
    for (rvalue, expected) in [
        ("1024", 1024),
        ("2K", 2048),
        ("10M", 10 * 1024 * 1024),
        ("1G", 1 * 1024 * 1024 * 1024),
        ("0G", 0),
        ("0", 0),
        ("-982", 0),
        ("49874444198739873000000G", 0),
        ("garbage", 0),
    ] {
        assert_eq!(
            parse(config_parse_iec_size, rvalue, 0, 0),
            expected,
            "{rvalue:?}"
        );
    }
    for (rvalue, expected) in [
        ("1024", 1024),
        ("2K", 2048),
        ("10M", 10 * 1024 * 1024),
        ("1G", 1 * 1024 * 1024 * 1024),
        ("0G", 0),
        ("0", 0),
        ("-982", 0),
        ("49874444198739873000000G", 0),
        ("garbage", 0),
    ] {
        assert_eq!(
            parse(config_parse_iec_size_long, rvalue, 0, 0),
            expected,
            "{rvalue:?}"
        );
    }
    for (rvalue, expected) in [
        ("1024", 1024),
        ("2K", 2000),
        ("10M", 10 * 1000 * 1000),
        ("1G", 1 * 1000 * 1000 * 1000),
        ("0G", 0),
        ("0", 0),
        ("-982", 0),
        ("49874444198739873000000G", 0),
        ("garbage", 0),
    ] {
        assert_eq!(
            parse(config_parse_si_uint64, rvalue, 0, 0),
            expected,
            "{rvalue:?}"
        );
    }
    for (rvalue, expected) in [
        ("1024", 1024),
        ("-1024", -1024),
        ("0", 0),
        (
            "99999999999999999999999999999999999999999999999999999999",
            -1,
        ),
        (
            "-99999999999999999999999999999999999999999999999999999999",
            -1,
        ),
        ("1G", -1),
        ("garbage", -1),
    ] {
        assert_eq!(
            parse(config_parse_int, rvalue, 0, -1),
            expected,
            "{rvalue:?}"
        );
    }
    for (rvalue, expected) in [
        ("10241024", 10241024),
        ("1024", 1024),
        ("0", 0),
        (
            "99999999999999999999999999999999999999999999999999999999",
            0,
        ),
        ("1G", 0),
        ("garbage", 0),
        ("1000garbage", 0),
    ] {
        assert_eq!(
            parse(config_parse_unsigned, rvalue, 0, 0),
            expected,
            "{rvalue:?}"
        );
    }
    for (rvalue, expected) in [
        ("777", 0o777),
        ("644", 0o644),
        ("-777", 0),
        ("999", 0),
        ("garbage", 0),
        ("777garbage", 0),
        ("777 garbage", 0),
    ] {
        assert_eq!(
            parse(config_parse_mode, rvalue, 0, 0),
            expected,
            "{rvalue:?}"
        );
    }
    for (rvalue, expected) in [
        ("1", 1 * USEC_PER_SEC),
        ("1s", 1 * USEC_PER_SEC),
        ("100ms", 100 * USEC_PER_MSEC),
        ("5min 20s", 5 * 60 * USEC_PER_SEC + 20 * USEC_PER_SEC),
        ("-1", 0),
        ("10foo", 0),
        ("garbage", 0),
    ] {
        assert_eq!(
            parse(config_parse_sec, rvalue, 0, 0),
            expected,
            "{rvalue:?}"
        );
    }
    for (rvalue, expected) in [
        ("1", 1),
        ("1s", 1 * NSEC_PER_SEC),
        ("100ms", 100 * NSEC_PER_MSEC),
        ("5min 20s", 5 * 60 * NSEC_PER_SEC + 20 * NSEC_PER_SEC),
        ("-1", 0),
        ("10foo", 0),
        ("garbage", 0),
    ] {
        assert_eq!(
            parse(config_parse_nsec, rvalue, 0, 0),
            expected,
            "{rvalue:?}"
        );
    }
    for (rvalue, expected) in [("4M", 4 * 1024 * 1024), ("4.5M", (4 * 1024 + 512) * 1024)] {
        assert_eq!(
            parse(config_parse_iec_uint64, rvalue, 0, 0),
            expected,
            "{rvalue:?}"
        );
    }
    for (rvalue, expected) in [
        ("debug", libc::LOG_DEBUG),
        ("info", libc::LOG_INFO),
        ("garbage", 0),
    ] {
        assert_eq!(
            parse(config_parse_log_level, rvalue, 0, 0),
            expected,
            "{rvalue:?}"
        );
    }
}

#[test]
fn lists_are_added_to() {
    for (rvalue, filter, expected) in [
        ("", 0, &[][..]),
        ("foo", 0, &["foo"]),
        ("foo bar foo", 0, &["foo", "bar", "foo"]),
        ("\"foo bar\" foo", 0, &["foo bar", "foo"]),
        ("\u{c0}", 0, &["\u{c0}"]),
        ("foo bar foo", 1, &["foo", "bar"]),
        ("\"foo bar\" foo", 1, &["foo bar", "foo"]),
        ("\"unbalanced", 0, &[]),
    ] {
        assert_eq!(
            parse(config_parse_strv, rvalue, filter, Vec::new()),
            expected,
            "{rvalue:?}"
        );
    }
    assert_eq!(
        parse(config_parse_strv, "b a", 1, strv_new(["a"])),
        ["a", "b"]
    );
    assert_eq!(parse(config_parse_strv, "", 1, strv_new(["a"])), [""; 0]);
}

#[test]
fn more_types_are_parsed() {
    assert_eq!(parse(config_parse_tristate, "", 0, Some(true)), None);
    assert_eq!(parse(config_parse_tristate, "off", 0, None), Some(false));
    assert_eq!(parse(config_parse_uint32_flag, "yes", 4, 1), 5);
    assert_eq!(parse(config_parse_uint32_invert_flag, "yes", 4, 5), 1);
    assert_eq!(
        parse(config_parse_iec_uint64_infinity, "infinity", 0, 0),
        u64::MAX
    );
    assert_eq!(parse(config_parse_ip_port, "", 0, 5), 0);
    assert_eq!(parse(config_parse_ip_port, "0", 0, 5), 5);
    assert_eq!(parse(config_parse_mtu, "67", libc::AF_INET, 5), 5);
    assert_eq!(parse(config_parse_mtu, "1500", libc::AF_INET, 5), 1500);
    assert_eq!(
        parse(config_parse_vlanprotocol, "802.1ad", 0, None),
        Some(0x88a8)
    );
    assert_eq!(parse(config_parse_permille, "1.5%", 0, 0), 15);
    assert_eq!(parse(config_parse_loadavg, "50%", 0, 0), 50 << 11);
    let safe = ConfigParseStringFlags::SAFE_AND_ASCII.bits();
    assert_eq!(
        parse(config_parse_string, "ab*", safe, None).as_deref(),
        Some("ab*")
    );
    assert_eq!(parse(config_parse_string, "a\"b", safe, None), None);
    assert_eq!(parse(config_parse_string, "\u{e4}", safe, None), None);
    assert_eq!(
        config_parse_bool(&context("x", 1), &mut false),
        Err(Errno::ENOEXEC)
    );
    assert_eq!(
        config_parse_path(&context("x", 1), &mut None),
        Err(Errno::ENOEXEC)
    );

    let mut v = 0;
    assert_eq!(
        config_parse_unsigned_bounded(&context("11", 0), 1, 10, true, &mut v),
        Ok(false)
    );
    assert_eq!(
        config_parse_unsigned_bounded(&context("11", 0), 1, 10, false, &mut v),
        Err(Errno::ERANGE)
    );
    assert_eq!(
        config_parse_unsigned_bounded(&context("10", 0), 1, 10, false, &mut v),
        Ok(true)
    );
    assert_eq!(v, 10);
}

#[test]
fn addresses_and_names_are_parsed() {
    let text = "0123456789abcdef0123456789abcdef";
    let id: Id128 = text.parse().unwrap();
    assert_eq!(parse(config_parse_id128, text, 0, Id128::default()), id);
    assert_eq!(parse(config_parse_id128, &"0".repeat(32), 0, id), id);
    assert_eq!(parse(config_parse_id128, "garbage", 0, id), id);

    let old = Some("old".to_owned());
    assert_eq!(
        parse(config_parse_ifname, "eth0", 0, None).as_deref(),
        Some("eth0")
    );
    assert_eq!(parse(config_parse_ifname, "eth/0", 0, old.clone()), old);
    assert_eq!(parse(config_parse_ifname, "", 0, old.clone()), None);
    assert_eq!(
        parse(config_parse_ifnames, "b a/b 7 a b", 0, strv_new(["a"])),
        ["a", "b"]
    );
    let numeric = IfnameValidFlags::NUMERIC.bits() as i32;
    assert_eq!(
        parse(config_parse_ifnames, "7", numeric, strv_new(["a"])),
        ["a", "7"]
    );
    // Quotes mean nothing here, but a backslash has to escape something.
    assert_eq!(
        parse(config_parse_ifnames, "x \"y", 0, strv_new(["a"])),
        ["a", "x", "\"y"]
    );
    assert_eq!(
        parse(config_parse_ifnames, "x y\\", 0, strv_new(["a"])),
        ["a"]
    );
    assert_eq!(parse(config_parse_ifnames, "", 0, strv_new(["a"])), [""; 0]);

    assert_eq!(parse(config_parse_ip_protocol, "tcp", 0, 0), 6);
    assert_eq!(parse(config_parse_ip_protocol, "", 0, 6), 0);
    assert_eq!(parse(config_parse_ip_protocol, "mptcp", 0, 6), 6);
    assert_eq!(parse(config_parse_ip_protocol, "garbage", 0, 6), 6);

    let localhost = Some(IpAddr::from([127, 0, 0, 1]));
    assert_eq!(
        parse(
            config_parse_in_addr_non_null,
            "127.0.0.1",
            libc::AF_INET,
            None
        ),
        localhost
    );
    for bad in ["0.0.0.0", "::1", "garbage"] {
        assert_eq!(
            parse(config_parse_in_addr_non_null, bad, libc::AF_INET, localhost),
            localhost,
            "{bad}"
        );
    }
    assert_eq!(
        parse(config_parse_in_addr_non_null, "", libc::AF_INET, localhost),
        None
    );
    assert_eq!(
        parse(config_parse_in_addr_data, "0.0.0.0", 0, None),
        Some(IpAddr::from([0; 4]))
    );
    assert_eq!(parse(config_parse_in_addr_data, "", 0, localhost), None);
    let network =
        |s| parse(config_parse_in_addr_prefix, s, 1, None).map(|p| (p.address, p.prefixlen));
    assert_eq!(
        network("10.0.0.0/8"),
        Some((IpAddr::from([10, 0, 0, 0]), 8))
    );
    assert_eq!(network("127.0.0.1"), localhost.map(|a| (a, 32)));
    assert_eq!(network("10.0.0.0/33"), None);

    let mac = [0, 0x11, 0x22, 0x33, 0x44, 0x55];
    let hw = HwAddrData::new(&mac).unwrap();
    assert_eq!(
        parse(config_parse_ether_addr, "00:11:22:33:44:55", 0, None),
        Some(mac)
    );
    assert_eq!(parse(config_parse_ether_addr, "", 0, Some(mac)), None);
    assert_eq!(
        parse(config_parse_hw_addr, "0011.2233.4455", 0, None),
        Some(hw.clone())
    );
    assert_eq!(
        parse(config_parse_hw_addr, "00:11", 0, Some(hw.clone())),
        Some(hw.clone())
    );
    assert_eq!(
        parse(config_parse_hw_addr, "00:11", -1, None)
            .unwrap()
            .bytes(),
        [0, 0x11]
    );
    assert_eq!(
        parse(config_parse_hw_addr, "00:11", 2, None)
            .unwrap()
            .bytes(),
        [0, 0x11]
    );
    let list = "00:11:22:33:44:55 garbage 00-11-22-33-44-55";
    assert_eq!(
        parse(config_parse_ether_addrs, list, 0, IndexSet::new()),
        IndexSet::from([mac])
    );
    assert_eq!(
        parse(config_parse_hw_addrs, list, 0, IndexSet::new()),
        IndexSet::from([hw.clone()])
    );
    assert_eq!(
        parse(config_parse_hw_addrs, "", 0, IndexSet::from([hw])),
        IndexSet::new()
    );

    let c = parse(config_parse_calendar, "daily", 0, None);
    assert_eq!(c.as_ref().unwrap().to_string(), "*-*-* 00:00:00");
    assert_eq!(parse(config_parse_calendar, "garbage", 0, c.clone()), c);
    assert_eq!(parse(config_parse_calendar, "", 0, c), None);
    assert_eq!(
        parse(config_parse_timezone, "UTC", 0, None).as_deref(),
        Some("UTC")
    );
    assert_eq!(
        parse(config_parse_timezone, "No/Where", 0, old.clone()),
        old
    );
    assert_eq!(parse(config_parse_timezone, "", 0, old), None);
}

#[test]
fn complaints_name_what_is_ignored() {
    let complaint = |parser: &dyn Fn(&ParseContext<'_>) -> Result<bool>, rvalue: &str, ltype| {
        collect_messages(|| {
            parser(&context(rvalue, ltype)).unwrap();
        })
    };
    let prefix = |c: &ParseContext<'_>| config_parse_in_addr_prefix(c, &mut None);
    assert_eq!(complaint(&prefix, "127.0.0.1", 0), [""; 0]);
    assert_eq!(
        complaint(&prefix, "127.0.0.1", 1),
        [
            "4 filename:1: lvalue=127.0.0.1 is specified without prefix length. Assuming the prefix length is 32. Please specify the prefix length explicitly."
        ]
    );
    let address = |c: &ParseContext<'_>| config_parse_in_addr_non_null(c, &mut None);
    assert_eq!(
        complaint(&address, "::", libc::AF_INET6),
        ["4 filename:1: lvalue= cannot be the ANY address, ignoring: ::"]
    );
    let macs = |c: &ParseContext<'_>| config_parse_ether_addrs(c, &mut IndexSet::new());
    assert_eq!(
        complaint(&macs, "x", 0),
        ["4 filename:1: Not a valid MAC address, ignoring: x"]
    );
    let id = |c: &ParseContext<'_>| config_parse_id128(c, &mut Id128::default());
    let null = "0".repeat(32);
    assert_eq!(
        complaint(&id, &null, 0),
        [format!(
            "4 filename:1: 128-bit ID/UUID is all 0, ignoring: {null}"
        )]
    );
}

/// The errors that end up in `ERRNO=`, of messages that have them in the text and of those that have not.
#[test]
fn complaints_have_an_error() {
    let error = |parser: &dyn Fn(&ParseContext<'_>) -> Result<bool>, rvalue: &str, ltype| {
        let found = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&found);
        set_log_syntax_callback(Some(Box::new(move |m| sink.borrow_mut().push(m.error))));
        parser(&context(rvalue, ltype)).unwrap();
        set_log_syntax_callback(None);
        found.take()
    };
    let mode = |c: &ParseContext<'_>| config_parse_mode(c, &mut 0);
    assert_eq!(error(&mode, "x", 0), [Some(Errno::EINVAL)]);
    let macs = |c: &ParseContext<'_>| config_parse_ether_addrs(c, &mut IndexSet::new());
    assert_eq!(error(&macs, "x y", 0), [Some(Errno::EINVAL); 2]);
    let mtu = |c: &ParseContext<'_>| config_parse_mtu(c, &mut 0);
    assert_eq!(error(&mtu, "5", libc::AF_INET), [Some(Errno::ERANGE)]);
    let id = |c: &ParseContext<'_>| config_parse_id128(c, &mut Id128::default());
    assert_eq!(error(&id, &"0".repeat(32), 0), [Some(Errno::ENXIO)]);
    let number = |c: &ParseContext<'_>| config_parse_unsigned_bounded(c, 1, 5, true, &mut 0);
    assert_eq!(error(&number, "6", 0), [Some(Errno::ERANGE)]);
    // Nothing failed here, it is only not wanted.
    let address = |c: &ParseContext<'_>| config_parse_in_addr_non_null(c, &mut None);
    assert_eq!(error(&address, "::", libc::AF_INET6), [None]);
    let result = |c: &ParseContext<'_>| {
        crate::log_syntax_errno_field!(c.at(), LOG_WARNING, Ok::<(), Errno>(()), "It went well.");
        crate::log_syntax!(c.at(), LOG_WARNING, "It did not.");
        Ok(false)
    };
    assert_eq!(error(&result, "", 0), [None, None]);
}

/// Collects messages the way the callers of the real function are meant to.
fn collect_messages(f: impl FnOnce()) -> Vec<String> {
    let messages = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&messages);
    set_log_syntax_callback(Some(Box::new(move |m| {
        let (file, line) = (m.at.config_file.unwrap_or_default(), m.at.config_line);
        sink.borrow_mut()
            .push(format!("{} {file}:{line}: {}", m.level, m.message));
    })));
    f();
    set_log_syntax_callback(None);
    messages.take()
}

#[test]
fn enumerations_are_parsed() {
    use crate::log::LogTarget;
    let from_string = LogTarget::from_string;
    let mut target = LogTarget::Auto;
    let mut targets = Vec::new();
    let messages = collect_messages(|| {
        config_parse_enum(&context("bogus", 0), &mut target, from_string).unwrap();
        assert_eq!(target, LogTarget::Auto);
        config_parse_enum_with_default(&context("", 0), &mut target, from_string, LogTarget::Null)
            .unwrap();
        assert_eq!(target, LogTarget::Null);
        config_parse_enumv(
            &context("kmsg bogus auto kmsg", 0),
            &mut targets,
            from_string,
        )
        .unwrap();
        assert_eq!(targets, [LogTarget::Kmsg, LogTarget::Auto]);
    });
    assert_eq!(
        messages,
        [
            "4 filename:1: Failed to parse lvalue=bogus, ignoring: Invalid argument",
            "4 filename:1: Failed to parse bogus in lvalue=, ignoring.",
            "5 filename:1: Duplicate entry kmsg in lvalue=, ignoring.",
        ]
    );
}

const SETTING1: &[ConfigTableItem<Option<String>>] = &[ConfigTableItem {
    section: Some("Section"),
    lvalue: "setting1",
    parse: config_parse_string,
    ltype: 0,
}];

fn parse_text(text: &str) -> (Result, Option<String>) {
    let mut setting1 = None;
    let r = config_parse_stream(
        None,
        "test",
        &mut text.as_bytes(),
        Some(&["Section", "-NoWarnSection"]),
        &config_item_table_lookup(SETTING1),
        ConfigParseFlags::WARN,
        &mut setting1,
    );
    (r, setting1)
}

#[test]
fn lines_are_continued() {
    let long = "ABCD".repeat(1000);
    let huge = format!("{}{}", "x".repeat(1_000_000), "abcde".repeat(10_000));
    let continued = format!("{}{}", "x".repeat(1000), "abcde".repeat(10));
    for (text, expected) in [
        ("[Section]\nsetting1=1\n", Some("1")),
        ("[Section]\nsetting1=1", Some("1")),
        ("\n\n\n\n[Section]\n\n\nsetting1=1", Some("1")),
        (
            "[Section]\n[Section]\nsetting1=1\nsetting1=    2 \t\nsetting1=    1\n",
            Some("1"),
        ),
        // An empty line ends the continuation.
        (
            "[Section]\n[Section]\nsetting1=1\nsetting1=2\\\n   \nsetting1=1\n",
            Some("1"),
        ),
        ("[Section]\nsetting1=1\\\n2\\\n3\n", Some("1 2 3")),
        (
            "[Section]\n#hogehoge\\\nsetting1=1\\\n2\\\n3\n",
            Some("1 2 3"),
        ),
        (
            "[Section]\nsetting1=1\\\n#hogehoge\\\n2\\\n3\n",
            Some("1 2 3"),
        ),
        (
            "[Section]\n   #hogehoge\\\n   setting1=1\\\n2\\\n3\n",
            Some("1 2 3"),
        ),
        (
            "[Section]\n   setting1=1\\\n   #hogehoge\\\n2\\\n3\n",
            Some("1 2 3"),
        ),
        ("[Section]\nsetting1=1\\\n2\\\n3\\\n", Some("1 2 3")),
        ("[Section]\nsetting1=1\\\\\\\n\\\\2\n", Some("1\\\\ \\\\2")),
        (&format!("\n[Section]\n\nsetting1={long}\n"), Some(&long)),
        (
            &format!("[Section]\nsetting1={long}\\\nfoobar"),
            Some(&format!("{long} foobar")),
        ),
        (
            &format!("[Section]\nsetting1={long}\\\nfoobar\\\n"),
            Some(&format!("{long} foobar")),
        ),
        (&format!("[Section]\nsetting1={huge}\n"), None),
        (
            &format!(
                "[Section]\nsetting1={}xxx",
                format!("{continued}\\\n").repeat(1000)
            ),
            None,
        ),
        (
            "[Section]\nsetting1=2\n[NoWarnSection]\nsetting1=3\n[WarnSection]\nsetting1=3\n[X-Section]\nsetting1=3\n",
            Some("2"),
        ),
        ("\u{feff}[Section]\nsetting1=1\n", Some("1")),
    ] {
        let (r, setting1) = parse_text(text);
        assert_eq!(
            r,
            if expected.is_some() {
                Ok(())
            } else {
                Err(Errno::ENOBUFS)
            }
        );
        assert_eq!(setting1.as_deref(), expected);
    }
}

#[test]
fn odd_lines_are_complained_about() {
    let messages = collect_messages(|| {
        let text = "a=b\n[WarnSection]\nsetting1=3\n[NoWarnSection]\nsetting1=3\n[X-Section]\n[Section]\nfoo\n=x\n\
                    setting2=1\nX-setting=1\nsetting1 = = \n";
        assert_eq!(parse_text(text), (Ok(()), Some("=".into())));
        assert_eq!(parse_text("[Section").0, Err(Errno::EBADMSG));
        assert_eq!(parse_text("[a\"b]").0, Err(Errno::EBADMSG));
    });
    assert_eq!(
        messages,
        [
            "4 test:1: Assignment outside of section. Ignoring.",
            "4 test:2: Unknown section 'WarnSection'. Ignoring.",
            "4 test:8: Missing '=', ignoring line.",
            "4 test:9: Missing key name before '=', ignoring line.",
            "4 test:10: Unknown key 'setting2' in section [Section], ignoring.",
            "3 test:1: Invalid section header '[Section'",
            "3 test:1: Section header invalid '[a\"b]'",
        ]
    );
    let r = config_parse_stream(
        None,
        "test",
        &mut &b"[Section]\nsetting1=\xff \n"[..],
        Some(&["Section"]),
        &config_item_table_lookup(SETTING1),
        ConfigParseFlags::empty(),
        &mut None,
    );
    assert_eq!(r, Err(Errno::EINVAL));
}

/// str may have them, but upstream regards them as invalid UTF-8.
#[test]
fn unicode_noncharacters_are_refused() {
    for c in [
        '\u{fffe}',
        '\u{ffff}',
        '\u{1fffe}',
        '\u{10ffff}',
        '\u{fdd0}',
        '\u{fdef}',
    ] {
        for text in [
            format!("[Section]\nsetting1=a{c}"),
            format!("[Section]\n{c}=1"),
            format!("[S{c}]\n"),
        ] {
            let messages = collect_messages(|| {
                assert_eq!(parse_text(&text), (Err(Errno::EINVAL), None), "{text:?}")
            });
            assert!(
                messages[0].contains("String is not UTF-8 clean, ignoring assignment: "),
                "{messages:?}"
            );
        }
        // Comments are not looked at.
        assert_eq!(
            parse_text(&format!("# {c}\n[Section]\nsetting1=1")),
            (Ok(()), Some("1".into()))
        );
    }
    for c in ['\u{fffd}', '\u{fdcf}', '\u{fdf0}', '\u{10fffd}'] {
        assert_eq!(
            parse_text(&format!("[Section]\nsetting1={c}")),
            (Ok(()), Some(c.into()))
        );
    }
}

struct TempDir(String);

impl TempDir {
    fn new() -> Self {
        Self(crate::tmpfile_util::mkdtemp_malloc(None).unwrap())
    }

    fn write(&self, path: &str, content: &str) {
        let path = std::path::Path::new(&self.0).join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn symlink(&self, target: &str, path: &str) {
        let path = std::path::Path::new(&self.0).join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(target, path).unwrap();
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, Default, PartialEq)]
struct Letters {
    a: Option<String>,
    b: Option<String>,
    c: Option<String>,
    d: Option<String>,
    e: Option<String>,
    f: Option<String>,
}

crate::config_items! {
    fn letters_lookup(l: &mut Letters) {
        "A": config_parse_string => l.a;
        "B": config_parse_string => l.b;
        "C": config_parse_string => l.c;
        "D": config_parse_string => l.d;
        "E": config_parse_string => l.e;
        "F": config_parse_string => l.f;
    }
}

#[test]
fn dropins_override_the_main_file() {
    let root = TempDir::new();
    let d = "kernel/install.conf";
    root.write(&format!("usr/lib/{d}"), "A=!!!"); // hidden by the next one
    root.write(&format!("usr/local/lib/{d}"), "A=aaa");
    root.write(&format!("usr/local/lib/{d}.d/drop1.conf"), "B=bbb");
    root.write(&format!("usr/local/lib/{d}.d/drop2.conf"), "C=c1");
    root.write(&format!("usr/lib/{d}.d/drop2.conf"), "C=c2"); // hidden
    root.write(&format!("run/{d}.d/drop3.conf"), "D=ddd");
    root.write(&format!("etc/{d}.d/drop4.conf"), "E=eee");

    // Symlinks that are of use relative to the root directory only.
    for path in [
        "usr/lib/kernel/install*.conf",
        "usr/local/lib/kernel/install*.conf",
        "usr/local/lib/kernel/install*.conf.d/drop1.conf",
        "usr/local/lib/kernel/install*.conf.d/drop2.conf",
        "usr/lib/kernel/install*.conf.d/drop2.conf",
        "run/kernel/install*.conf.d/drop3.conf",
        "etc/kernel/install*.conf.d/drop4.conf",
    ] {
        root.symlink(
            &format!("/{}", path.replace('*', "")),
            &path.replace('*', "2"),
        );
    }

    let expected = Letters {
        a: Some("aaa".into()),
        b: Some("bbb".into()),
        c: Some("c1".into()),
        d: Some("ddd".into()),
        e: Some("eee".into()),
        f: None,
    };
    for file in ["kernel/install.conf", "kernel/install2.conf"] {
        let mut letters = Letters::default();
        let files = config_parse_standard_file_with_dropins_full(
            Some(&root.0),
            None,
            file,
            None,
            &config_item_perf_lookup(letters_lookup),
            ConfigParseFlags::WARN,
            &mut letters,
        )
        .unwrap();
        assert_eq!(letters, expected);
        assert_eq!(files.dropin_files.len(), 4);
        assert_eq!(files.stats_by_path.len(), 5);
        assert!(stats_by_path_equal(
            &files.stats_by_path,
            &files.stats_by_path
        ));
        assert!(!stats_by_path_equal(
            &files.stats_by_path,
            &StatsByPath::new()
        ));
    }
}

#[test]
fn a_missing_file_is_no_error() {
    let mut letters = Letters::default();
    let r = config_parse(
        None,
        "/nonexistent/file",
        None,
        None,
        &config_item_perf_lookup(letters_lookup),
        ConfigParseFlags::WARN,
        &mut letters,
    );
    assert!(matches!(r, Ok(None)));
}

#[test]
fn tables_work_for_data_with_a_lifetime() {
    struct Loader<'a> {
        names: &'a mut Vec<String>,
    }
    fn parse_name(c: &ParseContext<'_>, l: &mut Loader<'_>, prefix: &str) -> Result<bool> {
        l.names.push(format!("{prefix}{}", c.rvalue));
        Ok(true)
    }
    crate::config_items! {
        /// Settings of units.
        fn lookup<'a>(l: &mut Loader<'a>) {
            "Unit.Before": |c, l| parse_name(c, l, "before ");
            "Unit.After": |c, l| parse_name(c, l, "after ");
            "Unit.Names": config_parse_strv, 1 => *l.names;
            "Unit.Gone": config_parse_warn_compat, Disabled::Legacy as i32;
            "Unit.Known": config_parse_noop;
        }
    }
    let mut names = Vec::new();
    let messages = collect_messages(|| {
        config_parse_stream(
            Some("a.service"),
            "/a.service",
            &mut &b"[Unit]\nAfter=x\nBefore=y\nNames=z z\nGone=1\nKnown=1\n"[..],
            Some(&["Unit"]),
            &config_item_perf_lookup(lookup),
            ConfigParseFlags::empty(),
            &mut Loader { names: &mut names },
        )
        .unwrap();
    });
    assert_eq!(names, ["after x", "before y", "z"]);
    assert_eq!(
        messages,
        ["6 /a.service:5: Support for option Gone= has been removed and it is ignored"]
    );
}

#[test]
fn sections_have_parsers_of_their_own() {
    let parsers = [
        ConfigItem::<Letters> {
            parse: |c, l| config_parse_string(c, &mut l.a),
            ltype: 0,
        },
        ConfigItem::<Letters> {
            parse: |c, l| config_parse_string(c, &mut l.b),
            ltype: ConfigParseStringFlags::ASCII.bits(),
        },
    ];
    let mut letters = Letters::default();
    config_section_parse(&parsers, &context("\u{e4}", 0), &mut letters).unwrap();
    config_section_parse(&parsers, &context("\u{e4}", 1), &mut letters).unwrap();
    assert_eq!((letters.a.as_deref(), letters.b), (Some("\u{e4}"), None));

    let sections = [ConfigSection::new("a", 5), ConfigSection::new("b", 7)];
    assert_eq!(by_section_find_unused_line(&sections, Some("a")), Ok(6));
    assert_eq!(by_section_find_unused_line(&sections, None), Ok(8));
    assert_eq!(by_section_find_unused_line(&sections, Some("c")), Ok(1));
}

#[test]
fn values_that_are_kept_when_the_new_one_is_bad() {
    let mut priority = libc::LOG_DAEMON | libc::LOG_ERR;
    for (value, expected) in [
        ("local3", libc::LOG_LOCAL3),
        ("4", libc::LOG_AUTH),
        ("nope", libc::LOG_AUTH),
    ] {
        config_parse_log_facility(&context(value, 0), &mut priority).unwrap();
        assert_eq!(priority, expected | libc::LOG_ERR, "{value}");
    }

    let mut signal = 0;
    for (value, expected) in [
        ("SIGHUP", libc::SIGHUP),
        ("TERM", libc::SIGTERM),
        ("9", libc::SIGKILL),
        ("", 9),
        ("0", 9),
    ] {
        config_parse_signal(&context(value, 0), &mut signal).unwrap();
        assert_eq!(signal, expected, "{value}");
    }

    let mut personality = 0;
    for (value, expected) in [("", PERSONALITY_INVALID), ("sparc64", PERSONALITY_INVALID)] {
        config_parse_personality(&context(value, 0), &mut personality).unwrap();
        assert_eq!(personality, expected, "{value}");
    }
}

#[test]
fn rlimits_with_the_soft_limit_above_the_hard_one_are_ignored() {
    let mut rl = [None; RLIMIT_MAX];
    for value in ["10:20", "20:10", "x"] {
        config_parse_rlimit(&context(value, libc::RLIMIT_NOFILE as i32), &mut rl).unwrap();
        let l = rl[libc::RLIMIT_NOFILE as usize].unwrap();
        assert_eq!((l.rlim_cur, l.rlim_max), (10, 20), "{value}");
    }
}
