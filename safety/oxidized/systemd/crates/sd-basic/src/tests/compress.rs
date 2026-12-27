use super::*;
use Compression::{Bzip2, Gzip, Lz4, Xz, Zstd};

#[test]
fn names() {
    for c in Compression::ALL.iter().copied() {
        assert_eq!(compression_from_string_harder(c.as_str()), Some(c));
        assert_eq!(
            compression_from_string_harder(compression_uppercase_to_string(c)),
            Some(c)
        );
        assert_eq!(
            compression_from_filename(&format!("a.b{}", compression_extension_to_string(c))),
            c
        );
    }
    assert_eq!(compression_from_string_harder("Zstd"), None);
    assert_eq!(compression_from_filename("zst"), Compression::None);
}

#[test]
fn magic() {
    for (data, c) in [
        (&b"\x1f\x8b\x08"[..], Some(Gzip)),
        (b"\xfd7zXZ\0\0", Some(Xz)),
        (b"\x28\xb5\x2f\xfd\x20", Some(Zstd)),
        (b"\x04\x22\x4d\x18\x64", Some(Lz4)),
        (b"BZh9", Some(Bzip2)),
        (b"garbage", None),
        (b"", None),
    ] {
        assert_eq!(compression_detect_from_magic(data), c);
    }
}
