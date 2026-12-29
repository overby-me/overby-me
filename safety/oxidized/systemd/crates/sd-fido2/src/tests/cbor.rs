use super::*;

fn parse(hex: &str) -> Option<Item<'static>> {
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect::<Vec<_>>();
    let bytes: &'static [u8] = bytes.leak();
    Item::parse(bytes)
        .filter(|(_, rest)| rest.is_empty())
        .map(|(i, _)| i)
}

fn encode(v: &Value) -> String {
    let mut out = Vec::new();
    v.encode(&mut out);
    out.iter().map(|b| format!("{b:02x}")).collect()
}

/// RFC 8949, appendix A, without what CTAP does not have
#[test]
fn examples() {
    for (n, hex) in [
        (0, "00"),
        (23, "17"),
        (24, "1818"),
        (100, "1864"),
        (1000, "1903e8"),
        (1_000_000, "1a000f4240"),
        (1_000_000_000_000, "1b000000e8d4a51000"),
        (-1, "20"),
        (-10, "29"),
        (-100, "3863"),
        (-1000, "3903e7"),
        (i64::MIN, "3b7fffffffffffffff"),
    ] {
        assert_eq!(encode(&Value::Int(n)), hex);
        let i = parse(hex).unwrap();
        let read = i
            .unsigned()
            .map(|n| n as i64)
            .or(i.negative().map(|n| -1 - n as i64));
        assert_eq!(read, Some(n));
    }
    assert_eq!(
        parse("1bffffffffffffffff").unwrap().unsigned(),
        Some(u64::MAX)
    );
    for (v, hex) in [
        (Value::Bool(false), "f4"),
        (Value::Bool(true), "f5"),
        (Value::Bytes(vec![1, 2, 3, 4]), "4401020304"),
        (Value::Text("IETF".into()), "6449455446"),
        (Value::Text("\u{6c34}".into()), "63e6b0b4"),
        (Value::Array(vec![]), "80"),
        (
            Value::Array(vec![1.into(), Value::Array(vec![2.into(), 3.into()])]),
            "8201820203",
        ),
        (Value::Map(vec![]), "a0"),
        (
            Value::Map(vec![(1.into(), 2.into()), (3.into(), 4.into())]),
            "a201020304",
        ),
        (
            Value::map([
                ("a", Some(1.into())),
                ("b", Some(Value::Array(vec![2.into(), 3.into()]))),
            ]),
            "a26161016162820203",
        ),
    ] {
        assert_eq!(encode(&v), hex);
        assert_eq!(crate::tests::decode(parse(hex).unwrap()), v);
    }
    // These are well-formed, but nothing that we ask for.
    for hex in [
        "f6",
        "f7",
        "f93c00",
        "fa47c35000",
        "fb3ff199999999999a",
        "c11a514b67b0",
        "5f42010243030405ff",
        "7f657374726561646d696e67ff",
        "9fff",
        "bf61610161629f0203ffff",
    ] {
        let i = parse(hex).unwrap();
        assert!(
            i.unsigned().or(i.negative()).is_none()
                && i.bytes().or(i.text()).is_none()
                && i.bool().is_none()
        );
        assert!(i.array().is_none() && i.map().is_none());
    }
}

/// RFC 8949, appendix F
#[test]
fn not_well_formed() {
    let bad = "18 19 1a 1b 1901 1a0102 1b01020304050607 38 58 78 98 9a01ff00 b8 d8 f8 f900 fa0000 fb000000 41 61 5affffffff00 \
         5bffffffffffffffff010203 7affffffff00 7b7fffffffffffffff010203 81 818181818181818181 8200 a1 a20102 a100 a2000000 c0 \
         5f4100 7f6100 9f 9f0102 bf bf01020102 819f 9f8000 9f9f9f9f9fffffffff 9f819f819f9fffffff 1c 1d 1e 3c 3d 3e 5c 5d 5e 7c 7d 7e \
         9c 9d 9e bc bd be dc dd de fc fd fe f800 f801 f818 f81f 5f00ff 5f21ff 5f6100ff 5f80ff 5fa0ff 5fc000ff 5fe0ff 7f4100ff \
         5f5f4100ffff 7f7f6100ffff ff 81ff 8200ff a1ff a1ff00 a100ff a20000ff 9f81ff 9f829f819f9fffffffff bf00ff bf000000ff 1f 3f df";
    for hex in bad.split_whitespace() {
        assert!(parse(hex).is_none(), "{hex}");
    }
    // As deep as libcbor goes, and one deeper
    let nested = |n| [vec![0x81; n], vec![0]].concat();
    assert!(Item::parse(&nested(DEPTH_MAX)).is_some());
    assert!(Item::parse(&nested(DEPTH_MAX + 1)).is_none());
}

/// CTAP 2.1, 8: message encoding
#[test]
fn order_of_keys() {
    for (hex, valid) in [
        ("a201000200", true),
        ("a202000100", false),
        ("a201000100", false),
        ("a217001818 00", true),
        ("a2010020 00", true),
        ("a2200001 00", false),
        ("a220006161 00", true),
        ("a2616100616200", true),
        ("a2616200616100", false),
        ("a261620062616100", true),
        ("a262616100616200", false),
        ("a2616100616100", false),
        // A number that is written longer than it has to be
        ("a219000200 0300", false),
        ("a2180200 0300", true),
        ("a203001804 00", true),
        // Other types are no keys, but nobody looks if there is only one.
        ("a24100 004101 00", false),
        ("a1410000", true),
    ] {
        let hex = hex.replace(' ', "");
        assert_eq!(parse(&hex).unwrap().map().is_some(), valid, "{hex}");
    }
}

#[test]
fn text_ends_at_a_nul() {
    assert_eq!(
        parse("646100626 3".replace(' ', "").as_str())
            .unwrap()
            .text(),
        Some(&b"a"[..])
    );
    assert_eq!(parse("6100").unwrap().text(), Some(&b""[..]));
    assert_eq!(parse("60").unwrap().text(), Some(&b""[..]));
}
