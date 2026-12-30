use std::time::{Duration, Instant};

use crate::cases::NAMES;
use crate::{Error, Mode, to_ascii, to_unicode};

#[test]
fn names() {
    for (name, nontransitional, transitional, unicode) in NAMES {
        let owned = |r: &Result<&str, Error>| r.map(String::from);
        assert_eq!(
            to_ascii(name, Mode::Nontransitional),
            owned(nontransitional),
            "{name:?}"
        );
        assert_eq!(
            to_ascii(name, Mode::Transitional),
            owned(transitional),
            "{name:?}"
        );
        assert_eq!(to_unicode(name), owned(unicode), "{name:?}");
    }
}

/// Characters of each class that RFC 5893 knows, next to a letter that is written from right to left.
/// `test-lookup` of libidn2 wants this error.
#[test]
fn underscores_are_no_digits() {
    for mode in [Mode::Nontransitional, Mode::Transitional] {
        assert_eq!(to_ascii("xn--te_", mode), Err(Error::RoundTrip));
        assert_eq!(to_ascii("xn--a_-c1a", mode).as_deref(), Ok("xn--a_-c1a"));
    }
    assert_eq!(to_unicode("xn--te_"), Err(Error::BadPunycode));
}

#[test]
fn directions() {
    for (name, is_good) in [
        ("אב", true),
        ("א\u{627}", true),
        ("א\u{661}", true),
        ("א+א", false),
        ("א-א", true),
        ("א\u{5b4}", true),
        ("\u{661}א", false),
        ("\u{6f1}א", false),
        ("אж", false),
        ("жא", false),
        ("ж\u{6f1}", true),
        ("ж\u{661}", false),
    ] {
        let r = to_ascii(name, Mode::Nontransitional);
        assert_eq!(r.is_ok(), is_good, "{name:?}: {r:?}");
    }
}

#[test]
fn lengths() {
    let a = |n| "a".repeat(n);
    let ascii = |name: &str| to_ascii(name, Mode::Nontransitional).map(|name| name.len());
    assert_eq!(ascii(&a(63)), Ok(63));
    assert_eq!(ascii(&a(64)), Err(Error::LabelTooBig));
    assert_eq!(ascii(&format!("ä{}", a(55))), Ok(63));
    assert_eq!(ascii(&format!("ä{}", a(56))), Err(Error::PunycodeTooBig));
    let name = [a(63), a(63), a(63), a(61)].join(".");
    assert_eq!(ascii(&name), Ok(253));
    assert_eq!(ascii(&format!("{name}.")), Ok(254));
    assert_eq!(ascii(&format!("{name}a")), Err(Error::NameTooBig));
    // The dot at the end is counted here.
    let unicode = |name: &str| to_unicode(name).map(|name| name.chars().count());
    assert_eq!(unicode(&format!("{name}ä.")), Ok(255));
    assert_eq!(unicode(&format!("{name}.ä.")), Err(Error::NameTooBig));
}

/// Nobody may keep resolved busy with a long name: inserting into a label, and looking for the next character of it, take
/// time that grows with the square of its length.
#[test]
fn long_names_take_no_time() {
    let start = Instant::now();
    for name in [
        format!("xn--{}", "a0".repeat(500_000)),
        format!("xn--{}-a", "b".repeat(1_000_000)),
        "ä".repeat(1_000_000),
        ('\u{4e00}'..'\u{9fff}').cycle().take(500_000).collect(),
        format!("a{}", "\u{301}\u{323}".repeat(500_000)),
        "ä.".repeat(500_000),
    ] {
        assert!(to_ascii(&name, Mode::Transitional).is_err());
        assert!(to_unicode(&name).is_err());
    }
    assert!(
        start.elapsed() < Duration::from_secs(30),
        "{:?}",
        start.elapsed()
    );
}
