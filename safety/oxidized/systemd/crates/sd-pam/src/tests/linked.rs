//! Stacks of modules that are linked in.

use super::*;
use crate::Transaction;
use crate::handle::{Handle, LOGGED};
use crate::modules::Builtin;
use crate::modules::unix::Expiry;

/// Starts the service "svc" with these lines.
fn start(lines: &str) -> (Files, Transaction) {
    let f = Files::new(&[("svc", lines)]);
    let directories = Directories {
        linked_in: true,
        ..f.directories()
    };
    LOGGED.take();
    // SAFETY: the function takes any data.
    let t = unsafe { Transaction::start_in(directories, c"svc", c"root", CONV) }.unwrap();
    (f, t)
}

fn open(lines: &str) -> Result<(), c_int> {
    let (_files, t) = start(lines);
    let r = t.open_session(0);
    t.end(0);
    r
}

#[test]
fn only_modules_of_the_system_are_replaced() {
    let f = Files::new(&[("svc", "")]);
    // SAFETY: the function takes any data.
    let h = unsafe { Handle::new(c"svc", None, CONV, f.directories()) }.unwrap();
    for (path, known) in [
        ("/there/is/none/pam_unix.so", true),
        ("/usr/lib/security/pam_systemd.so", true),
        ("/there/is/none/pam_loginuid.so", true),
        ("/there/is/none/pam_exec.so", false),
        ("/there/is/pam_unix.so", false),
        ("/there/is/none/x/pam_unix.so", false),
        ("/there/is/none/pam_unix", false),
        ("/there/is/nonepam_unix.so", false),
        ("pam_unix.so", false),
    ] {
        assert_eq!(
            Builtin::find(&h, path.as_bytes()).is_some(),
            known,
            "{path}"
        );
    }
}

/// `optional` in front of modules that fail, `requisite`, `sufficient`, jumps and substacks, as pam.conf(5) describes them.
#[test]
fn what_a_stack_returns() {
    let deny = Err(PAM_SESSION_ERR);
    let cases = [
        ("session required pam_permit.so\n", Ok(())),
        (
            "session required pam_deny.so\nsession required pam_permit.so\n",
            deny,
        ),
        (
            "session required pam_permit.so\nsession required pam_deny.so\n",
            deny,
        ),
        (
            "session sufficient pam_permit.so\nsession required pam_deny.so\n",
            Ok(()),
        ),
        (
            "session required pam_deny.so\nsession sufficient pam_permit.so\n",
            deny,
        ),
        (
            "session optional pam_deny.so\nsession required pam_permit.so\n",
            Ok(()),
        ),
        // Nobody was for it.
        ("session optional pam_deny.so\n", Err(PAM_PERM_DENIED)),
        (
            "session [success=1 default=ignore] pam_permit.so\nsession required pam_deny.so\nsession required pam_permit.so\n",
            Ok(()),
        ),
        (
            "session [success=2 default=ignore] pam_permit.so\nsession required pam_permit.so\n",
            Err(PAM_PERM_DENIED),
        ),
        (
            "session [success=reset] pam_permit.so\n",
            Err(PAM_PERM_DENIED),
        ),
        ("session required pam_none.so\n", Err(PAM_MODULE_UNKNOWN)),
        (
            "-session required pam_none.so\nsession required pam_permit.so\n",
            Err(PAM_MODULE_UNKNOWN),
        ),
        (
            "-session optional pam_none.so\nsession required pam_permit.so\n",
            Ok(()),
        ),
        // pam_nologin has no functions for sessions.
        ("session required pam_nologin.so\n", Err(PAM_MODULE_UNKNOWN)),
        (
            "session required\nsession required pam_permit.so\n",
            Err(PAM_PERM_DENIED),
        ),
    ];
    for (lines, expected) in cases {
        assert_eq!(open(lines), expected, "{lines}");
    }
}

/// `die` and `done` end a substack, and not the stack around it.
#[test]
fn substacks() {
    for (control, sub, expected) in [
        (
            "substack",
            "session sufficient pam_permit.so\nsession required pam_deny.so\n",
            Err(PAM_SESSION_ERR),
        ),
        (
            "include",
            "session sufficient pam_permit.so\nsession required pam_deny.so\n",
            Ok(()),
        ),
        (
            "substack",
            "session requisite pam_deny.so\n",
            Err(PAM_SESSION_ERR),
        ),
    ] {
        let svc = format!("session {control} sub\nsession required pam_deny.so\n");
        let f = Files::new(&[("svc", &svc), ("sub", sub)]);
        let directories = Directories {
            linked_in: true,
            ..f.directories()
        };
        // SAFETY: the function takes any data.
        let t = unsafe { Transaction::start_in(directories, c"svc", c"root", CONV) }.unwrap();
        assert_eq!(t.open_session(0), expected, "{control} {sub}");
        t.end(0);
    }
}

