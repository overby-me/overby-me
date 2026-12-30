use super::*;
use crate::luks2::metadata::keyslot_json;

fn metadata(slots: &[(u64, u64)]) -> Metadata {
    let kdf = Kdf::Pbkdf2 {
        hash: "sha256".into(),
        iterations: 1000,
        salt: vec![1; 32],
    };
    let mut keyslots = serde_json::Map::new();
    let mut names = Vec::new();
    for (i, (offset, size)) in slots.iter().enumerate() {
        let area = Area {
            offset: *offset,
            size: *size,
        };
        names.push(i.to_string());
        keyslots.insert(
            i.to_string(),
            keyslot_json(32, area, "aes-xts-plain64", 32, "sha256", &kdf),
        );
    }
    let json = serde_json::json!({
        "keyslots": keyslots,
        "tokens": {},
        "segments": {"0": {"type": "linear", "offset": "0", "size": "dynamic"}},
        "digests": {"0": {"type": "foo", "keyslots": names, "segments": []}},
        "config": {"json_size": "12288", "keyslots_size": "524288"},
    });
    Metadata::new(json, 16384).unwrap()
}

const SIZE: u64 = 131_072;

#[test]
fn areas() {
    let find = |slots: &[(u64, u64)], key_size| {
        find_area(&metadata(slots), 16384, key_size).map(|a| (a.offset, a.size))
    };
    assert_eq!(find(&[], 32), Some((32768, SIZE)));
    assert_eq!(find(&[(32768, SIZE)], 32), Some((32768 + SIZE, SIZE)));
    // Into a gap, but only if it is large enough
    let gap = [(32768, SIZE), (32768 + 2 * SIZE, SIZE)];
    assert_eq!(find(&gap, 32), Some((32768 + SIZE, SIZE)));
    assert_eq!(find(&gap, 33), None);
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

#[test]
fn digests() {
    let d = Pbkdf2Digest::new(b"key", 1000, Hash::Sha256, "sha256").unwrap();
    assert_eq!(d.is_of(b"key"), Ok(true));
    assert_eq!(d.is_of(b"kex"), Ok(false));
    let mut empty = d.clone();
    empty.digest.clear();
    // With this one every key would be right.
    assert_eq!(empty.is_of(b"key"), Err(Errno::EINVAL));
    let unknown = Digest {
        id: 0,
        keyslots: Vec::new(),
        segments: Vec::new(),
        pbkdf2: None,
    };
    assert_eq!(unknown.verify(b"key"), Err(Errno::ENOTSUP));
}

#[test]
fn costs_that_nobody_would_set() {
    let kdf = |memory_kb, threads| Kdf::Argon2 {
        id: true,
        time: 1,
        memory_kb,
        threads,
        salt: vec![0; 16],
    };
    assert_eq!(derive(&kdf(u32::MAX, 1), b"x", 32), Err(Errno::EINVAL));
    assert_eq!(derive(&kdf(1 << 20, 100), b"x", 32), Err(Errno::EINVAL));
    assert!(derive(&kdf(32, 4), b"x", 32).is_ok());
    assert_eq!(
        derive(&Kdf::Unknown("x".into()), b"x", 32),
        Err(Errno::EINVAL)
    );
}
