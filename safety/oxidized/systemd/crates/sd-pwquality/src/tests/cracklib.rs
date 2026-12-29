use super::*;

#[path = "cracklib_answers.rs"]
pub mod answers;
use answers::ANSWERS;

#[test]
fn recorded_answers() {
    for (password, name, gecos, word, answer) in ANSWERS {
        let user = User {
            name: name.to_vec(),
            gecos: gecos.to_vec(),
        };
        let r = check(password, Some(&user), |w| w == *word);
        assert_eq!(r, *answer, "{:?}", password.escape_ascii().to_string());
    }
}

/// As the library answers a user without an entry: only what does not depend on the name comes before.
#[test]
fn unknown_user() {
    let check = |password: &str| check(password.as_bytes(), None, |_| true);
    assert_eq!(check("a"), Some("it is WAY too short"));
    let ni = Some("it looks like a National Insurance number.");
    assert_eq!(check("ab135792c"), ni);
    let unknown = Some("you are not registered in the password file");
    assert_eq!(check("zkq$jvwx"), unknown);
}

#[test]
fn origins_of_a_password() {
    let origins = |password: &str| {
        let mut l: Vec<_> = origins(password.as_bytes())
            .into_iter()
            .map(|word| String::from_utf8(word).unwrap())
            .collect();
        l.sort();
        l.dedup();
        l
    };
    assert_eq!(origins("abcde"), ["abc", "abcd", "abcde", "bcde", "cde"]);
    // Both kinds of characters are only removed on their own, and not three of them.
    let l = origins("p.a$s");
    assert!(l.contains(&"pa$s".into()) && l.contains(&"p.as".into()) && !l.contains(&"pas".into()));
    assert!(!origins("p.a.s.s").contains(&"pass".into()));
    // The same character always means the same letter.
    let l = origins("1x1y4");
    let expected = [
        "1x1", "1x1y", "1x1y4", "1x1ya", "1x1yh", "1y4", "ixiy4", "ixiya", "ixiyh", "lxly4",
        "lxlya", "lxlyh", "x1y4",
    ];
    assert_eq!(l, expected);
}

#[test]
fn without_a_dictionary() {
    let r = fascist_check(b"a", b"/there/is/none", None);
    assert_eq!(r, Some("error loading dictionary"));
}
