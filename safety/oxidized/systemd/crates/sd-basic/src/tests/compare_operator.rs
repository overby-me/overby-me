//! From `src/test/test-compare-operator.c`.

use super::CompareOperator::*;
use super::*;

#[test]
fn test_parse_compare_operator() {
    use CompareOperatorParseFlags as F;
    let parse = |s: &str, flags| {
        let mut p = s;
        (parse_compare_operator(&mut p, flags), p.to_owned())
    };
    assert_eq!(
        parse("<>version", F::empty()),
        (Some(Unequal), "version".into())
    );
    assert_eq!(parse("$=version", F::empty()), (None, "$=version".into()));
    assert_eq!(
        parse("$=version", F::ALLOW_FNMATCH),
        (Some(FnmatchEqual), "version".into())
    );
    assert_eq!(
        parse("!$=x", F::ALLOW_FNMATCH),
        (Some(FnmatchUnequal), "x".into())
    );
    assert_eq!(parse("eq oranges", F::empty()), (None, "eq oranges".into()));
    assert_eq!(
        parse("eq oranges", F::ALLOW_TEXTUAL),
        (Some(Equal), " oranges".into())
    );
    assert_eq!(parse("", F::empty()), (None, "".into()));
    assert_eq!(parse("==1", F::EQUAL_BY_STRING), (Some(Equal), "1".into()));
    assert_eq!(
        parse("=1", F::EQUAL_BY_STRING),
        (Some(StringEqual), "1".into())
    );
    assert_eq!(parse("=1", F::empty()), (Some(Equal), "1".into()));

    let mut p = "!=!=";
    assert_eq!(
        parse_compare_operator(&mut p, F::EQUAL_BY_STRING),
        Some(StringUnequal)
    );
    assert_eq!(parse_compare_operator(&mut p, F::empty()), Some(Unequal));
    assert_eq!(parse_compare_operator(&mut p, F::empty()), None);
}

#[test]
fn test_test_order() {
    for (op, expected) in [
        (Lower, Ok(false)),
        (LowerOrEqual, Ok(false)),
        (Equal, Ok(false)),
        (Unequal, Ok(true)),
        (GreaterOrEqual, Ok(true)),
        (Greater, Ok(true)),
        (StringEqual, Err(Errno::EINVAL)),
    ] {
        assert_eq!(test_order(5.cmp(&0), op), expected, "{op:?}");
    }
}

#[test]
fn test_version_or_fnmatch_compare() {
    for (op, a, b) in [
        (StringEqual, "locale", "locale"),
        (StringUnequal, "locale", "LOCALE"),
        (FnmatchEqual, "locaale", "loc*le"),
        (FnmatchUnequal, "locaale", "loc?le"),
        (Greater, "local512", "local256"),
        (Lower, "local52", "local256"),
    ] {
        assert_eq!(
            version_or_fnmatch_compare(op, a, b),
            Ok(true),
            "{op:?} {a} {b}"
        );
    }
}
