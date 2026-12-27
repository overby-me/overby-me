//! `src/journal/test-journald-syslog.c`

use super::*;
use sd_event::Enabled;

#[test]
fn identifiers() {
    let one = |s: &str, ident: Option<&str>, pid, rest: &str, ret| {
        let (n, i, p) = syslog_parse_identifier(s.as_bytes());
        assert_eq!(
            (n, i.as_deref(), p, &s[n..]),
            (ret, ident.map(str::as_bytes), pid, rest),
            "{s:?}"
        );
    };
    one("pidu[111]: xxx", Some("pidu"), 111, "xxx", 11);
    one("pidu: xxx", Some("pidu"), 0, "xxx", 6);
    one("pidu:  xxx", Some("pidu"), 0, " xxx", 6);
    one("pidu xxx", None, 0, "pidu xxx", 0);
    one("   pidu xxx", None, 0, "   pidu xxx", 0);
    one("", None, 0, "", 0);
    one("  ", None, 0, "  ", 0);
    one(":", Some(""), 0, "", 1);
    one(":  ", Some(""), 0, " ", 2);
    one(" :", Some(""), 0, "", 2);
    one("   pidu:", Some("pidu"), 0, "", 8);
    one("pidu:", Some("pidu"), 0, "", 5);
    one("pidu: ", Some("pidu"), 0, "", 6);
    one("pidu : ", None, 0, "pidu : ", 0);
}

#[test]
fn priorities() {
    for (s, with_facility, expected) in [
        ("", false, None),
        ("<>", false, None),
        ("<>aaa", false, None),
        ("<aaaa>", false, None),
        ("<aaaa>aaa", false, None),
        (" <aaaa>", false, None),
        (" <aaaa>aaa", false, None),
        (" <1>", false, None),
        ("<1>", false, Some(1)),
        ("<7>", false, Some(7)),
        ("<8>", false, None),
        ("<9>", true, Some(9)),
        ("<22>", true, Some(22)),
        ("<111>", false, None),
        ("<111>", true, Some(111)),
    ] {
        assert_eq!(
            syslog_parse_priority(s, 0, with_facility).map(|(p, _)| p),
            expected,
            "{s:?}"
        );
    }
}

#[test]
fn opening_the_socket_again_replaces_the_event_source() {
    let dir = std::env::temp_dir().join(format!("test-journald-syslog-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("dev-log").to_str().unwrap().to_owned();

    let mut m = Manager::new().unwrap();
    manager_open_syslog_socket(&mut m, &path).unwrap();
    let old = m.syslog_event_source.unwrap();
    assert_eq!(m.event.enabled(old), Enabled::On);

    manager_open_syslog_socket(&mut m, &path).unwrap();
    assert_eq!(m.event.enabled(old), Enabled::Off);
    assert_ne!(m.syslog_event_source, Some(old));

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn timestamps() {
    assert_eq!(syslog_skip_timestamp(b"Dec 26 19:35:03 foo: bar"), 16);
    assert_eq!(syslog_skip_timestamp(b"Dec  6  9:35:03 foo: bar"), 16);
    assert_eq!(syslog_skip_timestamp(b"Dec 26 19:35:03"), 0);
    assert_eq!(syslog_skip_timestamp(b"foo: Dec 26 19:35:03 "), 0);
}
