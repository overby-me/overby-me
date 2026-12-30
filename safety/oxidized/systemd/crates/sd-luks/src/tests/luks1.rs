use super::*;

/// With one slot in use, for a key of 32 bytes
pub fn header() -> [u8; HEADER] {
    let mut b = [0; HEADER];
    let mut put = |at: usize, data: &[u8]| b[at..at + data.len()].copy_from_slice(data);
    put(0, MAGIC);
    put(6, &[0, 1]);
    put(8, b"aes");
    put(40, b"xts-plain64");
    put(72, b"sha256");
    put(104, &4096u32.to_be_bytes());
    put(108, &32u32.to_be_bytes());
    put(164, &1000u32.to_be_bytes());
    put(168, b"0d318174-56b0-4d6e-a324-ac1e7e7d235d");
    for i in 0..KEYSLOTS {
        let at = 208 + 48 * i;
        put(at, &(if i == 1 { ENABLED } else { DISABLED }).to_be_bytes());
        put(at + 4, &1000u32.to_be_bytes());
        put(at + 40, &(8 + 256 * i as u32).to_be_bytes());
        put(at + 44, &STRIPES.to_be_bytes());
    }
    b
}

#[test]
fn a_good_one() {
    let h = Header::parse(&header()).unwrap();
    assert_eq!(h.cipher.to_string(), "aes-xts-plain64");
    assert_eq!((h.data_offset, h.key_size), (4096, 32));
    assert_eq!(h.sectors(), 8 + 7 * 256 + 250);
}

#[test]
fn bad_ones() {
    let change = |at: usize, data: &[u8]| {
        let mut b = header();
        b[at..at + data.len()].copy_from_slice(data);
        Header::parse(&b).map(drop)
    };
    assert_eq!(
        change(208, &[0, 0, 0, 0]),
        Ok(()),
        "only this slot cannot be used"
    );
    for (at, data, what) in [
        (0, b"X".as_slice(), "signature"),
        (7, &[2], "version"),
        (72, b"nohash", "hash"),
        (108, &[0, 0, 0, 0], "no key"),
        (108, &[0xff, 0xff, 0xff, 0xff], "a key that is too long"),
        (104, &[0, 0, 0, 8], "data over the slots"),
        (208 + 40, &[0, 0, 0, 1], "a slot over the header"),
        (208 + 40, &[0, 0, 1, 7], "a slot over another one"),
        (
            208 + 40,
            &[0xff, 0xff, 0xff, 0xff],
            "a slot that ends nowhere",
        ),
        (208 + 44, &[0, 0, 0, 1], "stripes"),
    ] {
        assert_eq!(change(at, data), Err(Errno::EINVAL), "{what}");
    }
}
