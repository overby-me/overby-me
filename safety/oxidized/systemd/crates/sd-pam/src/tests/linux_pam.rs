//! Tests of Linux-PAM that cannot run as they are, see `tests/linux_pam.rs`: two that write into its handle, and those of the modules that
//! we have as well. They are written anew, one for each and with its name, without `pam_authenticate()` and `pam_chauthtok()`.

use std::cell::RefCell;
use std::ffi::{CStr, CString};
use std::ptr;

use nix::unistd::{User, geteuid};

use super::*;
use crate::handle::{Handle, LOGGED};
use crate::{Transaction, capi};

thread_local! {
    /// What the functions were called with
    static CLEANED: RefCell<Vec<(String, c_int)>> = const { RefCell::new(Vec::new()) };
}

unsafe extern "C" fn clean(_: *mut PamHandle, data: *mut c_void, status: c_int) {
    let text = if data.is_null() {
        "NULL".into()
    } else {
        // SAFETY: from `text()`.
        unsafe { CString::from_raw(data.cast()) }
            .into_string()
            .unwrap()
    };
    CLEANED.with_borrow_mut(|c| c.push((text, status)));
}

unsafe extern "C" fn clean_other(h: *mut PamHandle, data: *mut c_void, status: c_int) {
    // SAFETY: as above.
    unsafe { clean(h, data, status | 1 << 20) }
}

fn text(s: &str) -> *mut c_void {
    CString::new(s).unwrap().into_raw().cast()
}

fn handle() -> (Files, Box<Handle>) {
    let f = Files::new(&[("svc", "session required a.so\n")]);
    // SAFETY: the function takes any data.
    let h = unsafe { Handle::new(c"svc", Some(c"root"), CONV, f.directories()) }.unwrap();
    (f, h)
}

#[test]
fn tst_pam_get_data() {
    let (_files, h) = handle();
    let p = h.as_ptr();
    let mut data = ptr::null();
    let name = c"tst-pam_get_data-3".as_ptr();
    // SAFETY: a handle, or NULL, strings, and data that belongs to the function.
    unsafe {
        assert_ne!(
            capi::pam_get_data(ptr::null_mut(), name, &raw mut data),
            PAM_SUCCESS
        );
        assert_eq!(capi::pam_get_data(p, name, &raw mut data), PAM_SYSTEM_ERR);
        h.set_from_module(true);
        for new in [text("test3a"), text("test3b"), ptr::null_mut()] {
            assert_eq!(capi::pam_set_data(p, name, new, Some(clean)), PAM_SUCCESS);
            assert_eq!(capi::pam_get_data(p, name, &raw mut data), PAM_SUCCESS);
            assert_eq!(data, new.cast_const());
        }
        let other = c"tst-pam_get_data-4".as_ptr();
        assert_eq!(
            capi::pam_get_data(p, other, &raw mut data),
            PAM_NO_MODULE_DATA
        );
    }
    h.set_from_module(false);
    h.end(987);
    let cleaned = CLEANED.take();
    let cleaned: Vec<_> = cleaned.iter().map(|(d, s)| (d.as_str(), *s)).collect();
    assert_eq!(
        cleaned,
        [
            ("test3a", PAM_DATA_REPLACE),
            ("test3b", PAM_DATA_REPLACE),
            ("NULL", 987)
        ]
    );
}

