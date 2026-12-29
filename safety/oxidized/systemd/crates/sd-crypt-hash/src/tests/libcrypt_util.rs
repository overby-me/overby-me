use super::*;

#[test]
fn looks_like_hashed_password_test() {
    for s in ["!", "", "$1$foo", "!$1$foo", "!!"] {
        assert!(looks_like_hashed_password(s), "{s}");
    }
    for s in ["x", "*", "!*", "!x"] {
        assert!(!looks_like_hashed_password(s), "{s}");
    }
}

/// `TEST(make_salt)`
#[test]
fn make_salt_test() {
    let salts: Vec<_> = (0..10).map(|_| make_salt().unwrap()).collect();
    assert!((0..10).all(|i| !salts[..i].contains(&salts[i])));
}

/// `TEST(hash_password)`
#[test]
fn hash_password_test() {
    for hash in [
        "$1$gc5rWpTB$wK1aul1PyBn9AX1z93stk1",
        "$2b$12$BlqcGkB/7BFvNMXKGxDea.5/8D6FTny.cbNcHW/tqcrcyo6ZJd8u2",
        "$5$lGhDrcrao9zb5oIK$05KlOVG3ocknx/ThreqXE/gk.XzFFBMTksc4t2CPDUD",
        "$6$c7wB/3GiRk0VHf7e$zXJ7hN0aLZapE.iO4mn/oHu6.prsXTUG/5k1AxpgR85ELolyAcaIGRgzfwJs3isTChMDBjnthZyaMCfCNxo9I.",
        "$y$j9T$$9cKOWsAm4m97WiYk61lPPibZpy3oaGPIbsL4koRe/XD",
    ] {
        assert_eq!(test_password_one(hash, "ppp"), Ok(true), "{hash}");
        assert_eq!(test_password_one(hash, "ppq"), Ok(false), "{hash}");
    }
    // DES is not supported.
    assert_eq!(test_password_one("ew3bU1.hoKk4o", "ppp"), Ok(false));

    for i in ["abc123", "h⸿sło"] {
        let hashed = hash_password(i).unwrap();
        assert_eq!(test_password_one(&hashed, i), Ok(true));
        assert_ne!(test_password_one(i, &hashed), Ok(true));
        assert_eq!(test_password_one(&hashed, "foobar"), Ok(false));
        assert_eq!(test_password_many(&[&hashed], i), Ok(true));
        assert_eq!(test_password_many(&[&hashed], "foobar"), Ok(false));
        assert_eq!(
            test_password_many(&[&hashed, &hashed, &hashed], "foobar"),
            Ok(false)
        );
        // There is no method W.
        for first in [
            "$y$j9T$dlCXwkX0GC5L6B8Gf.4PN/$VCyEH",
            "$W$j9T$dlCXwkX0GC5L6B8Gf.4PN/$VCyEH",
        ] {
            let l = [first, &hashed, "$y$j9T$SAayASazWZIQeJd9AS02m/$"];
            assert_eq!(test_password_many(&l, i), Ok(true));
            assert_eq!(test_password_many(&l, ""), Ok(false));
        }
    }
}

#[test]
fn same_test() {
    assert!(same("", ""));
    assert!(same("$y$a", "$y$a"));
    for other in ["$y$b", "$y$", "$y$aa", ""] {
        assert!(!same("$y$a", other));
        assert!(!same(other, "$y$a"));
    }
}
