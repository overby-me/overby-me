use super::*;

/// From `integritysetup format`
const GOOD: [u8; SUPERBLOCK] = {
    let mut b = [0; SUPERBLOCK];
    let head = [
        0x69, 0x6e, 0x74, 0x65, 0x67, 0x72, 0x74, 0, 5, 0x0f, 4, 0, 5, 0, 0, 0, 0x88, 0xf8, 1, 0,
        0, 0, 0, 0, 0x18, 0, 0, 0, 0, 0x0f,
    ];
    let mut i = 0;
    while i < head.len() {
        b[i] = head[i];
        i += 1;
    }
    b
};

#[test]
fn superblocks() {
    assert_eq!(
        Superblock::parse(&GOOD, "x"),
        Ok(Superblock {
            tag_size: 4,
            data_sectors: 129_160,
            flags: 0x18,
            sector_size: 512,
        })
    );
    for (at, value) in [(0, 0), (7, 1), (8, 0), (8, 8), (28, 23), (28, 255)] {
        let mut bad = GOOD;
        bad[at] = value;
        assert_eq!(Superblock::parse(&bad, "x"), Err(Errno::EINVAL), "{at}");
    }
}

#[test]
fn sizes() {
    assert_eq!(key_size("aead", None), Ok(0));
    assert_eq!(key_size("hmac(sha256)", None), Ok(32));
    assert_eq!(key_size("hmac(sha256)", Some(16)), Ok(16));
    assert_eq!(key_size("aead", Some(16)), Err(Errno::EINVAL));
    assert_eq!(key_size("md5", None), Err(Errno::EINVAL));
    assert_eq!(hash_tag_size("crc32c"), 4);
    assert_eq!(hash_tag_size("xxhash64"), 8);
    assert_eq!(hash_tag_size("hmac(sha256)"), 32);
    assert_eq!(hash_tag_size("sha1"), 20);
    assert_eq!(hash_tag_size("nosuch"), 0);
    assert_eq!(tag_size(Some("aead"), "aes", "gcm-random"), 28);
    assert_eq!(tag_size(Some("hmac(sha256)"), "aes", "xts-plain64"), 32);
    assert_eq!(tag_size(Some("hmac(sha256)"), "aes", "xts-random"), 48);
    assert_eq!(tag_size(Some("poly1305"), "chacha20", "random"), 28);
    assert_eq!(tag_size(None, "aes", "xts-plain64"), 0);
}