#[test]
fn tst_pam_set_data() {
    let (_files, h) = handle();
    let p = h.as_ptr();
    // SAFETY: a handle, or NULL, strings, and data that belongs to the function.
    unsafe {
        let set = |h, name: &CStr, data, f| capi::pam_set_data(h, name.as_ptr(), data, f);
        let unused = c"x".as_ptr().cast_mut().cast();
        assert_ne!(set(ptr::null_mut(), c"1", unused, Some(clean)), PAM_SUCCESS);
        assert_eq!(set(p, c"2", unused, Some(clean)), PAM_SYSTEM_ERR);
        h.set_from_module(true);
        assert_eq!(set(p, c"3", text("test3"), Some(clean)), PAM_SUCCESS);
        let r = capi::pam_set_data(p, ptr::null(), unused, Some(clean));
        assert_ne!(r, PAM_SUCCESS);
        assert_eq!(set(p, c"5", unused, None), PAM_SUCCESS);
        assert_eq!(set(p, c"6", text("test6a"), Some(clean)), PAM_SUCCESS);
        assert_eq!(set(p, c"6", text("test6b"), Some(clean)), PAM_SUCCESS);
        assert_eq!(set(p, c"7", text("test7a"), Some(clean)), PAM_SUCCESS);
        assert_eq!(set(p, c"7", text("test7b"), Some(clean_other)), PAM_SUCCESS);
    }
    h.set_from_module(false);
    h.end(0);
    let mut cleaned = CLEANED.take();
    cleaned.sort();
    let cleaned: Vec<_> = cleaned.iter().map(|(d, s)| (d.as_str(), *s)).collect();
    assert_eq!(
        cleaned,
        [
            ("test3", 0),
            ("test6a", PAM_DATA_REPLACE),
            ("test6b", 0),
            ("test7a", PAM_DATA_REPLACE),
            ("test7b", 1 << 20),
        ]
    );
}

/// `tst-pam_debug-retval.c` and `tst-pam_echo-retval.c` only work with modules in C, but this is what they found: a program can leave out
/// the function.
#[test]
fn nobody_to_talk_to() {
    let f = Files::new(&[("svc", "session required a.so\n")]);
    let conv = PamConv { conv: None, ..CONV };
    // SAFETY: there is no function.
    let t = unsafe { Transaction::start_in(f.directories(), c"svc", c"", conv) }.unwrap();
    let h = t.handle_ptr();
    LOGGED.take();
    // SAFETY: a valid handle, a format, and a string for it.
    let r = unsafe {
        let format = c"%s".as_ptr();
        capi::pam_prompt(h, PAM_TEXT_INFO, ptr::null_mut(), format, c"x".as_ptr())
    };
    assert_eq!(r, PAM_SYSTEM_ERR);
    assert_eq!(LOGGED.take()[0].1, "PAM no conversation function");
    // SAFETY: the handle is valid until the end.
    let module = unsafe { PamModule::with_library(&capi::OURS, h) };
    let r = module.prompt_graceful(PAM_TEXT_INFO, "x");
    assert_eq!(r.err(), Some(PAM_SYSTEM_ERR));
    t.end(0);
}

/// What `pam_setcred()`, `pam_acct_mgmt()`, `pam_open_session()` and `pam_close_session()` return if each stack has these lines after its
/// name, and what is in the environment then.
fn run(user: &CStr, service: &str) -> ([c_int; 4], Vec<Vec<u8>>) {
    let f = Files::new(&[("svc", service)]);
    let directories = Directories {
        linked_in: true,
        ..f.directories()
    };
    // SAFETY: the function takes any data.
    let t = unsafe { Transaction::start_in(directories, c"svc", user, CONV) }.unwrap();
    let code = |r: Result<(), c_int>| r.err().unwrap_or(PAM_SUCCESS);
    let results = [
        code(t.setcred(0)),
        code(t.acct_mgmt(0)),
        code(t.open_session(0)),
        code(t.close_session(0)),
    ];
    let environment = t.environment();
    t.end(0);
    (results, environment)
}

fn retval(user: &CStr, modules: &[&str]) -> [c_int; 4] {
    let mut service = "#%PAM-1.0\n".to_owned();
    for kind in ["auth", "account", "password", "session"] {
        for m in modules {
            service += &format!("{kind} required {m}\n");
        }
    }
    run(user, &service).0
}

#[test]
fn tst_pam_deny_retval() {
    assert_eq!(
        retval(c"", &["pam_deny.so"]),
        [PAM_CRED_ERR, PAM_AUTH_ERR, PAM_SESSION_ERR, PAM_SESSION_ERR]
    );
}

