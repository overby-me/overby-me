//! From `src/test/test-recovery-key.c`.

use super::*;

#[test]
fn test_make_recovery_key() {
    let mut keys = Vec::new();
    for _ in 0..11 {
        let key = make_recovery_key().unwrap();
        assert_eq!(key.len(), RECOVERY_KEY_MODHEX_FORMATTED_LENGTH);
        for (i, c) in key.bytes().enumerate() {
            assert!(
                if i % 9 == 8 {
                    c == b'-'
                } else {
                    MODHEX_ALPHABET.contains(&c)
                },
                "{key}"
            );
        }
        assert_eq!(normalize_recovery_key(&key).as_ref(), Ok(&key));
        assert!(!keys.contains(&key));
        keys.push(key);
    }
}

#[test]
fn test_decode_modhex_char() {
    for (i, c) in "cbdefghijklnrtuv".bytes().enumerate() {
        assert_eq!(decode_modhex_char(c), Some(i as u8));
        assert_eq!(decode_modhex_char(c.to_ascii_uppercase()), Some(i as u8));
    }
    for c in *b"aAx./\0" {
        assert_eq!(decode_modhex_char(c), None);
    }
}

#[test]
fn test_normalize_recovery_key() {
    for (key, expected) in [
        (
            "cdefghijcdefghijcdefghijcdefghijcdefghijcdefghijcdefghijcdefghij",
            "cdefghij-cdefghij-cdefghij-cdefghij-cdefghij-cdefghij-cdefghij-cdefghij",
        ),
        (
            "cdefVhij-cDefghij-cdefkhij-cdufghij-cdefgdij-cidefIhj-cdefNijR-cdVfguij",
            "cdefvhij-cdefghij-cdefkhij-cdufghij-cdefgdij-cidefihj-cdefnijr-cdvfguij",
        ),
        (
            "BFGHICEHHIUVLKJIHFHEDlntruvcdefjiTUVKLNIJVTUTKJIHDFBCBGHIJHHFDBC",
            "bfghiceh-hiuvlkji-hfhedlnt-ruvcdefj-ituvklni-jvtutkji-hdfbcbgh-ijhhfdbc",
        ),
    ] {
        assert_eq!(normalize_recovery_key(key).as_deref(), Ok(expected));
    }
    for key in [
        "1234-5678-90AB-CDEF-1234-5678-90AB-CDEF",
        "cdefghij-cdefghij-cdefghij-cdefghij-cdefghij-cdefghij-cdefghijcdefghij",
        "cdefghij-cdefghij-cdefghij-cdefghij-cdefghij-cdefghij-cdefghijccdefghij",
        "",
        "cde123hi-cdefgzij-cdefghij-cdefghij-cdefghij-cdefghij-cdefghijcdefghij",
        "cde123hi-cdefgzij-cdefghij-cdefghij-cdefghij-cdefghij-cdefghij-cdefghij",
    ] {
        assert_eq!(normalize_recovery_key(key), Err(Errno::EINVAL), "{key}");
    }
}
