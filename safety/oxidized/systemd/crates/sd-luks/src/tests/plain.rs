use super::*;

fn plain(hash: Option<&str>, key_size: usize) -> Plain {
    Plain {
        cipher: CipherSpec::new("aes", "xts-plain64"),
        hash: hash.map(str::to_owned),
        key_size,
        offset: 0,
        skip: 0,
        sector_size: 512,
    }
}

fn key(hash: Option<&str>, key_size: usize, passphrase: &[u8]) -> Result<Vec<u8>> {
    plain(hash, key_size).derive(passphrase).map(|k| k.to_vec())
}

/// The other end of these is the comparison with libcryptsetup, which has all hashes and many sizes.
#[test]
fn keys() {
    let sha1 = |parts: &[&[u8]]| Hash::Sha1.digest(parts);
    assert_eq!(
        key(Some("sha1"), 16, b"pass"),
        Ok(sha1(&[b"pass"])[..16].to_vec())
    );
    // Longer than the hash
    let long = [
        sha1(&[b"pass"]),
        sha1(&[b"A", b"pass"]),
        sha1(&[b"AA", b"pass"]),
    ]
    .concat();
    assert_eq!(key(Some("sha1"), 60, b"pass"), Ok(long.clone()));
    assert_eq!(key(Some("sha1"), 45, b"pass"), Ok(long[..45].to_vec()));
    let padded = [&long[..25], &[0; 7]].concat();
    assert_eq!(key(Some("sha1:25"), 32, b"pass"), Ok(padded));
    assert_eq!(key(Some("plain:2"), 4, b"pass"), Ok(b"pa\0\0".to_vec()));
    assert_eq!(key(Some("plain"), 4, b"pass"), Ok(b"pass".to_vec()));
    assert_eq!(key(None, 6, b"pass"), Ok(b"pass\0\0".to_vec()));
    assert_eq!(key(None, 2, b"pass"), Ok(b"pa".to_vec()));
}

#[test]
fn no_keys() {
    for hash in ["plain", "sha1:33", "sha1:", "sha1:x", "nohash", "plain:5"] {
        assert_eq!(key(Some(hash), 32, b"pass"), Err(Errno::EINVAL), "{hash}");
    }
    assert_eq!(key(None, 0, b"pass"), Err(Errno::EINVAL));
}
