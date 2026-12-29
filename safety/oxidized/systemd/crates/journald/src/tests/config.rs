//! `src/journal/test-journald-config.c`

use super::*;
use sd_basic::socket_address::{Sockaddr, socket_address_equal, socket_address_verify};

fn context(rvalue: &str) -> ParseContext<'_> {
    ParseContext {
        unit: None,
        filename: "",
        line: 0,
        section: None,
        section_line: 0,
        lvalue: "",
        ltype: 0,
        rvalue,
    }
}

#[test]
fn config_compress() {
    const UNTOUCHED: JournalCompressOptions = JournalCompressOptions {
        enabled: None,
        threshold_bytes: 111,
    };
    let check = |s: &str, enabled, threshold_bytes| {
        let mut conf = UNTOUCHED;
        config_parse_compress(&context(s), &mut conf).unwrap();
        assert_eq!(
            conf,
            JournalCompressOptions {
                enabled,
                threshold_bytes
            },
            "{s:?}"
        );
    };

    for s in ["yes", "y", "true", "t", "on"] {
        check(s, Some(true), u64::MAX);
    }
    for s in ["no", "n", "false", "f", "off"] {
        check(s, Some(false), u64::MAX);
    }

    // These are booleans for compatibility, although they could be sizes.
    check("1", Some(true), u64::MAX);
    check("0", Some(false), u64::MAX);

    check("1B", Some(true), 1);
    check("1K", Some(true), 1024);
    check("1M", Some(true), 1024 * 1024);
    check("1G", Some(true), 1024 * 1024 * 1024);

    check("-1", None, 111);
    check("blah blah", None, 111);
    check("", None, u64::MAX);
}

#[test]
fn config_forward_to_socket() {
    let parse = |s: &str| {
        let mut conf = None;
        config_parse_forward_to_socket(&context(s), &mut conf).unwrap();
        conf
    };
    let check = |s: &str, expected: Sockaddr| {
        let conf = parse(s).unwrap();
        assert!(
            socket_address_equal(
                &conf,
                &SocketAddress {
                    sockaddr: expected,
                    ..conf.clone()
                }
            ),
            "{s}: {conf:?}"
        );
    };

    check(
        "/run/host/journal/socket",
        Sockaddr::Unix("/run/host/journal/socket".into()),
    );
    check(
        "@run/host/journal/socket",
        sd_basic::socket_address::sockaddr_un_set_path("@run/host/journal/socket").unwrap(),
    );
    check(
        "192.168.0.1:1234",
        Sockaddr::from_in_addr("192.168.0.1".parse().unwrap(), 1234),
    );
    check(
        "[2001:db8:4006:812::200e]:8080",
        Sockaddr::from_in_addr("2001:db8:4006:812::200e".parse().unwrap(), 8080),
    );
    check(
        "vsock:123456:654321",
        Sockaddr::Vsock {
            cid: 123456,
            port: 654321,
        },
    );

    for s in [
        "256.123.45.12:1235",
        "252.123.45.12:123500",
        "252.123.45.12:0",
        "252.123.45.12:-1",
        "-1.123.45.12:22",
        "[2001:db8:4006:812::200e]:80800",
        "[1ffff:db8:4006:812::200e]:8080",
        "[-1:db8:4006:812::200e]:8080",
        "[2001:db8:4006:812::200e]:-1",
        "a/b/c",
        "vsock:4294967296:1234",
        "vsock:1234:4294967296",
        "vsock:abcd:1234",
        "vsock:1234:abcd",
        "vsock:1234",
        "",
        "ahh yes sockets, mmh",
    ] {
        assert!(
            parse(s).is_none_or(|a| socket_address_verify(&a, true).is_err()),
            "{s}"
        );
    }
}

/// `src/journal/test-journald-tables.c`
#[test]
fn tables() {
    for s in SplitMode::ALL {
        assert_eq!(SplitMode::from_string(s.as_str()), Some(*s));
    }
    for s in Storage::ALL {
        assert_eq!(Storage::from_string(s.as_str()), Some(*s));
    }
}

#[test]
fn the_command_line_wins_over_the_file_over_credentials() {
    let level = |max_level_store, line_max| JournalConfig {
        max_level_store,
        line_max,
        ..Default::default()
    };
    let merge = |a: &JournalConfig, b: &JournalConfig, c: &JournalConfig| {
        let m = merge_configs(a, b, c, false);
        (m.max_level_store, m.line_max)
    };
    let none = JournalConfig::default();
    assert_eq!(
        merge(&level(1, 0), &level(2, 100), &level(3, 200)),
        (1, 100)
    );
    assert_eq!(merge(&none, &none, &level(3, 200)), (3, 200));
    assert_eq!(merge(&none, &none, &none), (LOG_DEBUG, DEFAULT_LINE_MAX));
}

#[test]
fn journals_are_kept_unless_the_build_or_the_configuration_say_otherwise() {
    let none = JournalConfig::default();
    let storage = |c: &JournalConfig| merge_configs(&none, c, &none, false).storage;
    assert_eq!(storage(&none).as_str(), JOURNAL_STORAGE_DEFAULT);
    let auto = JournalConfig {
        storage: Some(Storage::Auto),
        ..Default::default()
    };
    assert_eq!(storage(&auto), Storage::Auto);
}

#[test]
fn command_line_options() {
    let mut c = JournalConfig::default();
    for (key, value) in [
        ("systemd.journald.forward_to_console", None),
        ("systemd.journald.forward-to-wall", Some("no")),
        ("systemd.journald.forward_to_kmsg", Some("maybe")),
        ("systemd.journald.max_level_store", Some("err")),
        ("systemd.journald.max_level_syslog", None),
        ("systemd.journald.nonsense", None),
        ("quiet", None),
    ] {
        parse_proc_cmdline_item(key, value, &mut c).unwrap();
    }
    assert_eq!(
        (c.forward_to_console, c.forward_to_wall, c.forward_to_kmsg),
        (Some(true), Some(false), None)
    );
    assert_eq!((c.max_level_store, c.max_level_syslog), (LOG_ERR, -1));
}
