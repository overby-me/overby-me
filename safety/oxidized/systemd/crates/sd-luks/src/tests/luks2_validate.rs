use super::*;

const HEADER: u64 = 16384;

/// What cryptsetup has written, with less in it
pub fn good() -> Value {
    json(
        r#"{"keyslots":{"0":{"type":"luks2","key_size":64,"af":{"type":"luks1","stripes":4000,"hash":"sha256"},"area":{"type":"raw",
        "offset":"32768","size":"258048","encryption":"aes-xts-plain64","key_size":64},"kdf":{"type":"pbkdf2","hash":"sha256","iterations":1000,
        "salt":"SDB/O5rOp1BlQJVGWDWzNoaDETm7BQ7+QFR307xA4E4="}}},"tokens":{"1":{"type":"foo","keyslots":["0"],"x":[2.5,"a/b",null]}},
        "segments":{"0":{"type":"crypt","offset":"16777216","size":"dynamic","iv_tweak":"0","encryption":"aes-xts-plain64","sector_size":512}},
        "digests":{"0":{"type":"pbkdf2","keyslots":["0"],"segments":["0"],"hash":"sha256","iterations":1000,"salt":"AAAA","digest":"AAAA"}},
        "config":{"json_size":"12288","keyslots_size":"16744448","unknown":{}}}"#,
    )
}

pub fn json(s: &str) -> Value {
    serde_json::from_str(s).unwrap()
}

/// As it is read from a header
pub fn parse(v: &Value) -> Checked<Metadata> {
    let mut area = v.to_string().into_bytes();
    let end = area.len() as u64;
    area.resize(HEADER as usize - BINARY, 0);
    let (m, found) = Metadata::parse(&area, HEADER)?;
    assert_eq!(found, end);
    Ok(m)
}

/// What the tests of cryptsetup and the comparison with it do with many more changes, in a virtual machine
#[test]
fn what_is_refused() {
    let with = |path: &str, value: &str| {
        let mut v = good();
        *v.pointer_mut(path).unwrap() = json(value);
        parse(&v)
    };
    for (path, value) in [
        ("/keyslots", "[]"),
        ("/keyslots", r#"{"x":{}}"#),
        ("/keyslots", r#"{"00":{}}"#),
        ("/keyslots/0/type", "1"),
        ("/keyslots/0/type", r#""""#),
        ("/keyslots/0/key_size", "4294967296"),
        ("/keyslots/0/key_size", "-1"),
        ("/keyslots/0/key_size", "65"),
        ("/keyslots/0/area/offset", "32768"),
        ("/keyslots/0/area/offset", r#""0""#),
        ("/keyslots/0/area/offset", r#""18446744073709551615""#),
        ("/keyslots/0/area/size", r#""1""#),
        ("/keyslots/0/area/size", r#""16744449""#),
        ("/keyslots/0/af/stripes", "1"),
        ("/keyslots/0/af/type", r#""luks3""#),
        ("/tokens/1/keyslots", r#"["7"]"#),
        ("/tokens/1/keyslots", "[0]"),
        ("/digests/0/keyslots", "[]"),
        ("/digests/0/segments", r#"["1"]"#),
        ("/digests/0/segments", "[]"),
        ("/segments/0/offset", r#""4096""#),
        ("/segments/0/offset", r#""16777217""#),
        ("/segments/0/size", r#""100""#),
        ("/segments/0/size", r#""0""#),
        ("/segments/0/sector_size", "1000"),
        ("/segments/0/sector_size", "0"),
        ("/segments/0/encryption", r#""""#),
        ("/config/json_size", r#""12287""#),
        ("/config/json_size", r#""28672""#),
        ("/config/keyslots_size", r#""18446744073709547520""#),
        ("/config/keyslots_size", r#""16744449""#),
    ] {
        assert!(with(path, value).is_err(), "{path} {value}");
    }
    for v in ["1", "[]", "{}", r#"{"config":{}}"#] {
        assert!(parse(&json(v)).is_err());
    }
    parse(&good()).unwrap();
}

/// Volumes that are being reencrypted, and those with more than one segment
#[test]
fn several_segments() {
    let segment = |offset: u64, size: &str, flags: &str| {
        json(&format!(
            r#"{{"type":"linear","offset":"{offset}","size":"{size}","flags":[{flags}]}}"#
        ))
    };
    let with = |segments: &[Value]| {
        let mut v = good();
        v["digests"]["0"]["segments"] = json("[]");
        let all = segments
            .iter()
            .enumerate()
            .map(|(i, s)| (i.to_string(), s.clone()));
        v["segments"] = Value::Object(all.collect());
        parse(&v).map(drop)
    };
    let (data, half) = (16 << 20, 1 << 20);
    let first = segment(data, "1048576", "");
    let last = segment(data + half, "dynamic", "");
    let backup = segment(data, "dynamic", r#""backup-final""#);
    with(&[first.clone(), last.clone()]).unwrap();
    with(&[first.clone(), last.clone(), backup.clone()]).unwrap();
    for (segments, what) in [
        (vec![], "none"),
        (vec![backup.clone()], "only a backup"),
        (vec![backup, first.clone()], "a backup before the others"),
        (
            vec![last.clone(), first.clone()],
            "one that is as large as the device, before another one",
        ),
        (vec![first.clone(), first.clone()], "the same twice"),
        (
            vec![segment(data, "1049088", ""), last],
            "one that reaches into the next one",
        ),
        (
            vec![segment(data, "18446744073709551104", ""), first],
            "one that ends nowhere",
        ),
    ] {
        assert!(with(&segments).is_err(), "{what}");
    }
}

/// Older versions left the parameters of another key derivation behind.
#[test]
fn a_known_mistake() {
    let mut v = good();
    v["keyslots"]["0"]["kdf"]["memory"] = json("1048576");
    let m = parse(&v).unwrap();
    assert_eq!(m.text(), good().to_string());
}

#[test]
fn a_reencryption() {
    let slot = r#"{"type":"reencrypt","key_size":1,"mode":"encrypt","direction":"backward","area":{"type":"datashift","offset":"290816",
        "size":"4096","shift_size":"33554432"}}"#;
    let mut v = good();
    v["keyslots"]["1"] = json(slot);
    assert!(parse(&v).is_err(), "no requirement");
    v["config"]["requirements"] = json(r#"{"mandatory":["online-reencrypt-v2"]}"#);
    assert!(parse(&v).is_err(), "no backup segments");
    v["segments"]["1"] =
        json(r#"{"type":"linear","offset":"0","size":"dynamic","flags":["backup-previous"]}"#);
    let mut new = v["segments"]["0"].clone();
    new["flags"] = json(r#"["backup-final"]"#);
    v["segments"]["2"] = new;
    v["digests"]["0"]["segments"] = json(r#"["0","2"]"#);
    parse(&v).unwrap();
    v["config"]["requirements"] =
        json(r#"{"mandatory":["online-reencrypt-v2","online-reencrypt"]}"#);
    assert!(parse(&v).is_err(), "two requirements");
    // One that is not known yet needs its slot, but nothing is said about segments.
    v["config"]["requirements"] = json(r#"{"mandatory":["online-reencrypt-v9"]}"#);
    parse(&v).unwrap();
    for (path, value) in [
        ("/keyslots/1/mode", r#""foo""#),
        ("/keyslots/1/direction", r#""up""#),
        ("/keyslots/1/key_size", "2"),
        ("/keyslots/1/area/shift_size", r#""100""#),
    ] {
        let mut v = v.clone();
        *v.pointer_mut(path).unwrap() = json(value);
        assert!(parse(&v).is_err(), "{path}");
    }
}
