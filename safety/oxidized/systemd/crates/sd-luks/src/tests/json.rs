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
