//! `src/test/test-load-fragment.c`, without the parts about `install.c` and `install-printf.c`.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use sd_basic::capability_util::cap_test_all;
use sd_basic::conf_parser::{ParseContext, set_log_syntax_callback};
use sd_basic::fileio::LONG_LINE_MAX;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::nsflags::NAMESPACE_FLAGS_INITIAL;
use sd_basic::open_file::{OpenFile, OpenFileFlags};
use sd_basic::pcre2_util::dlopen_pcre2;
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::time::{USEC_PER_MSEC, USEC_PER_SEC};

use super::*;
use crate::cgroup::{CGROUP_LIMIT_MAX, CGroupContext, CGroupDeviceAllow, CGroupDevicePermissions};
use crate::execute::{ExecCommandFlags, ExecContext, RLIMIT_MAX};
use crate::manager::{ManagerTestRunFlags, manager_new, manager_startup};
use crate::service::{
    SERVICE_REFRESH_ON_RELOAD_DEFAULT, ServiceExecCommand, ServiceRefreshOnReload,
    service_refresh_on_reload_from_string_many, service_refresh_on_reload_to_strv,
};
use crate::unit::unit_new_for_name;

fn context<'a>(lvalue: &'a str, ltype: i32, rvalue: &'a str) -> ParseContext<'a> {
    ParseContext {
        unit: None,
        filename: "fake",
        line: 1,
        section: Some("section"),
        section_line: 1,
        lvalue,
        ltype,
        rvalue,
    }
}

/// `None` where a manager cannot run at all, in a build sandbox without cgroups or privileges.
fn manager_with_unit(name: &str) -> Option<(Box<Manager>, UnitIdx)> {
    let flags = ManagerTestRunFlags::MINIMAL | ManagerTestRunFlags::DONT_OPEN_EXECUTOR;
    let mut m = match manager_new(RuntimeScope::User, flags) {
        Ok(m) => m,
        Err(e @ (Errno::EPERM | Errno::EACCES | Errno::EROFS | Errno::ENOMEDIUM)) => {
            eprintln!("skipped: manager_new: {e}");
            return None;
        }
        Err(e) => panic!("manager_new: {e}"),
    };
    manager_startup(&mut m, None, None, Default::default(), None).unwrap();
    let u = unit_new_for_name(&mut m, name).unwrap();
    Some((m, u))
}

/// Calls `f`, and returns how many warnings it logged.
fn count_syntax_warnings(f: impl FnOnce()) -> u32 {
    let n = Rc::new(Cell::new(0));
    let counter = n.clone();
    set_log_syntax_callback(Some(Box::new(move |message| {
        if message.level <= LOG_WARNING {
            counter.set(counter.get() + 1);
        }
    })));
    f();
    set_log_syntax_callback(None);
    n.get()
}

