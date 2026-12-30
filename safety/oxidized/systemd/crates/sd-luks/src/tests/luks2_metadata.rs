use super::*;

const HEADER: u64 = 16384;

/// What cryptsetup has written, with less in it
fn good() -> Value {
    json(
        r#"{"keyslots":{"0":{"type":"luks2","key_size":64,"af":{"type":"luks1","stripes":4000,"hash":"sha256"},"area":{"type":"raw",
        "offset":"32768","size":"258048","encryption":"aes-xts-plain64","key_size":64},"kdf":{"type":"pbkdf2","hash":"sha256","iterations":1000,
        "salt":"SDB/O5rOp1BlQJVGWDWzNoaDETm7BQ7+QFR307xA4E4="}}},"tokens":{"1":{"type":"foo","keyslots":["0"],"x":[2.5,"a/b",null]}},
        "segments":{"0":{"type":"crypt","offset":"16777216","size":"dynamic","iv_tweak":"0","encryption":"aes-xts-plain64","sector_size":512}},
        "digests":{"0":{"type":"pbkdf2","keyslots":["0"],"segments":["0"],"hash":"sha256","iterations":1000,"salt":"AAAA","digest":"AAAA"}},
        "config":{"json_size":"12288","keyslots_size":"16744448","unknown":{}}}"#,
    )
}

fn json(s: &str) -> Value {
    serde_json::from_str(s).unwrap()
}

fn is_valid(v: Value) -> bool {
    Metadata::new(v, HEADER).is_ok()
}

#[test]
fn nothing_is_lost() {
    let v = good();
    let m = Metadata::new(v.clone(), HEADER).unwrap();
    assert_eq!(m.text(), v.to_string());
    assert_eq!(m.keyslot(0).unwrap().key_size, 64);
    assert_eq!(m.token(1).unwrap().kind, "foo");
    assert!(m.keyslot_is_bound(0) && !m.keyslot_is_bound(1));
    assert_eq!(m.segment(0).unwrap().size, None);
}

/// What the comparison with libcryptsetup does with many more changes, in a virtual machine
#[test]
fn what_is_refused() {
    let with = |path: &str, value: &str| {
        let mut v = good();
        *v.pointer_mut(path).unwrap() = json(value);
        v
    };
    for (path, value) in [
        ("/keyslots", "[]"),
        ("/keyslots/0/type", "1"),
        ("/keyslots/0/key_size", "0"),
        ("/keyslots/0/key_size", "4294967296"),
        ("/keyslots/0/area/offset", "32768"),
        ("/keyslots/0/area/offset", r#""0""#),
        ("/keyslots/0/area/offset", r#""18446744073709551615""#),
        ("/keyslots/0/area/size", r#""1""#),
        ("/keyslots/0/area/size", r#""16744449""#),
        ("/keyslots/0/af/stripes", "1"),
        ("/keyslots/0/kdf/salt", r#""!""#),
        ("/tokens/1/keyslots", r#"["7"]"#),
        ("/digests/0/keyslots", "[]"),
        ("/digests/0/segments", r#"["1"]"#),
        ("/segments/0/offset", r#""4096""#),
        ("/segments/0/size", r#""100""#),
        ("/segments/0/sector_size", "8192"),
        ("/segments/0/encryption", r#""aes-xts-plain64 0""#),
        ("/config/json_size", r#""12287""#),
        ("/config/keyslots_size", r#""18446744073709547520""#),
    ] {
        assert!(!is_valid(with(path, value)), "{path} {value}");
    }
    for v in ["1", "[]", "{}", r#"{"config":{}}"#] {
        assert!(!is_valid(json(v)));
    }
    assert!(is_valid(good()));
}

#[test]
fn changes() {
    let mut m = Metadata::new(good(), HEADER).unwrap();
    let before = m.clone();
    // One that is not valid changes nothing.
    let r = m.change(HEADER, |o| o.remove("digests").map(drop));
    assert_eq!((r, &m), (Err(Errno::EINVAL), &before));
    let r = m.change(HEADER, |_| None);
    assert_eq!((r, &m), (Err(Errno::EINVAL), &before));
    m.change(HEADER, |o| {
        o.get_mut("tokens")?.as_object_mut()?.remove("1").map(drop)
    })
    .unwrap();
    assert!(m.tokens.is_empty());
}

#[test]
fn members() {
    let mut list = json(r#"["1","2"]"#);
    set_member(&mut list, 3, true).unwrap();
    set_member(&mut list, 3, true).unwrap();
    set_member(&mut list, 1, false).unwrap();
    assert_eq!(list.to_string(), r#"["2","3"]"#);
    assert!(set_member(&mut Value::Null, 1, true).is_none());
}

#[test]
fn numbers_in_strings() {
    assert_eq!(parse_u64("18446744073709551615"), Some(u64::MAX));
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
        assert_eq!(parse_u64(bad), None, "{bad:?}");
    }
    assert_eq!(number("7", 8), Ok(7));
    for bad in ["8", "07", "", "x"] {
        assert!(number(bad, 8).is_err());
    }
}
