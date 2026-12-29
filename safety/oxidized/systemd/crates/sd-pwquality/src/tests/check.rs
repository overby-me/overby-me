use super::*;

const GOOD: &str = "xEhErW0ndafV4s";

fn plain() -> Settings {
    let mut settings = Settings::default();
    settings.disable_dict_check();
    settings
}

#[test]
fn distances() {
    for (a, b, expected) in [
        ("", "", 0),
        ("", "abc", 3),
        ("abc", "abc", 0),
        ("abc", "abx", 1),
        ("abc", "xyz", 3),
        // Repetitions cost nothing.
        ("abc", "aabbcc", 0),
        ("abcd", "bcd", 1),
    ] {
        assert_eq!(distance(a.as_bytes(), b.as_bytes()), expected, "{a} {b}");
        assert_eq!(distance(b.as_bytes(), a.as_bytes()), expected, "{b} {a}");
    }
}

#[test]
fn defaults() {
    let check = |password: &str, old: Option<&str>, user: Option<&str>| {
        plain()
            .check(password.as_bytes(), old.map(str::as_bytes), user)
            .err()
    };
    assert_eq!(check(GOOD, None, Some("root")), None);
    assert_eq!(check("", None, None), Some(Error::EmptyPassword));
    assert_eq!(check("a", None, None), Some(Error::MinLength(8)));
    assert_eq!(check(GOOD, Some(GOOD), None), Some(Error::SamePassword));
    let upper = GOOD.to_uppercase();
    assert_eq!(
        check(GOOD, Some(&upper), None),
        Some(Error::CaseChangesOnly)
    );
    let rotated = format!("{}{}", &GOOD[3..], &GOOD[..3]);
    assert_eq!(check(GOOD, Some(&rotated), None), Some(Error::Rotated));
    assert_eq!(check("aaaaaaaaaaaa", None, None), Some(Error::Palindrome));
    assert_eq!(
        check("saippuaKivikauppias", None, None),
        Some(Error::Palindrome)
    );
    for name in ["waldo", "Waldo", "odlaw"] {
        let password = format!("x7{name}!Q");
        assert_eq!(
            check(&password, None, Some("waldo")),
            Some(Error::UserCheck)
        );
    }
    // Shorter than four characters.
    assert_eq!(check("x7bob!Qzzy", None, Some("bob")), None);
}

#[test]
fn all_settings() {
    let check = |change: fn(&mut Settings), password: &str, old: Option<&str>| {
        let mut settings = plain();
        change(&mut settings);
        settings
            .check(password.as_bytes(), old.map(str::as_bytes), Some("waldo"))
            .err()
    };
    let old = Some("xEhErW0ndafV4t");
    assert_eq!(check(|s| s.diff_ok = 1, GOOD, old), None);
    assert_eq!(check(|s| s.diff_ok = 2, GOOD, old), Some(Error::TooSimilar));
    assert_eq!(
        check(|s| s.dig_credit = -3, GOOD, None),
        Some(Error::MinDigits(3))
    );
    assert_eq!(
        check(|s| s.up_credit = -5, GOOD, None),
        Some(Error::MinUppers(5))
    );
    assert_eq!(
        check(|s| s.low_credit = -9, GOOD, None),
        Some(Error::MinLowers(9))
    );
    assert_eq!(
        check(|s| s.oth_credit = -1, GOOD, None),
        Some(Error::MinOthers(1))
    );
    assert_eq!(
        check(|s| s.min_length = 15, GOOD, None),
        Some(Error::MinLength(15))
    );
    let credits: fn(&mut Settings) = |s| (s.min_length, s.dig_credit) = (15, 1);
    assert_eq!(check(credits, GOOD, None), None);
    assert_eq!(
        check(|s| s.min_class = 4, GOOD, None),
        Some(Error::MinClasses(4))
    );
    let classes: fn(&mut Settings) = |s| s.max_class_repeat = 2;
    assert_eq!(check(classes, GOOD, None), Some(Error::MaxClassRepeat(2)));
    let repeat: fn(&mut Settings) = |s| s.max_repeat = 2;
    assert_eq!(
        check(repeat, "xEhErWWWndaf", None),
        Some(Error::MaxConsecutive(2))
    );
    assert_eq!(check(repeat, "xEhErWWndafW", None), None);
    let sequence: fn(&mut Settings) = |s| s.max_sequence = 3;
    assert_eq!(
        check(sequence, "xEhErabcdW", None),
        Some(Error::MaxSequence(3))
    );
    assert_eq!(
        check(sequence, "xEhErdcbaW", None),
        Some(Error::MaxSequence(3))
    );
    assert_eq!(check(sequence, "xEhErabcW", None), None);
    assert_eq!(check(|s| s.user_check = false, "x7waldo!Q", None), None);
    let part: fn(&mut Settings) = |s| s.user_substr = 4;
    assert_eq!(check(part, "x7aldo!Qrt", None), Some(Error::UserCheck));
    assert_eq!(
        check(|s| s.user_substr = -2, GOOD, None),
        Some(Error::MemAlloc)
    );
    let words: fn(&mut Settings) = |s| s.bad_words = b"foo Wonder ndaf".to_vec();
    assert_eq!(check(words, GOOD, None), Some(Error::BadWords));
    assert_eq!(check(words, "x7foo!Qrty", None), None);
}

#[test]
fn scores() {
    let score = |password: &str| plain().check(password.as_bytes(), None, None).unwrap();
    assert!(score("zkqjvwbg") < score("zkqjvwbgxr"));
    assert!(score("zkqjvwbgxr") < score("zK5jvw!gxR"));
    assert_eq!(score(&"zK5jvw!gxR".repeat(5)[1..]), 100);
}
