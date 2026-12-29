//! `src/boot/test-bcd.c`

use super::*;

pub fn load_bcd(name: &str) -> Vec<u8> {
    let path = format!(
        "{}/src/tests/test-bcd/{name}.bcd.zst",
        env!("CARGO_MANIFEST_DIR")
    );
    let compressed = std::fs::read(path).unwrap();
    sd_journal::compress::decompress_blob(
        sd_journal::compress::Compression::Zstd,
        &compressed,
        usize::MAX,
    )
    .unwrap()
}

#[test]
fn test_get_bcd_title() {
    let title = |name| get_bcd_title(&load_bcd(name)).map(|t| t.to_string());
    assert_eq!(title("win10").as_deref(), Some("Windows 10"));
    for bad in [
        "description-bad-type",
        "description-missing",
        "description-too-small",
        "displayorder-bad-name",
        "displayorder-bad-size",
        "displayorder-bad-type",
        "empty",
    ] {
        assert_eq!(title(bad), None, "{bad}");
    }
    assert_eq!(title("description-empty"), None);
}

#[test]
fn base_block() {
    let bcd = load_bcd("win10");
    assert!(get_bcd_title(&bcd).is_some(), "the good one");
    assert_eq!(get_bcd_title(&bcd[..BASE_BLOCK_SIZE - 1]), None);
    // The signature, the minor and the major version, the type, and one of the sequence numbers
    for (at, value) in [(0, 0), (24, 2), (20, 4), (28, 1), (4, u32_at(&bcd, 4) + 1)] {
        let mut bad = bcd.clone();
        bad[at..at + 4].copy_from_slice(&value.to_le_bytes());
        assert_eq!(get_bcd_title(&bad), None, "{at}");
    }
}

#[test]
fn offset_bounds() {
    let hive = [0; KEY_SIZE];
    assert!(cell(&hive, 0, KEY_SIZE, |_| 0).is_some(), "just enough");
    assert_eq!(cell(&hive, 0, KEY_SIZE + 1, |_| 0), None);
    assert_eq!(cell(&hive, KEY_SIZE as u32 + 1, 0, |_| 0), None);
    assert_eq!(cell(&hive, 0, KEY_SIZE, |_| 1), None);
    assert_eq!(cell(&hive, 0, 1, |_| usize::MAX), None);
    assert_eq!(cell(&hive, u32::MAX, 2, |_| 0), None);
}

/// A hive that was changed to have bad offsets and sizes at many places.
#[test]
fn bad_bcd() {
    let bcd = load_bcd("corrupt");
    let (base, hive) = bcd.split_at(HIVE_CELL_OFFSET);
    let offset = u32_at(base, 36);
    let find = |path: &[&[u8]]| get_key(hive, offset, path);

    let root = find(&[b""]).unwrap();
    assert_eq!(get_key(&hive[..KEY_SIZE - 1], offset, &[b""]), None);

    for bad in ["BadOffset", "BadSig", "BadKeyNameLen"] {
        assert_eq!(find(&[b"", bad.as_bytes()]), None, "{bad}");
    }
    for bad in ["SubkeyBadOffset", "SubkeyBadSig", "SubkeyBadNEntries"] {
        assert_eq!(find(&[b"", bad.as_bytes(), b"Dummy"]), None, "{bad}");
    }

    let value = |key: &[u8], name: &str| get_key_value(hive, key, name.as_bytes()).is_some();
    assert!(!value(root, "Dummy"), "a value of the root");
    for bad in ["KeyValuesBadOffset", "KeyValuesBadNKeyValues"] {
        let key = find(&[b"", bad.as_bytes()]).unwrap();
        assert!(!value(key, "Dummy"), "{bad}");
    }
    let kv = find(&[b"", b"KeyValues"]).unwrap();
    for bad in [
        "BadOffset",
        "BadSig",
        "BadNameLen",
        "InlineData",
        "BadDataOffset",
        "BadDataSize",
    ] {
        assert!(!value(kv, bad), "{bad}");
    }
}

/// Whatever is in the file, it ends. Every byte of what is used is changed, and the file cut at every place.
#[test]
fn any_bytes() {
    let good = load_bcd("win10");
    let end = good.iter().rposition(|b| *b != 0).unwrap() + 1;
    for i in 0..end {
        let _ = get_bcd_title(&good[..i]);
        if good[i] == 0 && i % 7 != 0 {
            continue;
        }
        for x in [0x01, 0x80, 0xff] {
            let mut bad = good[..end].to_vec();
            bad[i] ^= x;
            let _ = get_bcd_title(&bad);
        }
    }
}
