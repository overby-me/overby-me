use super::*;
use crate::handle::LOGGED;
use crate::{Transaction, capi};
use std::ffi::CStr;
use std::ptr;

fn start(files: &Files) -> Result<Transaction, c_int> {
    LOGGED.take();
    // SAFETY: the function takes any data.
    unsafe { Transaction::start_in(files.directories(), c"svc", c"root", CONV) }
}

/// Runs a stack in which no module can be loaded.
#[test]
#[cfg_attr(
    libc_in_rust,
    ignore = "a static program does not even try to load them"
)]
fn modules_that_are_not_there() {
    let f = Files::new(&[(
        "svc",
        "session optional a.so\nsession [module_unknown=ok default=bad] b.so\naccount optional a.so\n-auth required a.so\n",
    )]);
    let t = start(&f).unwrap();
    let logged: Vec<String> = LOGGED.take().into_iter().map(|(_, l)| l).collect();
    assert!(
        logged[0].starts_with("PAM unable to dlopen(/there/is/none/a.so): "),
        "{logged:?}"
    );
    // Once for each module.
    assert_eq!(
        logged
            .iter()
            .filter(|l| l.contains("faulty module"))
            .count(),
        2
    );

    assert_eq!(t.open_session(0), Err(PAM_MODULE_UNKNOWN));
    // Nobody was against it, but nobody was for it either.
    assert_eq!(t.acct_mgmt(0), Err(PAM_PERM_DENIED));
    assert_eq!(t.setcred(0), Err(PAM_MODULE_UNKNOWN));
    t.end(0);
}

#[test]
fn a_service_without_modules() {
    let t = start(&Files::new(&[("svc", "session required a.so\n")])).unwrap();
    LOGGED.take();
    assert_eq!(t.acct_mgmt(0), Err(PAM_PERM_DENIED));
    assert_eq!(
        LOGGED.take()[0].1,
        "PAM no modules loaded for `svc' service"
    );
    t.end(0);
}

#[test]
fn environment() {
    let t = start(&Files::new(&[("svc", "session required a.so\n")])).unwrap();
    for v in [c"A=1", c"B=2", c"C=", c"A=3", c"B"] {
        assert_eq!(t.putenv(v), Ok(()));
    }
    assert_eq!(t.putenv(c"=x"), Err(PAM_BAD_ITEM));
    assert_eq!(t.putenv(c"B"), Err(PAM_BAD_ITEM));
    assert_eq!(t.environment(), [b"A=3".to_vec(), b"C=".to_vec()]);
    let get = |name: &CStr| {
        // SAFETY: a handle and a string.
        let p = unsafe { capi::pam_getenv(t.handle_ptr(), name.as_ptr()) };
        // SAFETY: NULL or a string.
        (!p.is_null()).then(|| unsafe { CStr::from_ptr(p) }.to_owned())
    };
    assert_eq!(get(c"A").as_deref(), Some(c"3"));
    assert_eq!(get(c"C").as_deref(), Some(c""));
    assert_eq!(get(c""), None);
    assert_eq!(get(c"A=3"), None);
    t.end(0);
}

/// From libpam's `tst-pam_get_item.c`, `tst-pam_set_item.c`, `tst-pam_get_data.c`, `tst-pam_set_data.c`, `tst-pam_getenvlist.c` and `tst-pam_get_user.c`:
/// what a program gets for itself.
#[test]
fn a_program_is_not_a_module() {
    let t = start(&Files::new(&[("svc", "session required a.so\n")])).unwrap();
    let h = t.handle_ptr();
    let mut p = ptr::null();
    // SAFETY: a handle, or NULL, and what the items want.
    unsafe {
        for (item, expected) in [
            (PAM_SERVICE, PAM_SUCCESS),
            (PAM_USER, PAM_SUCCESS),
            (PAM_TTY, PAM_SUCCESS),
            (PAM_RHOST, PAM_SUCCESS),
            (PAM_CONV, PAM_SUCCESS),
            (PAM_AUTHTOK, PAM_BAD_ITEM),
            (PAM_OLDAUTHTOK, PAM_BAD_ITEM),
            (PAM_RUSER, PAM_SUCCESS),
            (PAM_USER_PROMPT, PAM_SUCCESS),
            (PAM_FAIL_DELAY, PAM_SUCCESS),
            (PAM_XDISPLAY, PAM_SUCCESS),
            (PAM_XAUTHDATA, PAM_SUCCESS),
            (PAM_AUTHTOK_TYPE, PAM_SUCCESS),
            (0, PAM_BAD_ITEM),
            (14, PAM_BAD_ITEM),
        ] {
            assert_eq!(capi::pam_get_item(h, item, &raw mut p), expected, "{item}");
        }
        assert_eq!(
            capi::pam_get_item(ptr::null(), PAM_USER, &raw mut p),
            PAM_SYSTEM_ERR
        );
        assert_eq!(
            capi::pam_get_item(h, PAM_USER, ptr::null_mut()),
            PAM_PERM_DENIED
        );
        assert_eq!(
            capi::pam_set_item(h, PAM_SERVICE, ptr::null()),
            PAM_BAD_ITEM
        );
        assert_eq!(
            capi::pam_set_item(h, PAM_CONV, ptr::null()),
            PAM_PERM_DENIED
        );
        assert_eq!(
            capi::pam_set_item(h, PAM_AUTHTOK, c"x".as_ptr().cast()),
            PAM_BAD_ITEM
        );
        assert_eq!(
            capi::pam_set_item(ptr::null_mut(), PAM_USER, ptr::null()),
            PAM_SYSTEM_ERR
        );

        assert_eq!(
            capi::pam_get_data(h, c"x".as_ptr(), &raw mut p),
            PAM_SYSTEM_ERR
        );
        assert_eq!(
            capi::pam_set_data(h, c"x".as_ptr(), ptr::null_mut(), None),
            PAM_SYSTEM_ERR
        );
        assert_eq!(
            capi::pam_set_data(h, ptr::null(), ptr::null_mut(), None),
            PAM_SYSTEM_ERR
        );

        assert_eq!(
            capi::pam_putenv(ptr::null_mut(), c"A=1".as_ptr()),
            PAM_ABORT
        );
        assert_eq!(capi::pam_putenv(h, ptr::null()), PAM_PERM_DENIED);
        assert!(capi::pam_getenvlist(ptr::null_mut()).is_null());
        let list = capi::pam_getenvlist(h);
        assert!((*list).is_null());
        libc::free(list.cast());

        let mut user = ptr::null();
        assert_eq!(
            capi::pam_get_user(h, &raw mut user, ptr::null()),
            PAM_SUCCESS
        );
        assert_eq!(CStr::from_ptr(user), c"root");
        assert_eq!(
            capi::pam_get_user(h, ptr::null_mut(), ptr::null()),
            PAM_SYSTEM_ERR
        );
        // There is no answer, and nobody is asked again.
        assert_eq!(capi::pam_set_item(h, PAM_USER, ptr::null()), PAM_SUCCESS);
        for _ in 0..2 {
            assert_eq!(
                capi::pam_get_user(h, &raw mut user, c"Who?".as_ptr()),
                PAM_CONV_ERR
            );
            assert!(user.is_null());
        }
    }
    t.end(0);
}

