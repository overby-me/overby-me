use super::*;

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