/// The modules that opened the session close it, no matter what they return then: pam_umask is ignored in neither.
#[test]
fn a_session_is_closed_like_it_was_opened() {
    let (_files, t) = start(
        "session [session_err=ignore default=ok] pam_deny.so\nsession required pam_permit.so\n",
    );
    assert_eq!(t.open_session(0), Ok(()));
    assert_eq!(t.close_session(0), Ok(()));
    t.end(0);
    // Without having been opened.
    let (_files, t) = start("session required pam_deny.so\n");
    assert_eq!(t.close_session(0), Err(PAM_SESSION_ERR));
    t.end(0);
}

#[test]
fn nobody_logs_in_while_there_is_a_file() {
    let f = Files::new(&[("nologin", "Closed.")]);
    let path = f.0.join("nologin").display().to_string();
    let account = |user: &std::ffi::CStr, file: &str| {
        let f = Files::new(&[(
            "svc",
            &format!("account required pam_nologin.so file={file} successok\n"),
        )]);
        let directories = Directories {
            linked_in: true,
            ..f.directories()
        };
        // SAFETY: the function takes any data.
        let t = unsafe { Transaction::start_in(directories, c"svc", user, CONV) }.unwrap();
        let r = t.acct_mgmt(0);
        t.end(0);
        r
    };
    assert_eq!(account(c"there-is-none", &path), Err(PAM_USER_UNKNOWN));
    assert_eq!(account(c"there-is-none", "/there/is/none"), Ok(()));
    if nix::unistd::User::from_name("root").is_ok_and(|u| u.is_some()) {
        assert_eq!(account(c"root", &path), Ok(()));
        assert_eq!(account(c"root", "/"), Err(PAM_SYSTEM_ERR));
    }
}

#[test]
fn variables() {
    let f = Files::new(&[
        (
            "conf",
            "A DEFAULT=1\nB DEFAULT=x OVERRIDE=${A}\\${A}\nC DEFAULT=\"a b\" OVERRIDE=@{PAM_TTY}\nD DEFAULT=\"\"\n",
        ),
        ("env", "export E='x y'\nF\nbad-name=1\nA=\"2\n"),
    ]);
    let d = f.0.display();
    let (_files, t) = start(&format!(
        "session required pam_env.so conffile={d}/conf envfile={d}/env\n"
    ));
    assert_eq!(t.open_session(0), Ok(()));
    let env: Vec<_> = t
        .environment()
        .into_iter()
        .map(|v| String::from_utf8(v).unwrap())
        .collect();
    assert_eq!(env, ["A=2", "B=1${A}", "C=a b", "D=", "E=x y"]);
    t.end(0);
}

/// Days since 1970: a password from day 100, good for 30 days, with a warning for 7 and 10 more to change it.
#[test]
fn passwords_age() {
    let e = Expiry {
        last_change: 100,
        min: 1,
        max: 30,
        warn: 7,
        inactive: 10,
        expires: 200,
    };
    for (today, expected) in [
        (99, (PAM_SUCCESS, -1)),
        (100, (PAM_AUTHTOK_ERR, -1)),
        (101, (PAM_SUCCESS, -1)),
        (123, (PAM_SUCCESS, 7)),
        (129, (PAM_SUCCESS, 1)),
        (130, (PAM_NEW_AUTHTOK_REQD, -1)),
        (140, (PAM_AUTHTOK_EXPIRED, 0)),
        (200, (PAM_ACCT_EXPIRED, -1)),
    ] {
        assert_eq!(e.check(today), expected, "{today}");
    }
    let forced = Expiry {
        last_change: 0,
        ..e
    };
    assert_eq!(forced.check(150), (PAM_NEW_AUTHTOK_REQD, 0));
    let never = Expiry {
        last_change: -1,
        expires: -1,
        ..e
    };
    assert_eq!(never.check(99999), (PAM_SUCCESS, -1));
    // Numbers as large as they get.
    let far = Expiry {
        max: i64::MAX,
        warn: i64::MAX,
        inactive: i64::MAX,
        expires: -1,
        ..e
    };
    assert_eq!(far.check(101).0, PAM_SUCCESS);
}
