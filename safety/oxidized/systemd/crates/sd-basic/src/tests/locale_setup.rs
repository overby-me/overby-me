use super::*;

#[path = "in_child.rs"]
mod in_child;
use in_child::in_child;

/// SAFETY: only for child processes without other threads.
fn setenv(name: &str, value: &str) {
    unsafe { std::env::set_var(name, value) };
}

fn context(assignments: &[(LocaleVariable, &str)]) -> LocaleContext {
    let mut c = LocaleContext::default();
    for (variable, value) in assignments {
        c.locale[*variable as usize] = Some((*value).to_owned());
    }
    c
}

#[test]
fn sources() {
    in_child(|| {
        let path = std::env::temp_dir().join(format!("test-locale-setup-{}", std::process::id()));
        let path = path.to_str().unwrap();
        setenv("SYSTEMD_ETC_LOCALE_CONF", path);
        setenv("SYSTEMD_PROC_CMDLINE", "");
        let setup = |environment: &[&str]| {
            let mut environment = environment.iter().map(|s| (*s).to_owned()).collect();
            locale_setup(&mut environment).unwrap();
            environment
        };
        assert_eq!(setup(&[]), ["LANG=C.UTF-8"]);
        std::fs::write(path, "LANG=de_DE.UTF-8\nLC_TIME='en_DK.UTF-8'\nFOO=bar\n").unwrap();
        assert_eq!(
            setup(&["A=b", "LANG=x"]),
            ["A=b", "LANG=de_DE.UTF-8", "LC_TIME=en_DK.UTF-8"]
        );
        setenv("SYSTEMD_PROC_CMDLINE", "locale.LC_CTYPE=fr_FR.UTF-8 quiet");
        assert_eq!(setup(&[]), ["LC_CTYPE=fr_FR.UTF-8"]);

        setenv("LANG", "C");
        let mut c = LocaleContext::default();
        locale_context_load(&mut c, LocaleLoadFlags::ENVIRONMENT).unwrap();
        assert_eq!(
            c.locale[LocaleVariable::Lang as usize].as_deref(),
            Some("C")
        );

        locale_context_take(
            &mut c,
            context(&[(LocaleVariable::Lang, "C"), (LocaleVariable::LcTime, "C")]).locale,
        );
        let (set, unset) = locale_context_save(&mut c).unwrap();
        assert_eq!((set.len(), unset.len()), (2, LocaleVariable::COUNT - 2));
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "LANG=C\nLC_TIME=C\n"
        );
        locale_context_load(
            &mut c,
            LocaleLoadFlags::LOCALE_CONF | LocaleLoadFlags::SIMPLIFY,
        )
        .unwrap();
        assert!(locale_context_equal(
            &c,
            &context(&[(LocaleVariable::Lang, "C")]).locale
        ));
        c.locale = LocaleVariables::default();
        locale_context_save(&mut c).unwrap();
        assert!(!std::path::Path::new(path).exists());
    });
}

#[test]
fn merge() {
    let c = context(&[(LocaleVariable::Lang, "a"), (LocaleVariable::LcTime, "b")]);
    let mut l = context(&[(LocaleVariable::Lang, "x"), (LocaleVariable::LcName, "y")]).locale;
    locale_context_merge(&c, &mut l);
    let expected = [
        (LocaleVariable::Lang, "x"),
        (LocaleVariable::LcName, "y"),
        (LocaleVariable::LcTime, "b"),
    ];
    assert!(locale_context_equal(&context(&expected), &l));
}

#[test]
fn language_tags() {
    assert_eq!(locale_from_language_tag("DE-de").as_deref(), Some("de_DE"));
    for tag in ["de", "deu-DE", "de-D1", "de_DE", ""] {
        assert_eq!(locale_from_language_tag(tag), None);
    }
    locale_lang_from_efi(LocaleLangFromEfiFlags::SUPPRESS_EN_US).unwrap();
}
