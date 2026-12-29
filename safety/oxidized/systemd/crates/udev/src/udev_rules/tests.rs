//! `src/udev/test-udev-rules.c`

use super::*;
use sd_basic::Errno;

#[test]
fn values() {
    let parse = udev_rule_parse_value;
    let ok = |s: &str, value: &str, is_case_insensitive: bool| {
        assert_eq!(
            parse(s),
            Ok((value.to_owned(), "", is_case_insensitive)),
            "{s}"
        );
    };
    let invalid = |s: &str| assert_eq!(parse(s), Err(Errno::EINVAL), "{s}");

    ok(r#""valid operand""#, "valid operand", false);
    ok(r#""va'l\'id\"op\"erand""#, r#"va'l\'id"op"erand"#, false);
    invalid("no quotes");
    ok(r#""\\a\b\x\y""#, r"\\a\b\x\y", false);
    invalid(r#""reject"#);
    ok(r#"e"""#, "", false);
    ok(r#"e"1234""#, "1234", false);
    ok(r#"e"\"""#, "\"", false);
    invalid(r#"e"\"#);
    invalid(r#"e"\""#);
    ok(r#"e"\\""#, "\\", false);
    invalid(r#"e"\\\""#);
    ok(r#"e"\\\"""#, "\\\"", false);
    ok(r#"e"\\\\""#, r"\\", false);
    ok(
        r#"e"operand with newline\n""#,
        "operand with newline\n",
        false,
    );
    ok(
        r#"e"single\rcharacter\t\aescape\bsequence""#,
        "single\rcharacter\t\x07escape\x08sequence",
        false,
    );
    invalid(r#"e"reject\invalid escape sequence"#);
    ok(
        r#"e"s\u1d1c\u1d04\u029c \u1d1c\u0274\u026a\u1d04\u1d0f\u1d05\u1d07 \U0001d568\U0001d560\U0001d568""#,
        "s\u{1d1c}\u{1d04}\u{29c} \u{1d1c}\u{274}\u{26a}\u{1d04}\u{1d0f}\u{1d05}\u{1d07} \u{1d568}\u{1d560}\u{1d568}",
        false,
    );
    ok(r#"i"ABCD1234""#, "ABCD1234", true);
    ok(r#"e"ABCD1234""#, "ABCD1234", false);
    ok(r#"ei"\\ABCD1234""#, r"\ABCD1234", true);
    ok(r#"ie"\\ABCD1234""#, r"\ABCD1234", true);
    invalid("i");
    invalid(r#"ee"""#);
    invalid(r#"iei"""#);
    invalid(r#"a"""#);
}