/// From libpam's `tst-pam_start.c`, `tst-pam_start_confdir.c`, `tst-pam_end.c`, `tst-pam_acct_mgmt.c` and its siblings.
#[test]
fn functions_for_programs() {
    let f = Files::new(&[("svc", "session required a.so\n")]);
    let dir = std::ffi::CString::new(f.0.to_str().unwrap()).unwrap();
    let conv = CONV;
    let (mut h, mut unused) = (ptr::null_mut(), ptr::null_mut());
    // SAFETY: strings, NULL where the function says what it makes of it, and the handle until it is ended.
    unsafe {
        let mut start = |service: &CStr, conv: *const PamConv| {
            capi::pam_start_confdir(
                service.as_ptr(),
                c"root".as_ptr(),
                conv,
                dir.as_ptr(),
                &raw mut h,
            )
        };
        assert_eq!(start(c"svc", ptr::null()), PAM_SYSTEM_ERR);
        assert_eq!(start(c"none", &raw const conv), PAM_ABORT);
        assert_eq!(start(c"svc", &raw const conv), PAM_SUCCESS);
        let (name, conv) = (c"svc".as_ptr(), &raw const conv);
        assert_eq!(
            capi::pam_start(name, ptr::null(), conv, ptr::null_mut()),
            PAM_SYSTEM_ERR
        );
        assert_eq!(
            capi::pam_start(ptr::null(), ptr::null(), conv, &raw mut unused),
            PAM_SYSTEM_ERR
        );

        assert_eq!(capi::pam_open_session(h, 0), PAM_MODULE_UNKNOWN);
        assert_eq!(capi::pam_close_session(h, 0), PAM_MODULE_UNKNOWN);
        assert_eq!(capi::pam_acct_mgmt(h, 0), PAM_PERM_DENIED);
        assert_eq!(capi::pam_setcred(h, 0), PAM_PERM_DENIED);
        for f in [capi::pam_authenticate, capi::pam_chauthtok] {
            assert_eq!(f(h, 0), PAM_SYSTEM_ERR);
        }
        for f in [
            capi::pam_open_session,
            capi::pam_close_session,
            capi::pam_acct_mgmt,
            capi::pam_setcred,
            capi::pam_end,
        ] {
            assert_eq!(f(ptr::null_mut(), 0), PAM_SYSTEM_ERR);
        }
        assert_eq!(capi::pam_end(h, 0), PAM_SUCCESS);
    }
}

/// Text with a `%` is text, and a password is gone when it is replaced.
#[test]
fn text_is_not_a_format() {
    let t = start(&Files::new(&[("svc", "session required a.so\n")])).unwrap();
    LOGGED.take();
    t.log(sd_basic::log::LOG_INFO, "100%s %n", PAM_ABORT);
    assert_eq!(
        LOGGED.take()[0].1,
        "PAM 100%s %n: Critical error - immediate abort"
    );
    t.end(0);
}

/// A module of ours as a library: it finds the functions of this program although nothing links it to them.
#[test]
#[ignore = "needs $PAM_SYSTEMD, the path of pam_systemd.so"]
fn our_module_finds_us() {
    let module = std::env::var("PAM_SYSTEMD").unwrap();
    let f = Files::new(&[("svc", &format!("session required {module} debug\n"))]);
    LOGGED.take();
    // SAFETY: the function takes any data. There is no such user.
    let t = unsafe { Transaction::start_in(f.directories(), c"svc", c"there-is-none", CONV) };
    let t = t.unwrap();
    LOGGED.take();
    let r = t.open_session(0);
    let logged = LOGGED.take();
    assert_eq!(r, Err(PAM_USER_UNKNOWN), "{logged:?}");
    assert!(
        logged[0].1.ends_with("pam-systemd: initializing..."),
        "{logged:?}"
    );
    t.end(0);
}
