use super::*;
use crate::pbkdf::Pbkdf;
use sd_crypt::params::{CRYPT_PBKDF_NO_BENCHMARK, PbkdfType};

fn metadata(slots: &[(u64, u64)]) -> Metadata {
    let mut m = Metadata::new(16384, 524_288);
    for ((offset, size), i) in slots.iter().zip(0..) {
        let area = json!({"offset": offset.to_string(), "size": size.to_string()});
        m.insert("keyslots", i, json!({"area": area})).unwrap();
    }
    m
}

const SIZE: u64 = 131_072;

#[test]
fn areas() {
    let find = |slots: &[(u64, u64)], key_size| {
        find_area(&metadata(slots), key_size).map(|a| (a.offset, a.size))
    };
    assert_eq!(find(&[], 32), Some((32768, SIZE)));
    assert_eq!(find(&[(32768, SIZE)], 32), Some((32768 + SIZE, SIZE)));
    // Into a gap, but only if it is large enough
    let gap = [(32768, SIZE), (32768 + 2 * SIZE, SIZE)];
    assert_eq!(find(&gap, 32), Some((32768 + SIZE, SIZE)));
    assert_eq!(
        find(&gap, 33),
        Some((32768 + 3 * SIZE, 135_168)).filter(|(o, s)| o + s <= 32768 + 524_288)
    );
    let first = [(32768 + SIZE, SIZE)];
    assert_eq!(find(&first, 32), Some((32768, SIZE)));
    assert_eq!(find(&first, 64), Some((32768 + 2 * SIZE, 258_048)));
    // The last one ends where the area does.
    assert_eq!(
        find(&[(32768, 3 * SIZE)], 32),
        Some((32768 + 3 * SIZE, SIZE))
    );
    assert_eq!(find(&[(32768, 3 * SIZE + 4096)], 32), None);
}

fn pbkdf() -> Pbkdf {
    let p = PbkdfType {
        iterations: 1000,
        flags: CRYPT_PBKDF_NO_BENCHMARK,
        ..Pbkdf::defaults(PbkdfKind::Pbkdf2)
    };
    Pbkdf::new(&p, false).unwrap()
}

#[test]
fn digests() {
    let mut m = metadata(&[]);
    for id in 0..8 {
        assert_eq!(create_digest(&mut m, b"key", &pbkdf()), Ok(id));
        assert_eq!(verify_digest(&m, id, b"key"), Ok(()));
        assert_eq!(verify_digest(&m, id, b"kex"), Err(Errno::EPERM));
    }
    assert_eq!(create_digest(&mut m, b"key", &pbkdf()), Err(Errno::EINVAL));
    assert_eq!(verify_digest(&m, 8, b"key"), Err(Errno::EINVAL));

    let with = |name: &str, value: Value| {
        let mut m = m.clone();
        let mut d = m.get("digests", 0).unwrap().clone();
        d.insert(name.to_owned(), value);
        m.insert("digests", 0, Value::Object(d)).unwrap();
        verify_digest(&m, 0, b"key")
    };
    // With an empty digest every key would be right.
    for (name, value) in [
        ("digest", ""),
        ("digest", "AAAA"),
        ("salt", "AAAA"),
        ("hash", "nohash"),
        ("type", "other"),
    ] {
        assert_eq!(with(name, value.into()), Err(Errno::EINVAL), "{name}");
    }
    assert_eq!(with("iterations", 0.into()), Err(Errno::EINVAL));
}

/// PBKDF2 hashes a long key first, so that the key and its hash have the same digest.
#[test]
fn a_key_of_another_size() {
    let mut m = metadata(&[]);
    let long = [7; 65];
    let digest = create_digest(&mut m, &long, &pbkdf()).unwrap();
    let short = Hash::Sha256.digest(&[&long]);
    assert_eq!(verify_digest(&m, digest, &short), Ok(()));
    m.insert("keyslots", 0, json!({"key_size": 65})).unwrap();
    m.assign(digest, "keyslots", 0, true).unwrap();
    assert_eq!(verify_digest(&m, digest, &short), Err(Errno::EPERM));
    assert_eq!(verify_digest(&m, digest, &long), Ok(()));
}

#[test]
fn costs_that_nobody_would_set() {
    let derive = |kind: &str, memory: u32, threads: u32| {
        let salt = base64mem(&[0; 32]);
        let kdf = json!({"type": kind, "time": 1, "memory": memory, "cpus": threads, "salt": salt});
        super::derive(kdf.as_object().unwrap(), b"x", 32, false).map(drop)
    };
    assert_eq!(derive("argon2id", u32::MAX, 1), Err(Errno::ENOMEM));
    assert_eq!(derive("argon2id", 1 << 20, 1000), Err(Errno::ENOMEM));
    assert_eq!(derive("argon2id", 1, 1), Err(Errno::EINVAL));
    assert_eq!(derive("argon2id", 32, 4), Ok(()));
    assert_eq!(derive("scrypt", 32, 4), Err(Errno::EINVAL));
}
