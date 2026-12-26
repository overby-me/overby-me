//! From `src/locale/test-localed-util.c`.

use std::sync::Once;

use super::*;

fn setup() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("test-vconsole-util.{}", std::process::id()));
        std::fs::create_dir_all(dir.join("keymaps/xkb")).unwrap();
        for name in [
            "pl.map",
            "pl-dvorak.map.gz",
            "gh.map",
            "gh-ewe.map",
            "es-dvorak.map",
        ] {
            std::fs::write(dir.join("keymaps/xkb").join(name), "").unwrap();
        }
        for (variable, name, contents) in [
            (
                "SYSTEMD_KBD_MODEL_MAP",
                "kbd-model-map",
                include_str!("kbd-model-map"),
            ),
            (
                "SYSTEMD_LANGUAGE_FALLBACK_MAP",
                "language-fallback-map",
                include_str!("language-fallback-map"),
            ),
        ] {
            std::fs::write(dir.join(name), contents).unwrap();
            crate::env_util::set_unset_env(variable, dir.join(name).to_str(), true).unwrap();
        }
        crate::env_util::set_unset_env(
            "SYSTEMD_KEYMAP_DIRECTORIES",
            dir.join("keymaps").to_str(),
            true,
        )
        .unwrap();
    });
}

fn x11(layout: &str, variant: Option<&str>) -> X11Context {
    X11Context {
        layout: Some(layout.into()),
        variant: variant.map(Into::into),
        ..Default::default()
    }
}

#[test]
fn test_find_language_fallback() {
    setup();
    for (lang, fallback) in [
        ("foobar", None),
        ("csb", None),
        ("csb_PL", Some("csb:pl")),
        ("szl_PL", Some("szl:pl")),
    ] {
        assert_eq!(
            find_language_fallback(lang).unwrap().as_deref(),
            fallback,
            "{lang}"
        );
    }
}

#[test]
fn test_find_converted_keymap() {
    setup();
    assert_eq!(find_converted_keymap(&x11("pl", Some("foobar"))), Ok(None));
    assert_eq!(
        find_converted_keymap(&x11("pl", None)),
        Ok(Some("pl".into()))
    );
    assert_eq!(
        find_converted_keymap(&x11("pl", Some("dvorak"))),
        Ok(Some("pl-dvorak".into()))
    );
    assert_eq!(find_converted_keymap(&x11("", None)), Err(Errno::EINVAL));
}

#[test]
fn test_find_legacy_keymap() {
    setup();
    assert_eq!(find_legacy_keymap(&x11("foobar", None)), Ok(None));
    assert_eq!(find_legacy_keymap(&x11("pl", None)), Ok(Some("pl2".into())));
    // Upstream expects pl2 here, which is what the table says, unless there is a converted keymap.
    assert_eq!(
        find_legacy_keymap(&x11("pl,ru", None)),
        Ok(Some("pl".into()))
    );
    assert_eq!(
        find_legacy_keymap(&x11("cz,ru", None)),
        Ok(Some("cz-lat2".into()))
    );
}

#[test]
fn test_vconsole_convert_to_x11() {
    setup();
    let convert = |keymap: &str| {
        let vc = VCContext {
            keymap: Some(keymap.into()),
            toggle: None,
        };
        vconsole_convert_to_x11(&vc, None).map(|xc| (xc.layout.unwrap_or_default(), xc.variant))
    };
    assert_eq!(
        vconsole_convert_to_x11(&VCContext::default(), None),
        Ok(X11Context::default())
    );
    assert_eq!(convert("-foo"), Err(Errno::EINVAL));
    for (keymap, layout, variant) in [
        ("es", "es", None),
        ("es-dvorak", "es", Some("dvorak")),
        ("fr-latin9", "fr", Some("latin9")),
        ("ru", "ru,us", None),
        ("us", "us", None),
        ("gh", "gh", None),
        ("gh-ewe", "gh", Some("ewe")),
        ("gh-foobar", "gh", None),
        ("nosuchkeymap", "", None),
    ] {
        assert_eq!(
            convert(keymap),
            Ok((layout.into(), variant.map(Into::into))),
            "{keymap}"
        );
    }
    let vc = VCContext {
        keymap: Some("us".into()),
        toggle: None,
    };
    assert_eq!(
        vconsole_convert_to_x11(&vc, Some(&|_| Err(Errno::EINVAL))),
        Ok(X11Context::default())
    );
}

#[test]
fn test_x11_convert_to_vconsole() {
    setup();
    let convert =
        |xc: &X11Context| x11_convert_to_vconsole(xc).map(|vc| vc.keymap.unwrap_or_default());
    assert_eq!(
        x11_convert_to_vconsole(&X11Context::default()),
        Ok(VCContext::default())
    );
    assert_eq!(convert(&x11(",us", None)), Err(Errno::EINVAL));
    for (layout, variant, keymap) in [
        ("es", None, "es"),
        ("es", Some("foobar"), "es"),
        ("es", Some("dvorak"), "es-dvorak"),
        // The match without a variant comes second in the table, and must win nevertheless.
        ("bg,us", None, "bg_bds-utf8"),
        ("bg,us", Some(","), "bg_bds-utf8"),
        ("fr", Some("latin9"), "fr-latin9"),
        // https://bugzilla.redhat.com/show_bug.cgi?id=1039185
        ("us,ru", None, "ru"),
        ("ru,us", None, "ru"),
        // https://bugzilla.redhat.com/show_bug.cgi?id=1333998
        ("ru", None, "ru"),
    ] {
        assert_eq!(
            convert(&x11(layout, variant)),
            Ok(keymap.into()),
            "{layout} {variant:?}"
        );
    }
}

#[test]
fn test_find_vconsole_keymap_for_bcp47() {
    setup();
    for (tag, keymap) in [
        ("de-DE", Some("de")),
        ("DE-de", Some("de")),
        ("sr-Cyrl-RS", Some("sr-cy")),
        ("lv-XX", Some("lv")),
        ("tlh", None),
        ("", None),
        ("-", None),
    ] {
        assert_eq!(
            find_vconsole_keymap_for_bcp47(tag).unwrap().as_deref(),
            keymap,
            "{tag}"
        );
    }
}

#[test]
fn test_contexts() {
    let mut xc = X11Context {
        options: Some("".into()),
        ..x11("gb", Some(""))
    };
    x11_context_empty_to_null(&mut xc);
    assert_eq!(xc, x11("gb", None));
    assert!(x11_context_is_safe(&xc) && !x11_context_is_safe(&x11("a\nb", None)));

    let mut xc = x11("", None);
    assert!(x11_context_isempty(&xc));
    x11_context_empty_to_null(&mut xc);
    assert_eq!(xc, X11Context::default());

    assert!(x11_context_copy(&mut xc, &x11("de", None)));
    assert!(!x11_context_copy(&mut xc, &x11("de", None)));

    let mut env = vec![
        "KEYMAP=us".into(),
        "XKBMODEL=pc105".into(),
        "FONT=foo".into(),
    ];
    let vc = VCContext {
        keymap: Some("de".into()),
        toggle: Some("".into()),
    };
    vconsole_serialize(&vc, &xc, &mut env).unwrap();
    env.sort();
    assert_eq!(env, ["FONT=foo", "KEYMAP=de", "XKBLAYOUT=de"]);
}
