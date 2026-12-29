//! The vectors of upstream's `test-json.c`. What it tests about memory management, source
//! positions and types that do not exist here is left out.

use super::*;
use sd_basic::json::json;
use sd_basic::log::{LOG_DEBUG, LOG_NULL};
use sd_basic::time::DualTimestamp;
use std::cmp::Ordering;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use sd_basic::{Errno, Result};
fn p(text: &str) -> Value {
    parse(text, ParseFlags::empty()).unwrap_or_else(|e| panic!("{text}: {e:?}"))
}

fn f(v: &Value) -> String {
    format(v, FormatFlags::empty()).unwrap()
}

fn error(text: &str) -> Errno {
    parse(text, ParseFlags::empty()).unwrap_err().errno
}

fn real_of(v: &Value) -> f64 {
    assert_eq!(variant_type(v), VariantType::Real);
    as_real(v).unwrap()
}

#[test]
#[expect(clippy::approx_constant, reason = "upstream's vector")]
fn scalars() {
    assert_eq!(error("x"), Errno::EINVAL);
    assert_eq!(error(""), Errno::ENODATA);
    assert_eq!(error(" "), Errno::EINVAL);

    for (text, expected) in [("0", 0), ("1234", 1234), ("18446744073709551615", u64::MAX)] {
        let v = p(text);
        assert_eq!(variant_type(&v), VariantType::Unsigned);
        assert_eq!(unsigned(&v), Some(expected));
    }
    for (text, expected) in [
        ("-0", 0),
        ("-1234", -1234),
        ("-9223372036854775808", i64::MIN),
    ] {
        assert_eq!(integer(&p(text)), Some(expected));
    }
    for (text, expected) in [
        ("18446744073709551616", 18446744073709551616.0),
        ("-9223372036854775809", -9223372036854775809.0),
        ("3.141", 3.141),
        ("0.0", 0.0),
        ("7e3", 7e3),
        ("-7e-3", -7e-3),
    ] {
        let d = real_of(&p(text));
        assert!((d - expected).abs() < 1e-10 || ((expected - d) / d).abs() < 1e-10);
    }
    assert_eq!(p("true"), json!(true));
    assert_eq!(p("false"), json!(false));
    assert_eq!(p("null"), Value::NULL);
}