#[test]
fn tst_pam_permit_retval() {
    assert_eq!(retval(c"", &["pam_permit.so"]), [PAM_SUCCESS; 4]);
    let service = "#%PAM-1.0
# ignore escaped newlines in comments \\
auth required \\
     pam_permit.so
# allow unneeded whitespaces
   account\t required  pam_permit.so\0\\
line after NUL byte continues up to here
password required pam_permit.so # eol comment
session required pam_permit.so";
    assert_eq!(run(c"", service).0, [PAM_SUCCESS; 4]);
}

#[test]
fn tst_pam_env_retval() {
    let env = "pam_env.so conffile=/there/is/none";
    let e = PAM_SERVICE_ERR;
    let denied = PAM_PERM_DENIED;
    assert_eq!(retval(c"", &[env]), [denied, e, denied, denied]);
    assert_eq!(retval(c"", &[env, "pam_permit.so"]), [0, e, 0, 0]);

    let f = Files::new(&[
        (
            "conf",
            "EDITOR\tDEFAULT=vi DEFAULT= DEFAULT=vim
PAGER\tDEFAULT=more
# ignore escaped newlines in comments \\
NAME\tDEFAULT=@{PAM_\\ \t
USER}\\\\name
",
        ),
        ("env", "test_value=foo\ntest2_value=bar\n"),
    ]);
    let directory = f.0.display();
    let environment = |arguments: &str| {
        let service = format!("session required pam_env.so {arguments}\n");
        let (r, environment) = run(c"user", &service);
        assert_eq!(r[2..], [PAM_SUCCESS; 2]);
        let strings = environment
            .into_iter()
            .map(|e| String::from_utf8(e).unwrap());
        strings.collect::<Vec<_>>()
    };
    assert_eq!(
        environment(&format!("conffile={directory}/conf envfile=/dev/null")),
        ["EDITOR=vim", "PAGER=more", "NAME=user\\name"]
    );
    assert_eq!(
        environment(&format!("conffile=/dev/null envfile={directory}/env")),
        ["test_value=foo", "test2_value=bar"]
    );
}

#[test]
fn tst_pam_mkhomedir_retval() {
    let none = PAM_MODULE_UNKNOWN;
    for user in [c"", c":"] {
        assert_eq!(
            retval(user, &["pam_mkhomedir.so"]),
            [none, none, PAM_USER_UNKNOWN, PAM_PERM_DENIED]
        );
    }
    let me = User::from_uid(geteuid()).unwrap().unwrap();
    assert!(me.dir.is_dir());
    assert_eq!(
        retval(&CString::new(me.name).unwrap(), &["pam_mkhomedir.so debug"]),
        [none, none, PAM_SUCCESS, PAM_SUCCESS]
    );
}

#[test]
fn tst_pam_nologin_retval() {
    let nologin = |user: &CStr, arguments: &str, others: &[&str]| {
        let module = format!("pam_nologin.so {arguments}");
        let r = retval(user, &[&[&*module], others].concat());
        assert_eq!(r[2..], [PAM_MODULE_UNKNOWN; 2]);
        [r[0], r[1]]
    };
    let missing = "file=/there/is/none";
    assert_eq!(nologin(c"", missing, &[]), [PAM_PERM_DENIED; 2]);
    assert_eq!(nologin(c"", missing, &["pam_permit.so"]), [PAM_SUCCESS; 2]);
    let permit = format!("successok {missing}");
    assert_eq!(nologin(c"", &permit, &[]), [PAM_SUCCESS; 2]);
    let empty = "file=/dev/null";
    assert_eq!(nologin(c"", empty, &[])[1], PAM_USER_UNKNOWN);
    let permit = format!("successok {empty}");
    assert_eq!(nologin(c"root", &permit, &[]), [PAM_SUCCESS; 2]);
    assert_eq!(nologin(c"root", "file=.", &[])[1], PAM_SYSTEM_ERR);
    if !geteuid().is_root() {
        let me = User::from_uid(geteuid()).unwrap().unwrap().name;
        let me = CString::new(me).unwrap();
        assert_eq!(nologin(&me, empty, &[])[1], PAM_AUTH_ERR);
    }
}
