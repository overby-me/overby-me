use super::*;

#[test]
fn numbers_in_strings() {
    assert_eq!(decimal("18446744073709551615"), Some(u64::MAX));
    for bad in [
        "",
        "-1",
        "+1",
        " 1",
        "1 ",
        "0x1",
        "18446744073709551616",
        "1.0",
    ] {
        assert_eq!(decimal(bad), None, "{bad:?}");
    }
    assert_eq!(id("7"), Some(7));
    for bad in ["07", "", "x", "4294967296"] {
        assert_eq!(id(bad), None, "{bad:?}");
    }
}

#[test]
fn a_value_and_what_follows() {
    assert_eq!(
        parse_prefix(b"{} \n\0\0"),
        Ok((Value::Object(Map::new()), 4))
    );
    assert!(parse_prefix(b"").is_err());
    assert!(parse_prefix(b"{").is_err());
    let nested = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
    assert!(parse_prefix(nested(32).as_bytes()).is_ok());
    assert!(parse_prefix(nested(33).as_bytes()).is_err());
}

/// As json-c does it, see the head of the module
#[test]
fn names_that_are_there_twice() {
    let (v, _) = parse_prefix(br#"{"a":1,"b":2,"a":{"x":3,"x":4}}"#).unwrap();
    assert_eq!(v.to_string(), r#"{"a":{"x":4},"b":2}"#);
}

#[test]
fn numbers_stay_as_they_are() {
    let text = r#"[18446744073709551616,-9223372036854775809,123456789012345678901234567890,0.10000000000000000000001,1e+400,-0]"#;
    let (v, _) = parse_prefix(text.as_bytes()).unwrap();
    assert_eq!(v.to_string(), text);
    assert_eq!(parse_prefix(b"[1E9]").unwrap().0.to_string(), "[1e+9]");
    let (o, _) =
        parse_prefix(br#"{"a":4294967296,"b":18446744073709551616,"c":-1,"d":1.0,"e":4294967295}"#)
            .unwrap();
    let o = o.as_object().unwrap();
    for bad in ["a", "b", "c", "d"] {
        assert!(integer_u32(o, bad).is_err(), "{bad}");
    }
    assert_eq!(integer_u32(o, "e"), Ok(u32::MAX));
}

#[test]
fn bytes_that_are_no_text() {
    let area = b"{\"a\":\"\xe4\xffb\xc3\xa4\xe2\x82\"} \0";
    let (v, end) = parse_prefix(area).unwrap();
    assert_eq!(end, area.len() - 1);
    assert_eq!(to_bytes(&v.to_string()), area[..area.len() - 2]);
    for (text, ok) in [
        (r#"["􏽿"]"#, true),
        (r#"["\\udbff\\udf80"]"#, true),
        (r#"["\\􏾀"]"#, false),
        (r#"["􏿿"]"#, false),
        (r#"["􏾀"]"#, false),
    ] {
        assert_eq!(parse_prefix(text.as_bytes()).is_ok(), ok, "{text}");
    }
    // Nobody could tell these from the ones above.
    let private = "{\"a\":\"\u{10ff80}\"}";
    assert!(parse_prefix(private.as_bytes()).is_err_and(|e| e.unsupported));
    let both = [private.as_bytes(), b"\xff"].concat();
    assert!(parse_prefix(&both).is_err_and(|e| e.unsupported));
}

#[test]
fn members() {
    let mut list: Value = serde_json::from_str(r#"["1","2"]"#).unwrap();
    set(Some(&mut list), 3, true).unwrap();
    set(Some(&mut list), 3, true).unwrap();
    set(Some(&mut list), 1, false).unwrap();
    assert_eq!(list.to_string(), r#"["2","3"]"#);
    assert!(has(Some(&list), 2) && !has(Some(&list), 1) && !has(None, 1));
    assert!(set(Some(&mut Value::Null), 1, true).is_none());
}
