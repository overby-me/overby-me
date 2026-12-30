//! There are no unit tests upstream. These are for the decisions that need neither libpam nor logind.

use std::cell::RefCell;

use sd_basic::capability_util::all_capabilities;
use sd_basic::log::LOG_WARNING;
use sd_userdb::UserRecord;
use sd_varlink::json::Builder;

use crate::systemd::context::{SessionContext, local_display_number, session_context_mangle};
use crate::systemd::register::{Limit, session_limits};
use crate::systemd::{Parameters, parse_argv};

fn parse(args: &[&str]) -> (Parameters, Vec<String>) {
    let warnings = RefCell::new(Vec::new());
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    let p = parse_argv(&args, &|m| warnings.borrow_mut().push(m.to_owned()));
    (p, warnings.into_inner())
}

#[test]
fn arguments() {
    let (p, warnings) = parse(&[
        "class=user",
        "type=x11",
        "desktop=a=b",
        "area=",
        "inhibit=sleep",
        "inhibit-why=x y",
        "debug",
    ]);
    assert_eq!(
        (p.class.as_deref(), p.type_.as_deref(), p.desktop.as_deref()),
        (Some("user"), Some("x11"), Some("a=b"))
    );
    assert_eq!(
        (
            p.area.as_deref(),
            p.inhibit_what.as_deref(),
            p.inhibit_why.as_deref()
        ),
        (Some(""), Some("sleep"), Some("x y"))
    );
    assert!(p.debug && warnings.is_empty());

    let (p, warnings) = parse(&["debug", "debug=no", "area=a/b", "debug=x", "foo", "foo=bar"]);
    assert_eq!(p, Parameters::default());
    assert_eq!(
        warnings,
        [
            "Area name specified among PAM module parameters is not valid, ignoring: a/b",
            "Failed to parse debug= argument, ignoring: x",
            "Unknown parameter 'foo', ignoring.",
            "Unknown parameter 'foo=bar', ignoring.",
        ]
    );
}

#[test]
fn capabilities() {
    let set = |v: &str| {
        parse(&[&format!("default-capability-ambient-set={v}")])
            .0
            .default_capability_ambient_set
    };
    assert_eq!(set("cap_chown,cap_kill"), Some(1 | 1 << 5));
    assert_eq!(set("~cap_chown"), Some(all_capabilities() & !1));
    assert_eq!(set(""), None);
    let (p, warnings) = parse(&[
        "default-capability-bounding-set=cap_chown,nonsense,cap_kill",
        "default-capability-bounding-set=~cap_chown",
    ]);
    assert_eq!(p.default_capability_bounding_set, Some(1 << 5));
    assert_eq!(warnings, ["Unknown capability, ignoring: nonsense"]);
}

fn user(name: &str, uid: u32) -> UserRecord {
    UserRecord::build(Builder::new().string("userName", name).unsigned("uid", uid)).unwrap()
}

fn s(v: &str) -> Option<String> {
    Some(v.to_owned())
}

fn mangle(mut c: SessionContext, ur: &UserRecord) -> (SessionContext, usize) {
    let warnings = RefCell::new(0);
    session_context_mangle(&mut c, ur, &|level, _| {
        *warnings.borrow_mut() += usize::from(level == LOG_WARNING)
    });
    (c, warnings.into_inner())
}