/// The commands that `rvalue` adds, as path, arguments, and whether failure is ignored.
type Commands<'a> = &'a [(&'a str, &'a [&'a str], bool)];

#[test]
fn exec_commands() {
    let Some((mut m, u)) = manager_with_unit("foobar.service") else {
        return;
    };
    let mut check = |rvalue: &str, expected: Result<Commands<'_>>| {
        let list =
            |m: &Manager| m[u].service().exec_command[ServiceExecCommand::Start as usize].clone();
        let before = list(&m).len();
        let r = config_parse_exec(&context("ExecStart", 0, rvalue), &mut m, u, |u| {
            &mut u.service_mut().exec_command[ServiceExecCommand::Start as usize]
        });
        assert_eq!(r.map(drop), expected.map(drop), "{rvalue}");
        let added: Vec<_> = list(&m)[before..]
            .iter()
            .map(|c| {
                (
                    c.path.clone(),
                    c.argv.clone(),
                    c.flags.contains(ExecCommandFlags::IGNORE_FAILURE),
                )
            })
            .collect();
        let expected: Vec<_> = expected
            .unwrap_or_default()
            .iter()
            .map(|(path, argv, ignore)| {
                (
                    path.to_string(),
                    argv.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                    *ignore,
                )
            })
            .collect();
        assert_eq!(added, expected, "{rvalue}");
    };
    let bad = Err(Errno::ENOEXEC);
    let ignored: Result<Commands<'_>> = Ok(&[]);

    check("/RValue r1", Ok(&[("/RValue", &["/RValue", "r1"], false)]));
    check(
        "/RValue///slashes r1///",
        Ok(&[("/RValue/slashes", &["/RValue///slashes", "r1///"], false)]),
    );
    check("/RValue/ argv0 r1", bad);
    check(
        "@/RValue///slashes2 ///argv0 r1",
        Ok(&[("/RValue/slashes2", &["///argv0", "r1"], false)]),
    );
    check("@/RValue", bad);
    check(
        "-@/RValue///slashes3 argv0a r1",
        Ok(&[("/RValue/slashes3", &["argv0a", "r1"], true)]),
    );
    check(
        "@-/RValue///slashes4 argv0b r1",
        Ok(&[("/RValue/slashes4", &["argv0b", "r1"], true)]),
    );
    // A modifier can be there only once.
    check("--/RValue argv0 r1", ignored);
    check("-@-/RValue argv0 r1", ignored);

    let two: Commands<'_> = &[
        ("/RValue", &["argv0", "r1"], true),
        ("/goo/goo", &["/goo/goo", "boo"], false),
    ];
    check("-@/RValue argv0 r1 ; /goo/goo boo", Ok(two));
    check("-@/RValue argv0 r1 ; ; /goo/goo boo", Ok(two));
    check("-@/RValue argv0 r1 ; ", Ok(&two[..1]));
    check("-@/RValue argv0 r1 ;", Ok(&two[..1]));
    check(
        "-@/RValue argv0 r1 ';'",
        Ok(&[("/RValue", &["argv0", "r1", ";"], true)]),
    );
    check(
        r"/bin/find \;",
        Ok(&[("/bin/find", &["/bin/find", ";"], false)]),
    );
    check(
        r"/sbin/find \; /x",
        Ok(&[("/sbin/find", &["/sbin/find", ";", "/x"], false)]),
    );
    check(
        r"/sbin/find \;x",
        Ok(&[("/sbin/find", &["/sbin/find", r"\;x"], false)]),
    );
    check(
        r"/bin/find \073",
        Ok(&[("/bin/find", &["/bin/find", ";"], false)]),
    );
    check(
        r#"/bin/find ";""#,
        Ok(&[("/bin/find", &["/bin/find", ";"], false)]),
    );
    check(
        r#"/sbin/find ";" /x"#,
        Ok(&[("/sbin/find", &["/sbin/find", ";", "/x"], false)]),
    );

    let daemon = "/PATH WITH SPACES/daemon";
    let whole = "/PATH WITH SPACES/daemon -1 -2";
    check(
        r#""/PATH WITH SPACES/daemon" -1 -2"#,
        Ok(&[(daemon, &[daemon, "-1", "-2"], false)]),
    );
    check(
        r#""/PATH WITH SPACES/daemon -1 -2""#,
        Ok(&[(whole, &[whole], false)]),
    );
    check(
        r#""/PATH WITH SPACES/daemon" "-1" '-2'"#,
        Ok(&[(daemon, &[daemon, "-1", "-2"], false)]),
    );
    check(
        r#""/PATH\sWITH\sSPACES/daemon" '-1 -2'"#,
        Ok(&[(daemon, &[daemon, "-1 -2"], false)]),
    );
    check(
        r#""/PATH\x20WITH\x20SPACES/daemon" "-1 -2""#,
        Ok(&[(daemon, &[daemon, "-1 -2"], false)]),
    );

    for c in r#"abfnrtv\'"x"#.chars() {
        check(&format!(r"/path\{c}"), bad);
    }
    check(r"/path\s", Ok(&[("/path ", &["/path "], false)]));
    check(
        r"/bin/grep '\w+\K'",
        Ok(&[("/bin/grep", &["/bin/grep", r"\w+\K"], false)]),
    );
    check(r"/path\", bad);
    check("/path 'foo", bad);
    check(r"/path 'foo\", bad);
    check("- /path", ignored);
    check("-", ignored);

    let long = "x".repeat(LONG_LINE_MAX - 100 - "/bin/echo ".len() - 1);
    check(
        &format!("/bin/echo {long}"),
        Ok(&[("/bin/echo", &["/bin/echo", &long], false)]),
    );

    config_parse_exec(&context("ExecStart", 0, ""), &mut m, u, |u| {
        &mut u.service_mut().exec_command[ServiceExecCommand::Start as usize]
    })
    .unwrap();
    assert!(m[u].service().exec_command[ServiceExecCommand::Start as usize].is_empty());
}

#[test]
fn exec_command_modifiers() {
    use ExecCommandFlags as F;
    let Some((mut m, u)) = manager_with_unit("foobar.service") else {
        return;
    };
    let mut parse = |rvalue: &str| {
        let r = config_parse_exec(&context("ExecStart", 0, rvalue), &mut m, u, |u| {
            &mut u.service_mut().exec_command[ServiceExecCommand::Start as usize]
        });
        r.map(|_| {
            m[u].service_mut().exec_command[ServiceExecCommand::Start as usize]
                .pop()
                .unwrap()
        })
    };
    assert_eq!(parse("+/a").unwrap().flags, F::FULLY_PRIVILEGED);
    assert_eq!(parse("!/a").unwrap().flags, F::NO_SETUID);
    assert_eq!(parse("!!/a").unwrap().flags, F::empty());
    assert_eq!(
        parse("-:/a").unwrap().flags,
        F::IGNORE_FAILURE | F::NO_ENV_EXPAND
    );
    assert_eq!(parse("+!/a").unwrap_err(), Errno::ENOEXEC);
    assert_eq!(parse("!!!/a").unwrap_err(), Errno::ENOEXEC);

    let c = parse("|echo $HOME").unwrap();
    assert_eq!((c.path.as_str(), c.flags), ("/bin/sh", F::VIA_SHELL));
    assert_eq!(c.argv, ["sh", "echo", "$HOME"]);
    assert_eq!(parse("|@").unwrap().argv, ["-sh"]);
    // The user can have any name for a program that is looked up.
    assert_eq!(parse("true --%p").unwrap().argv, ["true", "--foobar"]);
}

#[test]
fn bind_paths() {
    let Some((mut m, u)) = manager_with_unit("foobar.service") else {
        return;
    };
    let c = context("BindReadOnlyPaths", 0, "  /usr/bin  /usr/lib     /lib64   ");
    let warnings = count_syntax_warnings(|| {
        config_parse_bind_paths(&c, &mut m, u).unwrap();
    });
    assert_eq!(warnings, 0);
    let mounts = &m[u].exec().bind_mounts;
    assert_eq!(
        mounts.iter().map(|b| b.source.as_str()).collect::<Vec<_>>(),
        ["/usr/bin", "/usr/lib", "/lib64"]
    );
    for b in mounts {
        assert_eq!(b.destination, b.source);
        assert!(b.read_only && b.recursive && !b.ignore_enoent);
    }

    let c = context("BindPaths", 0, "-/a:/b:norbind /c:/d:bad /e:/f:rbind:more");
    let warnings = count_syntax_warnings(|| {
        config_parse_bind_paths(&c, &mut m, u).unwrap();
    });
    assert_eq!(warnings, 2);
    let mounts = &m[u].exec().bind_mounts;
    assert_eq!(mounts.len(), 4);
    let b = &mounts[3];
    assert_eq!((b.source.as_str(), b.destination.as_str()), ("/a", "/b"));
    assert!(!b.read_only && !b.recursive && b.ignore_enoent);
}

#[test]
fn log_extra_fields() {
    let Some((mut m, u)) = manager_with_unit("foobar.service") else {
        return;
    };
    let mut check = |rvalue: &str, expected: &[&str]| {
        config_parse_log_extra_fields(&context("LValue", 0, rvalue), &mut m, u).unwrap();
        let expected: Vec<_> = expected.iter().map(|s| s.as_bytes()).collect();
        assert_eq!(m[u].exec().log_extra_fields, expected);
    };
    check(
        "FOO=BAR \"QOOF=quux '  ' \"",
        &["FOO=BAR", "QOOF=quux '  ' "],
    );
    check(
        "FOO2=BAR2 QOOF2=quux '  '",
        &["FOO=BAR", "QOOF=quux '  ' ", "FOO2=BAR2", "QOOF2=quux"],
    );
    check(
        "_TRUSTED=1 lower=1 NOVALUE",
        &["FOO=BAR", "QOOF=quux '  ' ", "FOO2=BAR2", "QOOF2=quux"],
    );
    check("", &[]);
}

#[test]
fn capability_set() {
    const NET_ADMIN: u64 = 1 << 12;
    const NET_RAW: u64 = 1 << 13;
    let mut set = 0;
    let mut parse = |rvalue: &str| {
        config_parse_capability_set(&context("CapabilityBoundingSet", 0, rvalue), &mut set)
            .unwrap();
        set
    };
    assert_eq!(parse("CAP_NET_RAW"), NET_RAW);
    assert_eq!(parse("CAP_NET_ADMIN"), NET_RAW | NET_ADMIN);
    assert_eq!(parse("~CAP_NET_ADMIN"), NET_RAW);
    assert_eq!(parse(""), 0);
    assert!(cap_test_all(parse("~")));

    let mut set = 0;
    let rvalue = "  'CAP_NET_RAW' WAT_CAP??? CAP_NET_ADMIN CAP'_trailing_garbage";
    config_parse_capability_set(&context("CapabilityBoundingSet", 0, rvalue), &mut set).unwrap();
    assert_eq!(set, NET_RAW | NET_ADMIN);
}

#[test]
fn rlimits() {
    let mut rl = [None; RLIMIT_MAX];
    let mut check = |resource: u32, rvalue: &str, expected: Option<(u64, u64)>| {
        config_parse_rlimit(&context("Limit", resource as i32, rvalue), &mut rl).unwrap();
        let limit = rl[resource as usize].map(|l: libc::rlimit| (l.rlim_cur, l.rlim_max));
        assert_eq!(limit, expected, "{rvalue}");
    };
    let infinity = Some((libc::RLIM_INFINITY, libc::RLIM_INFINITY));

    check(libc::RLIMIT_NOFILE, "55", Some((55, 55)));
    check(libc::RLIMIT_NOFILE, "55:66", Some((55, 66)));
    check(libc::RLIMIT_NOFILE, "infinity", infinity);
    check(libc::RLIMIT_NOFILE, "infinity:infinity", infinity);
    check(libc::RLIMIT_NOFILE, "10:20", Some((10, 20)));
    for bad in ["10:20:30", "wat:wat", "66:wat", "200:100"] {
        check(libc::RLIMIT_NOFILE, bad, Some((10, 20)));
    }

    check(libc::RLIMIT_CPU, "56", Some((56, 56)));
    check(libc::RLIMIT_CPU, "57s", Some((57, 57)));
    check(libc::RLIMIT_CPU, "40s:1m", Some((40, 60)));
    check(libc::RLIMIT_CPU, "infinity", infinity);
    check(libc::RLIMIT_CPU, "1234ms", Some((2, 2)));

    check(libc::RLIMIT_RTTIME, "58", Some((58, 58)));
    check(libc::RLIMIT_RTTIME, "58:60", Some((58, 60)));
    check(
        libc::RLIMIT_RTTIME,
        "59s",
        Some((59 * USEC_PER_SEC, 59 * USEC_PER_SEC)),
    );
    check(
        libc::RLIMIT_RTTIME,
        "59s:123s",
        Some((59 * USEC_PER_SEC, 123 * USEC_PER_SEC)),
    );
    check(libc::RLIMIT_RTTIME, "infinity", infinity);
    check(libc::RLIMIT_RTTIME, "infinity:infinity", infinity);
    check(
        libc::RLIMIT_RTTIME,
        "2345ms",
        Some((2345 * USEC_PER_MSEC, 2345 * USEC_PER_MSEC)),
    );
}

#[test]
fn pass_environ() {
    let Some((mut m, u)) = manager_with_unit("foobar.service") else {
        return;
    };
    let mut check = |rvalue: &str, expected: &[&str]| {
        let c = context("PassEnvironment", 0, rvalue);
        config_parse_pass_environ(&c, &mut m, u, |u| &mut u.exec_mut().pass_environment).unwrap();
        assert_eq!(m[u].exec().pass_environment, expected);
    };
    check("A B", &["A", "B"]);
    check("", &[]);
    check(
        r"'invalid name' 'normal_name' A=1 'special_name$$' \",
        &["normal_name"],
    );
}

#[test]
fn environ() {
    let Some((mut m, u)) = manager_with_unit("foobar.service") else {
        return;
    };
    let mut check = |rvalue: &str, expected: &[&str]| {
        let c = context("Environment", 0, rvalue);
        config_parse_environ(&c, &mut m, u, |u| &mut u.exec_mut().environment).unwrap();
        assert_eq!(m[u].exec().environment, expected);
    };
    check(
        r#"A=1 "B=two words" 'C="q"' D=\x41"#,
        &["A=1", "B=two words", "C=\"q\"", "D=A"],
    );
    // The last one wins, and 1X is not a name.
    check(
        "A=%n 1X=3",
        &["A=foobar.service", "B=two words", "C=\"q\"", "D=A"],
    );
    check("", &[]);
    // Only the word that is not text is left out, not all that follow.
    check(r"A=\xff B=1", &["B=1"]);
}

#[test]
fn unit_env_file() {
    let Some((mut m, u)) = manager_with_unit("foobar.service") else {
        return;
    };
    let mut check = |rvalue: &str, expected: &[&str]| {
        let c = context("EnvironmentFile", 0, rvalue);
        config_parse_unit_env_file(&c, &mut m, u, |u| &mut u.exec_mut().environment_files).unwrap();
        assert_eq!(m[u].exec().environment_files, expected);
    };
    check("not-absolute", &[]);
    check("/absolute1", &["/absolute1"]);
    check("/absolute2", &["/absolute1", "/absolute2"]);
    check("", &[]);
    check("/path/%n.conf", &["/path/foobar.service.conf"]);
    check(
        "-/path//optional",
        &["/path/foobar.service.conf", "-/path/optional"],
    );
}

#[test]
fn dump_lists_every_section_once_and_hides_legacy_settings() {
    let mut s = String::new();
    unit_dump_config_items(&mut s);
    let sections: Vec<_> = s.lines().filter(|l| l.starts_with('[')).collect();
    assert_eq!(
        sections,
        [
            "[Unit]",
            "[Service]",
            "[Socket]",
            "[Mount]",
            "[Automount]",
            "[Swap]",
            "[Timer]",
            "[Path]",
            "[Slice]",
            "[Scope]",
            "[Install]"
        ]
    );
    assert!(s.starts_with("[Unit]\nDescription=STRING\nDocumentation=URL\n"));
    assert!(s.contains("\nExecStart=PATH [ARGUMENT [...]]\n"));
    assert!(!s.contains("CPUShares"));
    assert!(lookup(Some("Slice"), "CPUShares").is_some());
}

#[test]
fn memory_limit() {
    const DUMMY: u64 = 3;
    type Field = (&'static str, fn(&CGroupContext) -> u64, u64, u64);
    let fields: [Field; 4] = [
        ("MemoryMin", |c| c.memory_min, 0, 0),
        ("MemoryLow", |c| c.memory_low, 0, 0),
        ("MemoryHigh", |c| c.memory_high, CGROUP_LIMIT_MAX, DUMMY),
        ("MemoryMax", |c| c.memory_max, CGROUP_LIMIT_MAX, DUMMY),
    ];
    for (name, get, empty, zero) in fields {
        for (value, expected) in [
            ("", empty),
            ("0", zero),
            ("10", 10),
            ("infinity", CGROUP_LIMIT_MAX),
        ] {
            let mut c = CGroupContext {
                memory_min: DUMMY,
                memory_low: DUMMY,
                memory_high: DUMMY,
                memory_max: DUMMY,
                ..Default::default()
            };
            config_parse_memory_limit(&context(name, 1, value), &mut c).unwrap();
            assert_eq!(get(&c), expected, "{name}={value}");
        }
    }
}

#[test]
fn device_allow() {
    use CGroupDevicePermissions as P;
    let Some((mut m, u)) = manager_with_unit("null.service") else {
        return;
    };
    // The last one comes first.
    let mut check = |rvalue: &str, n: usize, last: Option<(&str, P)>| {
        config_parse_device_allow(&context("DeviceAllow", 0, rvalue), &mut m, u).unwrap();
        let l = &m[u].cgroup().device_allow;
        let last = last.map(|(path, permissions)| CGroupDeviceAllow {
            path: path.into(),
            permissions,
        });
        assert_eq!((l.len(), l.first()), (n, last.as_ref()), "{rvalue}");
    };
    check("/dev/%N rw", 1, Some(("/dev/null", P::READ | P::WRITE)));
    let pts = Some(("char-pts", P::all()));
    check("char-pts rwm", 2, pts);
    check("%Q rw", 2, pts);
    check("/dev/zero invalid", 2, pts);
    check("/dev/zero", 3, Some(("/dev/zero", P::all())));
    check("", 0, None);
}

#[test]
fn instance_specifier_superset() {
    for s in [
        "foobar@a%i",
        "foobar@%ia",
        "foobar@%n",
        "foobar@%n.service",
        "foobar@%N",
        "foobar@%N.service",
        "foobar@baz.%N.service",
        "@%N.service",
        "@%N",
        "@%a%N",
    ] {
        assert!(contains_instance_specifier_superset(s), "{s}");
    }
    for s in [
        "foobar@%i.service",
        "foobar%ia.service",
        "foobar@%%n.service",
        "foobar@baz.service",
        "%N.service",
        "%N",
        "@%aN",
        "@%a%b",
    ] {
        assert!(!contains_instance_specifier_superset(s), "{s}");
    }
}

#[test]
fn recursive_template_dependency() {
    let Some((mut m, u)) = manager_with_unit("foobar@1.service") else {
        return;
    };
    m[u].fragment_path = Some("/foobar@.service".into());
    m.unit_id_map = Some(HashMap::from([
        (
            "foobar@foobar@123.service".into(),
            "/foobar@.service".into(),
        ),
        ("foobar@foobar@456.service".into(), "/custom.service".into()),
    ]));
    m.unit_name_map = Some(HashMap::new());

    let instance = "foobar@foobar@123.service";
    for (name, format, expected) in [
        (instance, "foobar@%N.service", true),
        (instance, "foobar@%n.service", true),
        (instance, "foobar@a%i.service", true),
        (instance, "foobar@%ia.service", true),
        (instance, "foobar@%x%n.service", true),
        // Exactly the instance, another specifier, none.
        (instance, "foobar@%i.service", false),
        (instance, "foobar@%xn.service", false),
        (instance, "foobar@foobar@123.service", false),
        // Another unit file, none, another prefix, another type.
        ("foobar@foobar@456.service", "foobar@%n.service", false),
        ("foobar@foobar@789.service", "foobar@%n.service", false),
        ("quux@foobar@123.service", "quux@%n.service", false),
        ("foobar@foobar@123.mount", "foobar@%n.mount", false),
    ] {
        assert_eq!(
            unit_is_likely_recursive_template_dependency(&m, u, name, format),
            Ok(expected),
            "{name} {format}"
        );
    }
}

#[test]
fn log_filter_patterns() {
    if let Err(e) = dlopen_pcre2(LOG_DEBUG) {
        eprintln!("skipped: libpcre2 is not available: {e}");
        return;
    }
    let mut c = ExecContext::default();
    for (regex, allowed, denied) in [
        ("", 0, 0),
        (".*", 1, 0),
        ("~.*", 1, 1),
        ("", 0, 0),
        ("~.*", 0, 1),
        ("[.*", 0, 1),
        (".*gg.*", 1, 1),
        ("~.*", 1, 1),
        ("[.*", 1, 1),
        (r"\x7ehello", 2, 1),
        ("", 0, 0),
        ("~foobar", 0, 1),
        // Things that not all engines know.
        (r"(?=a)(b)\1", 1, 1),
    ] {
        config_parse_log_filter_patterns(&context("LogFilterPatterns", 1, regex), &mut c).unwrap();
        let (a, d) = (
            &c.log_filter_allowed_patterns,
            &c.log_filter_denied_patterns,
        );
        assert_eq!((a.len(), d.len()), (allowed, denied), "{regex}");
        assert!(a.iter().chain(d).all(|p| !p.starts_with('~')));
    }
}

#[test]
fn open_files() {
    let file = |fdname: &str| OpenFile {
        path: "/proc/1/ns/mnt".into(),
        fdname: fdname.into(),
        flags: OpenFileFlags::READ_ONLY,
    };
    let mut l = Vec::new();
    let mut parse = |rvalue: &str| {
        config_parse_open_file(&context("OpenFile", 0, rvalue), &mut l).unwrap();
        l.clone()
    };
    assert_eq!(
        parse("/proc/1/ns/mnt:host-mount-namespace:read-only"),
        [file("host-mount-namespace")]
    );
    assert_eq!(
        parse("/proc/1/ns/mnt::read-only"),
        [file("host-mount-namespace"), file("mnt")]
    );
    assert_eq!(parse(""), []);
}

#[test]
fn service_refresh_on_reload() {
    use ServiceRefreshOnReload as F;
    let flags = service_refresh_on_reload_from_string_many("extensions").unwrap();
    assert_eq!(
        (flags, service_refresh_on_reload_to_strv(flags)),
        (F::EXTENSIONS, vec!["extensions".into()])
    );
    let flags = service_refresh_on_reload_from_string_many("credentials extensions").unwrap();
    assert_eq!(flags, F::all());
    assert_eq!(
        service_refresh_on_reload_to_strv(flags),
        ["extensions", "credentials"]
    );
    assert_eq!(
        service_refresh_on_reload_from_string_many("hoge"),
        Err(Errno::EINVAL)
    );

    let Some((mut m, u)) = manager_with_unit("foobar.service") else {
        return;
    };
    assert!(!m[u].service().refresh_on_reload_set);
    let mut parse = |rvalue: &str| {
        config_parse_service_refresh_on_reload(&context("RefreshOnReload", 0, rvalue), &mut m, u)
            .unwrap();
        let s = m[u].service();
        s.refresh_on_reload_set.then_some(s.refresh_on_reload_flags)
    };
    assert_eq!(parse("no"), Some(F::empty()));
    assert_eq!(parse("yes"), Some(F::all()));
    assert_eq!(parse("~extensions"), Some(F::all() - F::EXTENSIONS));
    assert_eq!(parse("~extensions credentials"), Some(F::empty()));
    assert_eq!(parse(""), None);
    assert_eq!(
        parse("~extensions"),
        Some(SERVICE_REFRESH_ON_RELOAD_DEFAULT - F::EXTENSIONS)
    );
}

/// The rules for merging assignments, which the C test suite covers in integration tests only.
#[test]
fn syscall_filter_merging() {
    let mut e = ExecContext::default();
    let mut parse = |rvalue: &str| {
        config_parse_syscall_filter(&context("SystemCallFilter", 0, rvalue), &mut e).unwrap();
        (e.syscall_allow_list, e.syscall_filter.clone())
    };
    let read = libc::SYS_read as i32;
    let uname = libc::SYS_uname as i32;
    let execve = libc::SYS_execve as i32;

    // An allow list includes what every program needs.
    let (allow, l) = parse("read");
    assert!(
        allow && l.get(&read) == Some(&-1) && l.contains_key(&execve) && !l.contains_key(&uname)
    );
    let (allow, l) = parse("~read");
    assert!(allow && !l.contains_key(&read) && l.contains_key(&execve));
    // With an error a call stays on the allow list.
    assert_eq!(parse("~read:EPERM").1.get(&read), Some(&libc::EPERM));

    assert_eq!(parse("").1.len(), 0);
    let (allow, l) = parse("~uname:EILSEQ read");
    assert_eq!(
        (allow, l.len(), l.get(&uname), l.get(&read)),
        (false, 2, Some(&libc::EILSEQ), Some(&-1))
    );
    // Nothing is left, but it still is a deny list.
    assert_eq!(parse("uname read").1.len(), 0);
    let (allow, l) = parse("uname");
    assert_eq!((allow, l.len()), (false, 0));
    // Not known, bad error, error in an allow list.
    assert_eq!(parse("~no_such_call uname:NOSUCHERROR").1.len(), 0);
    assert_eq!(parse("read:EPERM").1.len(), 0);
}

#[test]
fn namespace_flags() {
    const NET: u64 = libc::CLONE_NEWNET as u64;
    const IPC: u64 = libc::CLONE_NEWIPC as u64;
    const USER: u64 = libc::CLONE_NEWUSER as u64;
    let all = sd_basic::nsflags::NAMESPACE_FLAGS_ALL;
    let mut flags = NAMESPACE_FLAGS_INITIAL;
    let mut parse = |lvalue: &str, rvalue: &str| {
        config_parse_namespace_flags(&context(lvalue, 0, rvalue), &mut flags).unwrap();
        flags
    };
    // What is retained, so the meaning of the boolean is the other way round.
    assert_eq!(parse("RestrictNamespaces", "yes"), 0);
    assert_eq!(parse("RestrictNamespaces", "no"), all);
    assert_eq!(parse("RestrictNamespaces", ""), NAMESPACE_FLAGS_INITIAL);
    assert_eq!(parse("RestrictNamespaces", "net"), NET);
    assert_eq!(parse("RestrictNamespaces", "ipc"), NET | IPC);
    assert_eq!(parse("RestrictNamespaces", "~net"), IPC);
    assert_eq!(parse("RestrictNamespaces", ""), NAMESPACE_FLAGS_INITIAL);
    assert_eq!(parse("RestrictNamespaces", "~net"), all & !NET);
    parse("RestrictNamespaces", "");

    assert_eq!(parse("DelegateNamespaces", "yes"), all & !USER);
    assert_eq!(parse("DelegateNamespaces", "no"), 0);
    assert_eq!(parse("DelegateNamespaces", "net"), NET);
    assert_eq!(parse("DelegateNamespaces", "user"), NET);
}

#[test]
fn stdin_data() {
    let Some((mut m, u)) = manager_with_unit("foobar.service") else {
        return;
    };
    config_parse_exec_input_text(&context("StandardInputText", 0, r"a\tb %p"), &mut m, u).unwrap();
    // Escapes can produce bytes that are not text.
    config_parse_exec_input_text(&context("StandardInputText", 0, r"\xff%p\xfe"), &mut m, u)
        .unwrap();
    let data = &mut m[u].exec_mut().stdin_data;
    assert_eq!(*data, b"a\tb foobar\n\xfffoobar\xfe\n");
    config_parse_exec_input_data(&context("StandardInputData", 0, ""), data).unwrap();
    config_parse_exec_input_data(&context("StandardInputData", 0, "Zm9v"), data).unwrap();
    config_parse_exec_input_data(&context("StandardInputData", 0, "not base64!"), data).unwrap();
    assert_eq!(*data, b"foo");
}

#[test]
fn exec_directories() {
    use sd_basic::unit_def::ExecDirectoryType;
    let Some((mut m, u)) = manager_with_unit("foobar.service") else {
        return;
    };
    let mut parse = |lvalue: &str, rvalue: &str| {
        config_parse_exec_directories(&context(lvalue, 0, rvalue), &mut m, u, |u| {
            &mut u.exec_mut().directories[ExecDirectoryType::State as usize]
        })
        .unwrap();
        let d = &m[u].exec().directories[ExecDirectoryType::State as usize];
        d.items
            .iter()
            .map(|i| format!("{} {:?} {}", i.path, i.symlinks, i.flags.bits()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        parse("StateDirectory", "a b:c %p::ro"),
        ["a [] 0", "b [\"c\"] 0", "foobar [] 1"]
    );
    // All bad: the path, the flags, absolute, and a symlink where there cannot be one.
    assert_eq!(parse("StateDirectory", "private/x d::rw /e ../f").len(), 3);
    assert_eq!(parse("ConfigurationDirectory", "g:h").len(), 3);
    assert!(parse("StateDirectory", "").is_empty());
}

#[test]
fn crash_chvt_and_confirm_spawn() {
    assert_eq!(parse_crash_chvt("5"), Ok(5));
    assert_eq!(parse_crash_chvt("yes"), Ok(0));
    assert_eq!(parse_crash_chvt("no"), Ok(-1));
    assert!(parse_crash_chvt("maybe").is_err());
    assert_eq!(parse_confirm_spawn(None).as_deref(), Some("/dev/console"));
    assert_eq!(parse_confirm_spawn(Some("off")), None);
    assert_eq!(
        parse_confirm_spawn(Some("tty3")).as_deref(),
        Some("/dev/tty3")
    );
    assert_eq!(
        parse_confirm_spawn(Some("/dev/x")).as_deref(),
        Some("/dev/x")
    );
}
