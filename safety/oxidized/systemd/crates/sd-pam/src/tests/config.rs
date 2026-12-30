use super::*;
use crate::config::{Action, Entry, HandlerType, RETURNS, read};
use crate::handle::{Handle, LOGGED};
use sd_basic::log::LOG_ERR;

/// Reads files as the configuration of the service "svc". Modules are not there, so none of them is loaded.
fn parse(files: &[(&str, &str)]) -> (Result<Services, c_int>, Vec<String>) {
    let d = Files::new(files);
    LOGGED.take();
    // SAFETY: the function takes any data.
    let r = unsafe { Handle::new(c"svc", None, CONV, d.directories()) }.map(|h| read(&h));
    let mut logged: Vec<String> = LOGGED.take().into_iter().map(|(_, l)| l).collect();
    // Both of them have read it.
    if r.is_ok() {
        logged.truncate(logged.len() / 2);
    }
    logged.retain(|l| {
        !l.contains("dlopen") && !l.contains("faulty") && !l.contains("no default config")
    });
    (r.flatten(), logged)
}

fn sessions(contents: &str) -> Vec<Rc<Entry>> {
    let (services, logged) = parse(&[("svc", contents)]);
    assert_eq!(logged, Vec::<String>::new());
    services.unwrap().conf.session
}

fn names(entries: &[Rc<Entry>]) -> Vec<String> {
    entries
        .iter()
        .map(|e| e.name.to_string_lossy().into_owned())
        .collect()
}

fn args(e: &Entry) -> Vec<String> {
    e.args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
}

#[test]
fn lines_and_words() {
    let entries = sessions(
        "# a comment\n\n  session required a.so one two # three\nsession\\\n  required \\\nb.so [x \\] y] z\n\
         auth required c.so\n-session\toptional\t/lib/d.so.1",
    );
    assert_eq!(names(&entries), ["a", "b", "d.so"]);
    assert_eq!(args(&entries[0]), ["one", "two"]);
    assert_eq!(args(&entries[1]), ["x ] y", "z"]);
    assert_eq!(entries[2].handler, HandlerType::SilentModule);
    // A comment ends a line, no matter what is at its end.
    assert_eq!(
        names(&sessions(
            "session required a.so \\\n# x \\\nsession required b.so\n"
        )),
        ["a", "b"]
    );
}

#[test]
fn a_file_that_ends_in_the_middle_is_an_error() {
    let (r, logged) = parse(&[("svc", "session required a.so \\\n")]);
    assert_eq!(r.err(), Some(PAM_ABORT));
    assert!(
        logged[1].ends_with("[Critical error - immediate abort]"),
        "{logged:?}"
    );
}

fn action(e: &Entry, code: &str) -> Action {
    e.actions[RETURNS.iter().position(|r| *r == code).unwrap()].unwrap()
}

#[test]
fn controls() {
    let cases = [
        // success, new_authtok_reqd, ignore, and any other
        (
            "required",
            [Action::Ok, Action::Ok, Action::Ignore, Action::Bad],
        ),
        (
            "REQUISITE",
            [Action::Ok, Action::Ok, Action::Ignore, Action::Die],
        ),
        (
            "sufficient",
            [Action::Done, Action::Done, Action::Ignore, Action::Ignore],
        ),
        (
            "optional",
            [Action::Ok, Action::Ok, Action::Ignore, Action::Ignore],
        ),
        (
            "[success=2 default=ignore]",
            [
                Action::Jump(2),
                Action::Ignore,
                Action::Ignore,
                Action::Ignore,
            ],
        ),
        (
            "[default=die success = ok]",
            [Action::Ok, Action::Die, Action::Die, Action::Die],
        ),
        // Whatever is not said is bad.
        (
            "[ignore=reset]",
            [Action::Bad, Action::Bad, Action::Reset, Action::Bad],
        ),
        ("[]", [Action::Bad; 4]),
    ];
    for (control, expected) in cases {
        let entries = sessions(&format!("session {control} a.so\n"));
        let actions =
            ["success", "new_authtok_reqd", "ignore", "abort"].map(|c| action(&entries[0], c));
        assert_eq!(actions, expected, "{control}");
    }
}

#[test]
fn mistakes_in_controls_are_bad() {
    let cases = [
        (
            "[success=ok nothing=ok]",
            "expecting return value; [...nothing=ok]",
        ),
        ("[success=ok default]", "expecting return value; [...]"),
        ("[success ok]", "expecting '='; [...k]"),
        ("[success=]", "expecting action; [...]"),
        ("[success=0]", "expecting non-zero; [...]"),
        ("[success=-1]", "expecting jump number; [...-1]"),
        (
            "[success=4294967297]",
            "expecting smaller jump number; [...7]",
        ),
        ("allowed", "expecting return value; [...allowed]"),
    ];
    for (control, message) in cases {
        let (services, logged) = parse(&[("svc", &format!("session {control} a.so\n"))]);
        let entries = services.unwrap().conf.session;
        assert_eq!(
            RETURNS[..32]
                .iter()
                .map(|c| action(&entries[0], c))
                .collect::<Vec<_>>(),
            [Action::Bad; 32]
        );
        assert_eq!(logged, [format!("PAM pam_parse: {message}")]);
    }
}