#[test]
fn types_and_classes() {
    let (root, daemon, me) = (user("root", 0), user("daemon", 2), user("me", 1000));
    let context = |service, tty, display, area| SessionContext {
        service: s(service),
        tty: s(tty).filter(|t| !t.is_empty()),
        display: s(display).filter(|t| !t.is_empty()),
        area,
        ..Default::default()
    };
    for (c, ur, type_, class, tty) in [
        (
            context("systemd-user", "x", "", None),
            &me,
            "unspecified",
            "manager",
            None,
        ),
        (
            context("systemd-user", "x", "", None),
            &root,
            "unspecified",
            "manager-early",
            None,
        ),
        (
            context("cron", "cron", "", None),
            &me,
            "unspecified",
            "background",
            None,
        ),
        (context("sshd", "ssh", "", None), &me, "tty", "user", None),
        (context("sshd", "ssh", "", None), &root, "tty", "user", None),
        (
            context("login", "/dev/tty3", "", None),
            &me,
            "tty",
            "user",
            Some("tty3"),
        ),
        (
            context("login", "/dev/tty3", "", None),
            &root,
            "tty",
            "user-early",
            Some("tty3"),
        ),
        (
            context("login", "/dev/tty3", "", None),
            &daemon,
            "tty",
            "user-light",
            Some("tty3"),
        ),
        (
            context("login", "tty3", "", s("a")),
            &me,
            "tty",
            "user-light",
            Some("tty3"),
        ),
        (
            context("login", "tty3", "", s("")),
            &me,
            "tty",
            "user",
            Some("tty3"),
        ),
        (context("xdm", ":77", "", None), &me, "x11", "user", None),
        (
            context("xdm", ":77", "", None),
            &daemon,
            "x11",
            "user",
            None,
        ),
        (
            context("su", "", "", None),
            &me,
            "unspecified",
            "background",
            None,
        ),
        (
            context("su", "", "", None),
            &root,
            "unspecified",
            "background-light",
            None,
        ),
        (
            context("su", "", "", s("a")),
            &me,
            "unspecified",
            "background-light",
            None,
        ),
    ] {
        let what = format!("{c:?} for {:?}", ur.user_name);
        let (c, warnings) = mangle(c, ur);
        assert_eq!(
            (c.type_.as_deref(), c.class.as_deref(), c.tty.as_deref()),
            (Some(type_), Some(class), tty),
            "{what}"
        );
        assert_eq!(warnings, 0, "{what}");
    }
}

#[test]
fn oddities() {
    let me = user("me", 1000);
    let (c, warnings) = mangle(
        SessionContext {
            tty: s("tty1"),
            incomplete: true,
            ..Default::default()
        },
        &me,
    );
    assert_eq!((c.class.as_deref(), warnings), (Some("user-incomplete"), 0));
    let (c, warnings) = mangle(
        SessionContext {
            incomplete: true,
            area: s("a/b"),
            ..Default::default()
        },
        &me,
    );
    assert_eq!(
        (c.class.as_deref(), c.area, warnings),
        (Some("background"), None, 2)
    );
    let (c, _) = mangle(
        SessionContext {
            seat: s("seat7"),
            vtnr: 3,
            ..Default::default()
        },
        &me,
    );
    assert_eq!(c.vtnr, 0);
    for (host, remote) in [("", false), ("localhost", false), ("example.test", true)] {
        assert_eq!(
            mangle(
                SessionContext {
                    remote_host: s(host),
                    ..Default::default()
                },
                &me
            )
            .0
            .remote,
            remote,
            "{host}"
        );
    }
    for (display, number) in [
        (":0", Some("0")),
        (":12.3", Some("12")),
        ("host:0", None),
        (":x", None),
        ("", None),
    ] {
        assert_eq!(local_display_number(display), number, "{display}");
    }
}

#[test]
fn limits() {
    let limits = |c: SessionContext| {
        let warnings = RefCell::new(0);
        let l = session_limits(&c, &|_| *warnings.borrow_mut() += 1);
        (l, warnings.into_inner())
    };
    let c = SessionContext {
        memory_max: s("1G"),
        runtime_max_sec: s("2min"),
        tasks_max: s("7"),
        cpu_weight: s("idle"),
        io_weight: s("100"),
        ..Default::default()
    };
    let expected = vec![
        Limit::U64("MemoryMax", 1 << 30),
        Limit::U64("RuntimeMaxUSec", 120_000_000),
        Limit::U64("TasksMax", 7),
        Limit::U64("CPUWeight", 0),
        Limit::U64("IOWeight", 100),
    ];
    assert_eq!(limits(c), (expected, 0));
    let c = SessionContext {
        memory_max: s("50%"),
        runtime_max_sec: s("infinity"),
        tasks_max: s("infinity"),
        ..Default::default()
    };
    assert_eq!(limits(c), (vec![Limit::U32("MemoryMaxScale", 1 << 31)], 0));
    let c = SessionContext {
        memory_max: s("infinity"),
        tasks_max: s("x"),
        io_weight: s("0"),
        cpu_weight: s(""),
        ..Default::default()
    };
    assert_eq!(limits(c), (vec![Limit::U64("MemoryMax", u64::MAX)], 2));
}