#[test]
fn strings() {
    for (text, expected) in [
        (r#""""#, ""),
        (r#""foo""#, "foo"),
        (r#""foo\nfoo""#, "foo\nfoo"),
        ("\"\u{fffd}\"", "\u{fffd}"),
        (r#""\ufffd""#, "\u{fffd}"),
        (r#""\ud801\udc37""#, "\u{10437}"),
        (r#""\"\\\/\b\f\r\t""#, "\"\\/\x08\x0c\r\t"),
    ] {
        assert_eq!(p(text), json!(expected));
    }
    for bad in [
        r#""\uf""#,
        r#""\ud800a""#,
        r#""\udc00\udc00""#,
        r#""\u0000""#,
        r#""\x""#,
        "\"foo",
        "\"\x07\"",
        "\"\x7f\"",
    ] {
        assert_eq!(error(bad), Errno::EINVAL, "{bad}");
    }
    assert!(parse(b"\"\xff\"", ParseFlags::empty()).is_err());
}

/// Unicode has code points that are no characters, and Rust's strings may have them.
#[test]
fn code_points_that_are_no_characters() {
    let as_escape = |c: char| -> String {
        let units = c.encode_utf16(&mut [0; 2]).to_vec();
        units.iter().map(|u| format!("\\u{u:04x}")).collect()
    };
    let position = |text: String| {
        let e = parse(text, ParseFlags::empty()).unwrap_err();
        (e.errno, e.line, e.column as usize)
    };

    for n in [0xfdd0, 0xfdef, 0xfffe, 0xffff, 0x1fffe, 0x10ffff] {
        let c = char::from_u32(n).unwrap();
        let escape = as_escape(c);

        // As such it is a syntax error where the string starts, as an escape it is one of the
        // string, which was read by then.
        assert_eq!(position(format!("[\"a{c}\"]")), (Errno::EINVAL, 1, 2));
        assert_eq!(position(format!("{{\"{c}\":1}}")), (Errno::EINVAL, 1, 2));
        let end = 2 + escape.len() + 2;
        let unclean = (Errno::EUCLEAN, 1, end);
        assert_eq!(position(format!("[\"{escape}\"]")), unclean);
        assert_eq!(position(format!("{{\"{escape}\":1}}")), unclean);

        let s = format!("/a/{c}");
        for v in [
            json!(s),
            json!(["ok", s]),
            json!({ (s.as_str()): 1 }),
            json!({"a": [{"b": s}]}),
        ] {
            assert_eq!(check_strings(&v), Err(Errno::EUCLEAN));
            assert_eq!(format(&v, FormatFlags::empty()), Err(Errno::EUCLEAN));
            let mut out = Vec::new();
            let r = dump(Some(&v), FormatFlags::NEWLINE, &mut out);
            assert_eq!((r, out.len()), (Err(Errno::EUCLEAN), 0));
        }
    }
    for n in [0xfdcf, 0xfdf0, 0xfffd, 0x1fffd, 0x20000, 0x10fffd] {
        let c = char::from_u32(n).unwrap();
        assert_eq!(p(&format!("\"{c}\"")), json!(c.to_string()));
        assert_eq!(p(&format!("\"{}\"", as_escape(c))), json!(c.to_string()));
        assert_eq!(f(&json!(c.to_string())), format!("\"{c}\""));
    }
    assert_eq!(check_strings(&json!("a\0b")), Err(Errno::EINVAL));
}

#[test]
fn containers() {
    assert_eq!(p("{}"), json!({}));
    assert_eq!(p("\t {\n} \n"), json!({}));
    assert_eq!(p("[]"), json!([]));
    assert_eq!(p("\t [] \n\n"), json!([]));
    assert_eq!(
        p(r#"{"foo" : [true, false]}"#),
        json!({ "foo": [true, false] })
    );
    assert_eq!(p("[1, 2, -3]"), json!([1, 2, -3]));
    for bad in [
        "[1,]",
        "[,]",
        "{,}",
        r#"{"a"}"#,
        r#"{"a":}"#,
        r#"{"a":1,}"#,
        "[1 2]",
        "{1:2}",
        "]",
        "[}",
        "[1",
        "1 2",
        ":",
        ",",
    ] {
        assert_eq!(error(bad), Errno::EINVAL, "{bad}");
    }
}

#[test]
fn values_survive_formatting() {
    for text in [
        r#"{"k": "v", "foo": [1, 2, 3], "bar": {"zap": null}}"#,
        r#"{"mutant": [1, null, "1", {"1": [1, "1"]}], "thisisaverylongproperty": 1.27}"#,
        r#"{"foo" : "\u0935\u093f\u0935\u0947\u0915\u0916\u094d\u092f\u093e\u0924\u093f\u0930\u0935\u093f\u092a\u094d\u0932\u0935\u093e\u0020\u0939\u093e\u0928\u094b\u092a\u093e\u092f\u0903\u0964"}"#,
        "[ 0, -0, 0.0, -0.0, 0.000, -0.000, 0e0, -0e0, 0e+0, -0e-0, 0e-0, -0e000, 0e+000 ]",
    ] {
        let v = p(text);
        assert!(equal(&v, &p(&f(&v))));
        for flags in [FormatFlags::PRETTY, FormatFlags::SEQ, FormatFlags::SSE] {
            let formatted = format(&v, flags).unwrap();
            assert!(formatted.ends_with('\n'));
            if flags == FormatFlags::PRETTY {
                assert!(equal(&v, &p(&formatted)));
            }
        }
        let censored = format_censored(&v, FormatFlags::empty(), &[""]).unwrap();
        assert_eq!(censored, r#""<sensitive data>""#);
    }
}

#[test]
fn zeroes_are_all_alike() {
    let v = p("[ 0, -0, 0.0, -0.0, 0.000, -0.000, 0e0, -0e0, 0e+0, -0e-0, 0e-0, -0e000, 0e+000 ]");
    let zeroes = v.as_array().unwrap();
    assert_eq!(zeroes.len(), 13);
    for w in zeroes {
        assert_eq!(integer(w), Some(0));
        assert_eq!(unsigned(w), Some(0));
        assert_eq!(as_real(w), Some(0.0));
        assert!(!is_negative(w));
        assert!(zeroes.iter().all(|q| equal(w, q)));
    }
    assert_eq!(f(&zeroes[1]), "0");
    assert_eq!(f(&zeroes[3]), "0.000000000000000000000e+00");
}

#[test]
fn formats() {
    let v = p(r#"{"a":[1,"x"],"b":{},"c":[],"d":true,"e":0.5}"#);
    assert_eq!(
        f(&v),
        r#"{"a":[1,"x"],"b":{},"c":[],"d":true,"e":5.000000000000000000000e-01}"#
    );
    assert_eq!(
        format(&v, FormatFlags::PRETTY).unwrap(),
        "{\n\t\"a\" : [\n\t\t1,\n\t\t\"x\"\n\t],\n\t\"b\" : {},\n\t\"c\" : [],\n\t\"d\" : true,\n\t\"e\" : 5.000000000000000000000e-01\n}\n"
    );
    let one = json!(1);
    assert_eq!(format(&one, FormatFlags::NEWLINE).unwrap(), "1\n");
    assert_eq!(format(&one, FormatFlags::SEQ).unwrap(), "\x1e1\n");
    assert_eq!(format(&one, FormatFlags::SSE).unwrap(), "data: 1\n\n");
    assert_eq!(format(&one, FormatFlags::OFF), Err(Errno::ENOEXEC));
    assert_eq!(f(&json!("\x01\x7f/\"")), "\"\\u0001\x7f/\\\"\"");

    let dumped = |v: Option<&Value>, flags| {
        let mut out = Vec::new();
        dump(v, flags, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    };
    assert_eq!(dumped(None, FormatFlags::empty()), "");
    assert_eq!(dumped(None, FormatFlags::EMPTY_ARRAY), "[]");
    assert_eq!(dumped(None, FormatFlags::EMPTY_OBJECT), "{}");
}

#[test]
fn build() {
    assert!(equal(&json!("hallo"), &p(" \"hallo\"   ")));
    assert!(!equal(&json!("hallo"), &json!("pief")));

    let a = Builder::new()
        .integer("one", 7)
        .real("two", 2.0)
        .enumeration("four", "foo-bar-baz")
        .integer("three", 0)
        .build();
    let b = Builder::new()
        .integer("two", 2)
        .string("four", "foo_bar_baz")
        .real("three", 0.0)
        .real("one", 7.0)
        .build();
    assert!(equal(&a, &b));

    let v = real(std::f64::consts::PI);
    assert_eq!(f(&v), f(&p(&f(&v))));

    let v = Builder::new()
        .string("x", "y")
        .pair_condition(false, "p", "q")
        .pair_condition(true, "z", "a")
        .pair_condition(false, "j", strv(["k", "u", "i"]))
        .string("b", "c")
        .string("n", None)
        .string_non_empty("empty", "")
        .strv_non_empty::<&str>("none", [])
        .non_null("null", Value::NULL)
        .unsigned_non_zero("zero", 0u32)
        .finite_usec("forever", u64::MAX)
        .strv_env_pair_non_empty("env", [("A", "1"), ("B", "")])
        .build();
    assert_eq!(
        f(&v),
        r#"{"x":"y","z":"a","b":"c","n":null,"env":["A=1","B="]}"#
    );

    let id = [
        0xd4, 0x4e, 0x1b, 0x6e, 0x5c, 0x7c, 0x4a, 0x0d, 0x9d, 0x0a, 0x6b, 0x4c, 0x0a, 0x9b, 0x3f,
        0x21,
    ];
    assert_eq!(id128(&id), json!("d44e1b6e5c7c4a0d9d0a6b4c0a9b3f21"));
    assert_eq!(uuid(&id), json!("d44e1b6e-5c7c-4a0d-9d0a-6b4c0a9b3f21"));
    assert_eq!(base64(b"foobar!"), json!("Zm9vYmFyIQ=="));
    assert_eq!(hex(b"foo"), json!("666f6f"));
    assert_eq!(octescape(b"a\\\xff"), json!("a\\134\\377"));
    assert_eq!(byte_array(&[1, 255]), json!([1, 255]));
    let ts = |realtime, monotonic| {
        dual_timestamp(&DualTimestamp {
            realtime,
            monotonic,
        })
    };
    assert_eq!(ts(0, u64::MAX), Value::NULL);
    assert_eq!(ts(5, 0), json!({"realtime": 5, "monotonic": 0}));
}

#[test]
fn files() {
    let parse_bytes = |text: &[u8]| parse_file(&mut &text[..], None, ParseFlags::empty());
    assert_eq!(parse_bytes(b"").unwrap_err().errno, Errno::ENODATA);
    assert_eq!(parse_bytes(b"kookoo").unwrap_err().errno, Errno::EINVAL);
    assert_eq!(parse_bytes(b"1\x002").unwrap_err().errno, Errno::EBADMSG);
    assert_eq!(
        parse_bytes(b"{ \"foo\" : 4711 }").unwrap(),
        json!({"foo": 4711})
    );
}

#[test]
fn depth() {
    for open in ["[", r#"{"a":"#] {
        assert_eq!(error(&open.repeat(2049)), Errno::ELNRNG);
        // Not refused for its depth, but because it ends too early.
        assert_eq!(error(&open.repeat(2048)), Errno::EINVAL);
    }
}

#[test]
fn normalizing() {
    let mut v = json!({"b": "x", "c": "y", "a": "z"});
    assert!(!is_sorted(&v));
    assert!(!is_normalized(&v));

    let mut w = json!({"bar": "zzz", "foo": v});
    assert!(is_sorted(&w));
    assert!(!is_normalized(&w));
    assert_eq!(f(&w), r#"{"bar":"zzz","foo":{"b":"x","c":"y","a":"z"}}"#);

    sort(&mut v).unwrap();
    assert!(is_sorted(&v) && is_normalized(&v));
    assert_eq!(f(&v), r#"{"a":"z","b":"x","c":"y"}"#);

    normalize(&mut w).unwrap();
    assert!(is_sorted(&w) && is_normalized(&w));
    assert_eq!(f(&w), r#"{"bar":"zzz","foo":{"a":"z","b":"x","c":"y"}}"#);

    assert_eq!(
        normalize(&mut json!({"b": 0.5, "a": 1})),
        Err(Errno::ENOTUNIQ)
    );
    assert_eq!(normalize(&mut json!(0.5)), Err(Errno::EMEDIUMTYPE));
    assert_eq!(sort(&mut json!(["b", "a"])), Ok(()));
}

#[test]
fn floats() {
    let v: Value = [
        f64::MIN_POSITIVE,
        f64::MAX,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        0.0,
        10.0,
        -10.0,
        f64::MIN_POSITIVE / 2.0,
        -f64::MIN_POSITIVE / 2.0,
    ]
    .into_iter()
    .map(real)
    .collect();

    let check = |v: &Value| {
        let near = |i: usize, expected: f64| (1.0 - expected / real_of(&v[i])).abs() <= 0.0001;
        assert!(near(0, f64::MIN_POSITIVE));
        assert!(near(1, f64::MAX));
        assert!(v[2].is_null() && v[3].is_null() && v[4].is_null());
        for (i, expected) in [(5, 0), (6, 10), (7, -10)] {
            assert_eq!(variant_type(&v[i]), VariantType::Real);
            assert_eq!(integer(&v[i]), Some(expected));
        }
        assert!(near(8, f64::MIN_POSITIVE / 2.0) && !is_integer(&v[8]));
        assert!(near(9, -f64::MIN_POSITIVE / 2.0) && !is_integer(&v[9]));
    };
    check(&v);
    check(&p(&f(&v)));
}

#[test]
fn conversions_only_without_loss() {
    assert_eq!(integer(&json!(u64::MAX)), None);
    assert_eq!(unsigned(&json!(-1)), None);
    assert_eq!(as_real(&json!(u64::MAX - 1)), None);
    assert_eq!(as_real(&json!(1u64 << 53)), Some(9007199254740992.0));
    assert_eq!(integer(&json!(9223372036854775808.0)), None);
    assert_eq!(unsigned(&json!(9223372036854775808.0)), Some(1 << 63));
    assert_eq!(unsigned(&json!(18446744073709551616.0)), None);
    assert!(has_type(&json!(-1), VariantType::Number));
    assert!(!has_type(&json!("1"), VariantType::Number));
}

#[test]
fn editing_objects_and_arrays() {
    let mut v = Value::NULL;
    assert_eq!(set_field(&mut v, "foo", Value::NULL), Ok(()));
    assert_eq!(v, json!({"foo": null}));
    assert_eq!(set_field(&mut v, "bar", json!("quux")), Ok(()));
    assert_eq!(set_field(&mut v, "foo", json!("quux2")), Ok(()));
    assert_eq!(v.to_string(), r#"{"bar":"quux","foo":"quux2"}"#);
    assert_eq!(
        set_field(&mut json!(1), "foo", Value::NULL),
        Err(Errno::EINVAL)
    );

    let mut w = Value::NULL;
    for (k, x) in [("b", "x"), ("c", "y"), ("a", "z")] {
        merge_object(&mut w, &json!({k: x})).unwrap();
    }
    assert!(equal(&w, &json!({"b": "x", "c": "y", "a": "z"})));
    assert_eq!(filter(&mut w, &["a", "c", "q"]), Ok(2));
    assert_eq!(w, json!({"b": "x"}));

    let l = json!(["foo", "bar", "baz", "bar", "baz", "foo", "qux", "baz"]);
    let (mut wd, mut nd) = (Value::NULL, Value::NULL);
    for i in l.as_array().unwrap() {
        append_array(&mut wd, i.clone()).unwrap();
        append_array_nodup(&mut nd, i.clone()).unwrap();
    }
    assert_eq!(wd, l);
    assert_eq!(nd, json!(["foo", "bar", "baz", "qux"]));
}

#[test]
fn duplicate_keys_are_reported() {
    let text = r#"{"a":[{"b":1,"b":2,"c":3,"d":4,"b":5}],"a":4}"#;
    let v = parse(text, ParseFlags::empty()).unwrap();
    assert_eq!(v, json!({"a": [{"b": 1, "c": 3, "d": 4}]}));
    assert!(v.has_repeated_fields());
    assert_eq!(v.to_string(), text);
    let v = parse(r#"{"a":1,"b":{"a":2}}"#, ParseFlags::empty()).unwrap();
    assert!(!v.has_repeated_fields());

    #[derive(Debug, Default, PartialEq)]
    struct Both {
        a: u32,
        b: u32,
    }
    let table: &[DispatchField<Both>] = crate::dispatch_table! { Both;
        "a", VariantType::Unsigned, dispatch_uint32, a, 0;
        "b", VariantType::Unsigned, dispatch_uint32, b, 0;
    };
    let go = |text: &str, flags| {
        let mut both = Both::default();
        let r = dispatch(
            &parse(text, ParseFlags::empty()).unwrap(),
            table,
            flags,
            &mut both,
        );
        (
            r.map_err(|e| (e.errno, e.bad_field.unwrap_or_default())),
            both,
        )
    };
    let twice = r#"{"a":1,"b":2,"a":3,"b":4}"#;
    let error = Err((Errno::ENOTUNIQ, "a".to_owned()));
    assert_eq!(
        go(twice, DispatchFlags::empty()),
        (error, Both { a: 1, b: 2 })
    );
    let lax = DispatchFlags::PERMISSIVE;
    assert_eq!(go(twice, lax), (Ok(2), Both { a: 1, b: 2 }));
    assert_eq!(go(r#"{"a":"x","a":3}"#, lax), (Ok(1), Both { a: 3, b: 0 }));

    // Null is no object, unlike no value at all.
    let error = Err((Errno::EINVAL, String::new()));
    assert_eq!(go("null", DispatchFlags::empty()), (error, Both::default()));
    let r = dispatch(
        &Value::NULL,
        table,
        DispatchFlags::empty(),
        &mut Both::default(),
    );
    assert_eq!(r, Ok(0));
}

#[test]
fn several_values_in_one_text() {
    let e = parse("4711 512", ParseFlags::empty()).unwrap_err();
    assert_eq!((e.errno, e.line, e.column), (Errno::EINVAL, 1, 6));

    let mut text: &[u8] = b"4711 512";
    assert_eq!(
        parse_continue(&mut text, ParseFlags::empty()),
        Ok(json!(4711))
    );
    assert_eq!(text, b" 512");
    assert_eq!(
        parse_continue(&mut text, ParseFlags::empty()),
        Ok(json!(512))
    );
    assert_eq!(text, b"");
    assert_eq!(
        parse_continue(&mut text, ParseFlags::empty())
            .unwrap_err()
            .errno,
        Errno::EINVAL
    );
}

#[test]
fn must_be() {
    let object = ParseFlags::MUST_BE_OBJECT;
    let array = ParseFlags::MUST_BE_ARRAY;
    for text in ["null", "true", "\"foo\"", "4711", "-4711", "-4.5"] {
        assert!(parse(text, ParseFlags::empty()).is_ok());
        for flags in [object, array, object | array] {
            assert_eq!(parse(text, flags).unwrap_err().errno, Errno::EINVAL);
        }
    }
    for (text, right, wrong) in [("{}", object, array), ("[]", array, object)] {
        assert!(parse(text, ParseFlags::empty()).is_ok());
        assert!(parse(text, right).is_ok());
        assert!(parse(text, right | wrong).is_ok());
        assert_eq!(parse(text, wrong).unwrap_err().errno, Errno::EINVAL);
    }
}

#[test]
fn comparing() {
    use Ordering::{Equal, Greater, Less};
    for (a, b, expected) in [
        ("null", "\"a\"", Less),
        ("", "\"a\"", Less),
        ("0", "1", Less),
        ("1", "0", Greater),
        ("0", "0", Equal),
        ("1", "1", Equal),
        ("1", "null", Greater),
        ("null", "1", Less),
        ("null", "null", Equal),
        ("false", "true", Less),
        ("true", "false", Greater),
        ("true", "true", Equal),
        ("false", "false", Equal),
        ("\"a\"", "\"b\"", Less),
        ("\"b\"", "\"a\"", Greater),
        ("18446744073709551615", "0", Greater),
        ("0", "18446744073709551615", Less),
        ("18446744073709551615", "18446744073709551615", Equal),
        ("-9223372036854775808", "18446744073709551615", Less),
        ("18446744073709551615", "-9223372036854775808", Greater),
        ("1.1", "3.4", Less),
        ("1", "3.4", Less),
        ("[1,2]", "[1,2]", Equal),
        ("[1,2]", "[2,1]", Less),
        ("[1,2]", "[1,2,3]", Less),
        ("{}", r#"{"a":"b"}"#, Less),
        (r#"{"a":"b"}"#, r#"{"a":"b"}"#, Equal),
        (r#"{"a":"b"}"#, r#"{"b":"c"}"#, Greater),
        (r#"{"a":"b","b":"c"}"#, r#"{"b":"c","a":"b"}"#, Equal),
        (r#"{"a":"b","b":"c"}"#, r#"{"a":"b"}"#, Greater),
    ] {
        let v = |text: &str| (!text.is_empty()).then(|| p(text));
        let (x, y) = (v(a), v(b));
        assert_eq!(
            json_variant_compare(x.as_ref(), y.as_ref()),
            expected,
            "{a} {b}"
        );
        let reverse = json_variant_compare(y.as_ref(), x.as_ref());
        assert_eq!(reverse, expected.reverse(), "{b} {a}");
    }
}

fn run<T>(v: &Value, table: &[DispatchField<T>], flags: DispatchFlags, target: &mut T) -> Result {
    dispatch(v, table, flags, target)?;
    Ok(())
}

/// A table with one field "a" for a dispatcher, and what comes of it for one value.
macro_rules! one {
    ($f:expr, $type:ty, $start:expr, $flags:expr, $($v:tt)+) => {{
        struct Target {
            a: $type,
        }
        let mut t = Target { a: $start };
        let table = crate::dispatch_table! { Target; "a", _, $f, a, $flags; };
        run(
            &json!({ "a": $($v)+ }),
            table,
            DispatchFlags::empty(),
            &mut t,
        )
        .map(|()| t.a)
    }};
}

#[test]
fn dispatching_integers() {
    assert_eq!(one!(dispatch_uint64, u64, 0, 0, u64::MAX), Ok(u64::MAX));
    assert_eq!(
        one!(dispatch_uint64, u64, 0, 0, "18446744073709551615"),
        Ok(u64::MAX)
    );
    assert_eq!(one!(dispatch_int64, i64, 0, 0, i64::MIN), Ok(i64::MIN));
    assert_eq!(
        one!(dispatch_int64, i64, 0, 0, "-9223372036854775808"),
        Ok(i64::MIN)
    );
    assert_eq!(one!(dispatch_uint32, u32, 0, 0, u32::MAX), Ok(u32::MAX));
    assert_eq!(one!(dispatch_uint32, u32, 0, 0, "4294967295"), Ok(u32::MAX));
    assert_eq!(one!(dispatch_int32, i32, 0, 0, i32::MIN), Ok(i32::MIN));
    assert_eq!(one!(dispatch_int32, i32, 0, 0, "-2147483648"), Ok(i32::MIN));
    assert_eq!(one!(dispatch_uint16, u16, 0, 0, u16::MAX), Ok(u16::MAX));
    assert_eq!(one!(dispatch_uint16, u16, 0, 0, "65535"), Ok(u16::MAX));
    assert_eq!(one!(dispatch_int16, i16, 0, 0, i16::MIN), Ok(i16::MIN));
    assert_eq!(one!(dispatch_int16, i16, 0, 0, "-32768"), Ok(i16::MIN));
    assert_eq!(one!(dispatch_uint8, u8, 0, 0, u8::MAX), Ok(u8::MAX));
    assert_eq!(one!(dispatch_uint8, u8, 0, 0, "255"), Ok(u8::MAX));
    assert_eq!(one!(dispatch_int8, i8, 0, 0, i8::MIN), Ok(i8::MIN));
    assert_eq!(one!(dispatch_int8, i8, 0, 0, "-128"), Ok(i8::MIN));

    assert_eq!(one!(dispatch_uint8, u8, 0, 0, 256), Err(Errno::ERANGE));
    assert_eq!(one!(dispatch_uint64, u64, 0, 0, -1), Err(Errno::EINVAL));
    assert_eq!(one!(dispatch_uint32, u32, 0, 0, null), Ok(u32::MAX));
    assert_eq!(one!(dispatch_int32, i32, 0, 0, null), Ok(-1));
}

#[test]
fn dispatching_enums() {
    sd_basic::string_table! {
        enum My { Foo = "myfoo", Bar = "mybar", Baz = "mybaz", Dashes = "with-some-dashes" }
    }
    fn dispatch_my(n: &str, v: &Value, f: DispatchFlags, t: &mut Option<My>) -> Result {
        dispatch_enum(n, v, f, t, My::from_string)
    }
    assert_eq!(
        one!(dispatch_my, Option<My>, None, 0, "mybaz"),
        Ok(Some(My::Baz))
    );
    assert_eq!(
        one!(dispatch_my, Option<My>, Some(My::Bar), 0, null),
        Ok(None)
    );
    assert_eq!(
        one!(dispatch_my, Option<My>, None, 0, "with_some_dashes"),
        Ok(Some(My::Dashes))
    );
    assert_eq!(
        one!(dispatch_my, Option<My>, None, 0, "x"),
        Err(Errno::EINVAL)
    );
}

#[test]
fn dispatching_doubles() {
    let d = |v: Value| one!(dispatch_double, f64, 0.0, 0, v);
    assert_eq!(d(json!(0.5)), Ok(0.5));
    assert_eq!(d(json!(-0.5)), Ok(-0.5));
    for s in ["infinity", "inf"] {
        assert_eq!(d(json!(s)), Ok(f64::INFINITY));
        assert_eq!(d(json!(format!("-{s}"))), Ok(f64::NEG_INFINITY));
    }
    assert!(d(json!("nan")).unwrap().is_nan());
    assert!(d(json!(true)).is_err());
}

#[test]
fn dispatching_with_flags() {
    #[derive(Default, Debug, PartialEq)]
    struct Data {
        x1: Option<String>,
        x2: Option<String>,
    }
    let j = json!({"x1": "foo", "x2": null});
    macro_rules! table {
        ($type1:tt $(:: $v1:ident)?, $f1:expr; $type2:tt $(:: $v2:ident)?, $f2:expr) => {
            crate::dispatch_table! { Data;
                "x1", $type1 $(:: $v1)?, dispatch_string, x1, $f1;
                "x2", $type2 $(:: $v2)?, dispatch_string, x2, $f2;
            }
        };
    }
    let go = |table: &[DispatchField<Data>], flags| {
        let mut d = Data::default();
        dispatch(&j, table, flags, &mut d).map(|n| (n, d.x1))
    };
    let none = DispatchFlags::empty();

    assert_eq!(
        go(table!(_, 0; _, 0), none).unwrap(),
        (2, Some("foo".into()))
    );
    assert!(
        go(
            table!(VariantType::String, 0; VariantType::String, NULLABLE),
            none
        )
        .is_ok()
    );
    for bad in [
        table!(_, 0; VariantType::String, 0),
        table!(_, 0; _, REFUSE_NULL),
        table!(_, 0; VariantType::String, NULLABLE | REFUSE_NULL),
        table!(VariantType::Integer, 0; _, 0),
    ] {
        let e = go(bad, none).unwrap_err();
        assert_eq!(e.errno, Errno::EINVAL);
        assert!(e.bad_field.is_some());
        assert!(go(bad, DispatchFlags::PERMISSIVE).is_ok());
    }

    let one = &table!(_, 0; _, 0)[..1];
    let e = go(one, none).unwrap_err();
    assert_eq!(
        (e.errno, e.bad_field.as_deref()),
        (Errno::EADDRNOTAVAIL, Some("x2"))
    );
    assert_eq!(go(one, DispatchFlags::ALLOW_EXTENSIONS).unwrap().0, 1);
    assert_eq!(go(one, DispatchFlags::PERMISSIVE).unwrap().0, 1);

    let missing = crate::dispatch_table! { Data; "x3", _, dispatch_string, x1, MANDATORY; };
    let e = go(missing, DispatchFlags::ALLOW_EXTENSIONS).unwrap_err();
    assert_eq!(
        (e.errno, e.bad_field.as_deref()),
        (Errno::ENXIO, Some("x3"))
    );

    let mut d = Data::default();
    assert_eq!(
        dispatch(&Value::NULL, table!(_, 0; _, 0), none, &mut d),
        Ok(0)
    );
    let e = dispatch(&json!([]), table!(_, 0; _, 0), none, &mut d).unwrap_err();
    assert_eq!((e.errno, e.bad_field), (Errno::EINVAL, None));
}

#[test]
fn dispatching_strings() {
    let s = |x: &str| Some(x.to_owned());
    assert_eq!(
        one!(dispatch_string, Option<String>, None, 0, "a\"b"),
        Ok(s("a\"b"))
    );
    assert_eq!(
        one!(dispatch_string, Option<String>, None, STRICT, "a\"b"),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        one!(dispatch_string, Option<String>, s("x"), 0, null),
        Ok(None)
    );
    assert_eq!(
        one!(dispatch_strv, Vec<String>, vec![], 0, ["a", "b"]).unwrap(),
        ["a", "b"]
    );
    assert_eq!(
        one!(dispatch_strv, Vec<String>, vec![], 0, "a").unwrap(),
        ["a"]
    );
    assert_eq!(
        one!(dispatch_strv, Vec<String>, vec![], 0, ["a", 1]),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        one!(dispatch_path, Option<String>, None, 0, "/a//b"),
        Ok(s("/a//b"))
    );
    assert_eq!(
        one!(dispatch_path, Option<String>, None, STRICT, "/a/../b"),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        one!(dispatch_path, Option<String>, None, 0, "a/b"),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        one!(dispatch_filename, Option<String>, None, 0, "a/b"),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        one!(
            dispatch_strv_environment,
            Vec<String>,
            vec![],
            0,
            ["A=1", "B=2", "A=3"]
        )
        .unwrap(),
        ["A=3", "B=2"]
    );
    assert_eq!(
        one!(dispatch_strv_environment, Vec<String>, vec![], 0, ["1=2"]),
        Err(Errno::EINVAL)
    );
}

#[test]
fn dispatching_unit_names() {
    let u = |v: &str, flags| one!(dispatch_unit_name, Option<String>, None, flags, v);
    let (plain, instance, template) = (
        "myservice.service",
        "myservice@instance1.service",
        "myservice@.service",
    );
    let bad = Err(Errno::EINVAL);
    for (name, strict, normal) in [
        (plain, true, true),
        (instance, false, true),
        (template, false, false),
    ] {
        let good = Ok(Some(name.to_owned()));
        assert_eq!(
            u(name, STRICT),
            if strict { good.clone() } else { bad.clone() }
        );
        assert_eq!(u(name, 0), if normal { good.clone() } else { bad.clone() });
        assert_eq!(u(name, RELAX), good);
    }
    assert_eq!(
        one!(dispatch_user_group_name, Option<String>, None, 0, "a b"),
        bad
    );
}

#[test]
fn dispatching_access_modes() {
    let m = |v: Value, flags| one!(dispatch_access_mode, u32, 1, flags, v);
    assert_eq!(m(json!("0755"), 0), Ok(0o755));
    assert_eq!(m(json!(448), 0), Ok(0o700));
    assert_eq!(m(Value::NULL, 0), Ok(u32::MAX));
    assert_eq!(m(json!("01755"), 0), Ok(0o1755));
    assert_eq!(m(json!("01755"), STRICT), Err(Errno::ERANGE));
}

#[test]
fn dispatching_job_ids() {
    let id = |v: Value| one!(dispatch_job_id, u32, 99, 0, v);
    assert_eq!(id(json!(1)), Ok(1));
    assert_eq!(id(json!(4294967295u32)), Ok(u32::MAX));
    assert_eq!(id(Value::NULL), Ok(0));
    assert_eq!(id(json!(0)), Err(Errno::EINVAL));
    assert_eq!(id(json!(-1)), Err(Errno::EINVAL));
}

#[test]
fn dispatching_processes() {
    use sd_basic::pidref::{
        PidRef, pidref_equal, pidref_is_automatic, pidref_is_remote, pidref_is_set,
    };
    use sd_basic::pidref::{pidref_set_pid, pidref_set_self};

    let pid = |v: Value, flags| one!(dispatch_pidref, PidRef, PidRef::NULL, flags, v);
    let (myself, pid1) = (pidref_set_self().unwrap(), pidref_set_pid(1).unwrap());
    let json_of = |p: &PidRef| json_variant_new_pidref(p).unwrap();

    let parsed = pid(json_of(&myself), STRICT).unwrap();
    assert!(pidref_equal(&parsed, &myself) && !pidref_equal(&parsed, &pid1));
    let parsed = pid(json_of(&pid1), STRICT).unwrap();
    assert!(pidref_equal(&parsed, &pid1));
    assert_eq!(pid(json!(1), 0).unwrap().pid, 1);
    assert_eq!(pid(json!("1"), 0).unwrap().pid, 1);

    // Of another boot.
    let remote = json!({"pid": 1, "pidfdId": 4711, "bootId": "0102030405060708090a0b0c0d0e0f10"});
    let parsed = pid(remote.clone(), 0).unwrap();
    assert!(pidref_is_set(&parsed) && pidref_is_remote(&parsed));
    assert!(!pidref_equal(&parsed, &pid1));
    assert_eq!(pid(remote, STRICT).unwrap_err(), Errno::ESRCH);

    // Another process that had this PID.
    if myself.fd.is_some() {
        let old = json!({"pid": myself.pid, "pidfdId": 1});
        assert_eq!(pid(old.clone(), STRICT).unwrap_err(), Errno::ESRCH);
        assert_eq!(pid(old, 0).unwrap().pid, myself.pid);
    }

    let error = |v: Value, flags| pid(v, flags).unwrap_err();
    assert!(pidref_is_automatic(&pid(json!({"pid": 0}), RELAX).unwrap()));
    assert!(!pidref_is_set(&pid(Value::NULL, 0).unwrap()));
    assert_eq!(error(json!({"pid": 0}), 0), Errno::EINVAL);
    assert_eq!(error(json!(-1), 0), Errno::EINVAL);
    assert_eq!(error(json!({"pidfdId": 1}), 0), Errno::ENXIO);
    assert_eq!(error(json!([]), 0), Errno::EINVAL);
}

#[test]
fn dispatching_device_numbers() {
    let dev = libc::makedev(123, 456);
    assert_eq!(one!(dispatch_devnum, u64, 0, 0, devnum(dev)), Ok(dev));
    assert_eq!(one!(dispatch_devnum, u64, 1, 0, null), Ok(0));
    for bad in [libc::makedev(1 << 12, 456), libc::makedev(123, 1 << 20)] {
        assert_eq!(
            one!(dispatch_devnum, u64, 0, 0, devnum(bad)),
            Err(Errno::EINVAL)
        );
    }
}

#[test]
fn dispatching_addresses() {
    let v4 = |v: Value| one!(dispatch_in_addr, Ipv4Addr, Ipv4Addr::BROADCAST, 0, v);
    let address = Ipv4Addr::new(192, 168, 1, 1);
    assert_eq!(v4(json!([192, 168, 1, 1])), Ok(address));
    assert_eq!(v4(json!("192.168.1.1")), Ok(address));
    assert_eq!(v4(Value::NULL), Ok(Ipv4Addr::UNSPECIFIED));
    for bad in [
        json!([192, 168, 1]),
        json!([192, 168, 1, 1, 1]),
        json!(true),
        json!([256, 0, 0, 0]),
        json!([-1, 0, 0, 0]),
        json!("::1"),
        json!("foo"),
    ] {
        assert_eq!(v4(bad), Err(Errno::EINVAL));
    }

    let v6 = |v: Value| one!(dispatch_in6_addr, Ipv6Addr, Ipv6Addr::LOCALHOST, 0, v);
    assert_eq!(
        v6(byte_array(&Ipv6Addr::LOCALHOST.octets())),
        Ok(Ipv6Addr::LOCALHOST)
    );
    assert_eq!(v6(json!("::1")), Ok(Ipv6Addr::LOCALHOST));
    assert_eq!(v6(Value::NULL), Ok(Ipv6Addr::UNSPECIFIED));
    assert_eq!(v6(json!([192, 168, 1, 1])), Err(Errno::EINVAL));

    let any = |v: Value| one!(dispatch_in_addr_data, Option<IpAddr>, None, 0, v);
    assert_eq!(any(json!("192.168.1.1")), Ok(Some(address.into())));
    assert_eq!(any(json!("::1")), Ok(Some(Ipv6Addr::LOCALHOST.into())));
    assert_eq!(any(Value::NULL), Ok(None));
    assert_eq!(any(json!([1, 2])), Err(Errno::EINVAL));
}

#[test]
fn dispatching_the_rest() {
    let level = |v: Value, flags| one!(dispatch_log_level, i32, 0, flags, v);
    assert_eq!(level(json!(7), 0), Ok(LOG_DEBUG));
    assert_eq!(level(Value::NULL, 0), Ok(libc::LOG_INFO));
    assert_eq!(level(Value::NULL, RELAX), Ok(LOG_NULL));
    assert_eq!(level(json!(-5), RELAX), Ok(LOG_NULL));
    assert_eq!(level(Value::NULL, STRICT), Err(Errno::EINVAL));
    assert_eq!(level(json!(8), 0), Err(Errno::EINVAL));

    assert_eq!(one!(dispatch_signal, i32, 0, 0, "SIGTERM"), Ok(15));
    assert_eq!(one!(dispatch_signal, i32, 0, 0, 15), Ok(15));
    assert_eq!(one!(dispatch_signal, i32, 0, 0, 0), Err(Errno::EINVAL));
    assert_eq!(one!(dispatch_uid_gid, u32, 0, 0, 65535), Err(Errno::EINVAL));
    assert_eq!(one!(dispatch_uid_gid, u32, 0, 0, null), Ok(u32::MAX));
    assert_eq!(one!(dispatch_ifindex, i32, 1, RELAX, 0), Ok(0));
    assert_eq!(one!(dispatch_ifindex, i32, 1, 0, 0), Err(Errno::EINVAL));
    assert_eq!(
        one!(dispatch_address_family, i32, 1, 0, 2),
        Ok(libc::AF_INET)
    );
    assert_eq!(
        one!(dispatch_address_family, i32, 1, 0, null),
        Err(Errno::ERANGE)
    );
    assert_eq!(
        one!(dispatch_tristate, Option<bool>, Some(true), 0, null),
        Ok(None)
    );
    assert_eq!(one!(dispatch_bool, bool, true, 0, null), Ok(false));
    assert_eq!(
        one!(dispatch_unbase64, Vec<u8>, vec![], 0, "Zm9v").unwrap(),
        b"foo"
    );
    assert_eq!(
        one!(dispatch_unhex, Vec<u8>, vec![], 0, "666f6f").unwrap(),
        b"foo"
    );
    assert_eq!(
        one!(dispatch_unhex, Vec<u8>, vec![], 0, "6"),
        Err(Errno::EPIPE)
    );
    let v = one!(dispatch_dual_timestamp, DualTimestamp, DualTimestamp::NULL, 0, {"realtime": 1, "monotonic": 2});
    assert_eq!(v.map(|t| (t.realtime, t.monotonic)), Ok((1, 2)));
}

/// `test_source()` of upstream, without its output.
#[test]
fn values_know_where_they_were() {
    let text =
        "{\n\"foo\" : \"bar\",\n\"qüüx\" : [ 1, 2,\n-3,\n4 ,  5 , null, {} ],\n  \"q\" : true}";
    let v = parse_with_source(text, "waldo", ParseFlags::empty()).unwrap();
    let at = |v: &Value| v.position().to_string();
    assert_eq!(at(&v), "waldo:1:1");
    assert_eq!(at(&v["foo"]), "waldo:2:9");
    assert_eq!(at(&v["qüüx"]), "waldo:3:10");
    assert_eq!(at(&v["qüüx"][1]), "waldo:3:15");
    assert_eq!(at(&v["qüüx"][2]), "waldo:4:1");
    assert_eq!(at(&v["qüüx"][5]), "waldo:5:10");
    assert_eq!(at(&v["qüüx"][6]), "waldo:5:16");
    assert_eq!(at(&v["q"]), "waldo:6:9");

    let same = parse(text, ParseFlags::empty()).unwrap();
    assert_eq!(at(&same["q"]), "(string):6:9");
    assert_eq!(v, same);

    // What is changed is not what was there, but its parts are.
    let mut changed = v;
    let mut other = changed.clone();
    assert_eq!(filter(&mut changed, &["nothing"]), Ok(0));
    assert_eq!(at(&changed), "waldo:1:1");
    assert_eq!(filter(&mut changed, &["q"]), Ok(1));
    set_field(&mut other, "x", json!(1)).unwrap();
    for v in [&changed, &other] {
        assert_eq!(at(v), "");
        assert_eq!(at(&v["foo"]), "waldo:2:9");
    }
    assert_eq!(at(&other["x"]), "");
}
