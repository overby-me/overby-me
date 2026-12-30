use super::*;

#[test]
fn split_and_merge() {
    for hash in [Hash::Sha1, Hash::Sha256, Hash::Whirlpool] {
        for size in [1, 16, 20, 32, 33, 64, 100] {
            let key: Vec<u8> = (0..size as u8).collect();
            let s = split(hash, &key, 50).unwrap();
            assert_eq!(s.len(), size * 50);
            assert_eq!(merge(hash, &s, size, 50).unwrap()[..], key);
        }
    }
    let s = split(Hash::Sha256, &[7; 32], 4000).unwrap();
    assert_ne!(s, split(Hash::Sha256, &[7; 32], 4000).unwrap());
}

/// All stripes are needed, that is what this is for.
#[test]
fn one_bit_is_missing() {
    let mut s = split(Hash::Sha256, &[7; 32], 10).unwrap();
    for i in [0, 100, 200, 319] {
        s[i] ^= 1;
        assert_ne!(merge(Hash::Sha256, &s, 32, 10).unwrap()[..], [7; 32]);
        s[i] ^= 1;
    }
    assert_eq!(merge(Hash::Sha256, &s, 32, 10).unwrap()[..], [7; 32]);
}

#[test]
fn sizes_that_do_not_fit() {
    assert_eq!(merge(Hash::Sha1, &[0; 10], 3, 3), Err(Errno::EINVAL));
    assert_eq!(merge(Hash::Sha1, &[], 0, 10), Err(Errno::EINVAL));
    assert_eq!(
        merge(Hash::Sha1, &[0; 8], usize::MAX, 2),
        Err(Errno::EINVAL)
    );
    assert_eq!(split(Hash::Sha1, &[], 10), Err(Errno::EINVAL));
    assert_eq!(split(Hash::Sha1, &[0], 0), Err(Errno::EINVAL));
}