#[test]
fn lines_without_sense_fail_when_their_turn_comes() {
    let cases = [
        (
            "sessions required a.so",
            "(svc) illegal module type: sessions",
        ),
        ("- required a.so", "(svc) illegal module type: "),
        ("[ ]", "(svc) illegal module type:  "),
    ];
    for (line, message) in cases {
        let (services, logged) = parse(&[("svc", line)]);
        // The most sensitive kind.
        let entries = services.unwrap().conf.auth;
        assert_eq!(entries[0].handler, HandlerType::MustFail);
        assert_eq!(logged[0], format!("PAM {message}"));
    }
    for (line, message) in [
        ("session", "(svc) no control flag supplied"),
        ("session required", "(svc) no module name supplied"),
    ] {
        let (services, logged) = parse(&[("svc", line)]);
        let entries = services.unwrap().conf.session;
        assert_eq!(entries[0].handler, HandlerType::MustFail);
        assert_eq!(entries[0].name.to_str(), Ok("<*unknown module*>"));
        assert_eq!(logged[0], format!("PAM {message}"));
    }
    // No name to log means no service at all.
    for module in ["/", ".", "?", "?.so", "a/.so"] {
        let (r, logged) = parse(&[("svc", &format!("session required {module}\n"))]);
        assert_eq!(r.err(), Some(PAM_ABORT), "{module}");
        assert_eq!(logged[0], format!("PAM error loading {module}"));
    }
}

#[test]
fn files_include_others() {
    let files = [
        (
            "svc",
            "session required a.so\nsession substack sub\nsession include inc\naccount include inc\n",
        ),
        ("sub", "session required b.so\nsession include inc\n"),
        (
            "inc",
            "account required c.so\nsession required d.so\nOther required e.so\n",
        ),
    ];
    let (services, _) = parse(&files);
    let services = services.unwrap();
    let levels: Vec<_> = services.conf.session.iter().map(|e| e.level).collect();
    let session = &services.conf.session;
    assert_eq!(names(session), ["a", "sub", "b", "d", "e", "d", "e"]);
    let failing: Vec<_> = session
        .iter()
        .filter(|e| e.handler == HandlerType::MustFail)
        .collect();
    assert!(failing.iter().all(|e| e.name.as_c_str() == c"e"));
    assert_eq!(failing.len(), 2);
    assert_eq!(levels, [0, 0, 1, 1, 1, 0, 0]);
    assert_eq!(names(&services.conf.account), ["c", "e"]);
}

#[test]
fn what_cannot_be_included_fails() {
    let (services, logged) = parse(&[("svc", "session include none\nsession required a.so\n")]);
    let entries = services.unwrap().conf.session;
    assert_eq!(entries[0].handler, HandlerType::MustFail);
    assert_eq!(names(&entries), ["<*unknown module*>", "a"]);
    assert_eq!(
        logged,
        ["PAM _pam_load_conf_file: unable to open config for none"]
    );

    // Around and around.
    let (services, logged) = parse(&[("svc", "session required a.so\nsession include svc\n")]);
    let entries = services.unwrap().conf.session;
    assert_eq!(entries.len(), crate::config::MAX_LEVEL + 1);
    assert_eq!(entries.last().unwrap().handler, HandlerType::MustFail);
    assert_eq!(logged, ["PAM maximum level of inclusions reached"]);

    // A file that cannot be read. For C it is one without lines.
    let d = Files::new(&[("svc", "session include dir\n")]);
    std::fs::create_dir(d.0.join("dir")).unwrap();
    LOGGED.take();
    // SAFETY: the function takes any data.
    let h = unsafe { Handle::new(c"svc", None, CONV, d.directories()) }.unwrap();
    assert_eq!(
        h.services().unwrap().conf.session[0].handler,
        HandlerType::MustFail
    );
    assert!(LOGGED.take()[0].1.contains("error reading"));
}

#[test]
fn the_service_that_is_not_there() {
    let (services, _) = parse(&[("other", "session required a.so\n")]);
    let services = services.unwrap();
    assert!(services.conf.session.is_empty());
    assert_eq!(names(&services.other.session), ["a"]);

    let d = Files::new(&[("another", "session required a.so\n")]);
    LOGGED.take();
    // SAFETY: the function takes any data.
    let r = unsafe { Handle::new(c"svc", None, CONV, d.directories()) };
    assert_eq!(r.err(), Some(PAM_ABORT));
    let expected = [
        "PAM _pam_init_handlers: no default config other",
        "PAM error reading PAM configuration file",
        "PAM pam_start: failed to initialize handlers",
    ];
    assert_eq!(
        LOGGED.take(),
        expected.map(|l| (libc::LOG_AUTHPRIV | LOG_ERR, l.to_owned()))
    );
}

#[test]
fn one_file_for_all() {
    let d = Files::new(&[(
        "pam.conf",
        "Svc session required a.so\nother session required b.so\nsvc2 session required c.so\n",
    )]);
    let directories = Directories {
        configuration: vec![d.0.join("none")],
        file: Some(d.0.join("pam.conf")),
        ..d.directories()
    };
    // SAFETY: the function takes any data.
    let h = unsafe { Handle::new(c"/x/SVC", None, CONV, directories.clone()) }.unwrap();
    assert_eq!(names(&h.services().unwrap().conf.session), ["a"]);
    assert_eq!(names(&h.services().unwrap().other.session), ["b"]);

    std::fs::remove_file(d.0.join("pam.conf")).unwrap();
    // SAFETY: the function takes any data.
    let r = unsafe { Handle::new(c"svc", None, CONV, directories) };
    assert_eq!(r.err(), Some(PAM_ABORT));
}
