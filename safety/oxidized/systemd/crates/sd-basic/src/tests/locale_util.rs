use super::*;

#[path = "fs_helpers.rs"]
mod fs_helpers;
#[path = "in_child.rs"]
mod in_child;
use fs_helpers::TempDir;
use in_child::in_child;

#[test]
fn get_locales_test() {
    for p in get_locales().unwrap() {
        assert!(locale_is_valid(&p), "{p}");
    }
}

#[test]
fn locale_is_valid_test() {
    for name in [
        "en_EN.utf8",
        "fr_FR.utf8",
        "fr_FR@euro",
        "fi_FI",
        "POSIX",
        "C",
    ] {
        assert!(locale_is_valid(name), "{name}");
    }
    for name in ["", "/usr/bin/foo", "\x01gar\x02 bage\x03"] {
        assert!(!locale_is_valid(name), "{name}");
    }
}

#[test]
fn locale_is_installed_test() {
    assert_eq!(locale_is_installed("POSIX"), Ok(true));
    assert_eq!(locale_is_installed("C"), Ok(true));
    for name in ["en_EN.utf8", "fr_FR.utf8", "fr_FR@euro", "fi_FI"] {
        assert!(locale_is_installed(name).is_ok());
    }
    for name in ["", "/usr/bin/foo", "\x01gar\x02 bage\x03", "zz_ZZ"] {
        assert_eq!(locale_is_installed(name), Ok(false));
    }
}

#[test]
fn normalize() {
    assert_eq!(normalize_locale("de_DE.utf8"), "de_DE.UTF-8");
    assert_eq!(normalize_locale("de_DE.utf8@euro"), "de_DE.UTF-8@euro");
    assert_eq!(normalize_locale("de_DE.iso88591"), "de_DE.iso88591");
}

#[test]
fn simplify() {
    let mut l = LocaleVariables::default();
    l[LocaleVariable::Lang as usize] = Some("de_DE.UTF-8".into());
    l[LocaleVariable::LcCtype as usize] = Some("de_DE.UTF-8".into());
    l[LocaleVariable::LcTime as usize] = Some("C".into());
    l[LocaleVariable::LcPaper as usize] = Some(String::new());
    locale_variables_simplify(&mut l);
    let set: Vec<_> = LocaleVariable::ALL
        .iter()
        .filter(|v| l[**v as usize].is_some())
        .collect();
    assert_eq!(set, [&LocaleVariable::Lang, &LocaleVariable::LcTime]);
}

/// A catalog with one message, as `msgfmt` writes it.
fn catalog(message: &str, translation: &str) -> Vec<u8> {
    const HEADER: &str = "Content-Type: text/plain; charset=UTF-8\n";
    let strings = ["", message, HEADER, translation];
    let mut mo: Vec<u8> = [0x9504_12de_u32, 0, 2, 28, 44, 0, 60]
        .iter()
        .flat_map(|n| n.to_ne_bytes())
        .collect();
    let mut offset = 60;
    for s in strings {
        let length = u32::try_from(s.len()).unwrap();
        mo.extend([length, offset].iter().flat_map(|n| n.to_ne_bytes()));
        offset += length + 1;
    }
    for s in strings {
        mo.extend_from_slice(s.as_bytes());
        mo.push(0);
    }
    mo
}

#[test]
#[cfg_attr(libc_in_rust, ignore = "the C library in Rust has no translations")]
fn messages_are_translated() {
    unsafe extern "C" {
        fn bindtextdomain(domainname: *const c_char, dirname: *const c_char) -> *mut c_char;
    }
    in_child(|| {
        // SAFETY: there is no other thread that looks at the environment.
        unsafe {
            std::env::set_var("LC_ALL", "en_US.UTF-8");
            std::env::set_var("LANGUAGE", "de");
        }
        // SAFETY: a terminated string, and there is no other thread that looks at the locale.
        if unsafe { libc::setlocale(libc::LC_ALL, c"".as_ptr()) }.is_null() {
            // Nothing is ever translated in C.UTF-8, the one that is always there.
            println!("No locale en_US.UTF-8, skipping.");
            return;
        }
        let dir = TempDir::new();
        std::fs::create_dir_all(dir.p("/de/LC_MESSAGES")).unwrap();
        std::fs::write(
            dir.p("/de/LC_MESSAGES/systemd.mo"),
            catalog("Please verify.", "Bitte bestätigen."),
        )
        .unwrap();
        let c_dir = std::ffi::CString::new(dir.p("")).unwrap();
        // SAFETY: terminated strings, which are copied.
        unsafe { bindtextdomain(c"systemd".as_ptr(), c_dir.as_ptr()) };
        assert_eq!(gettext(c"Please verify."), "Bitte bestätigen.");
        assert_eq!(gettext(c"Password: "), "Password: ");
    });
}
