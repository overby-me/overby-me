//! Bob Jenkins' lookup3, <http://burtleburtle.net/bob/c/lookup3.c>, public domain. Files without
//! keyed hashes use it.

fn mix(a: &mut u32, b: &mut u32, c: &mut u32) {
    *a = a.wrapping_sub(*c) ^ c.rotate_left(4);
    *c = c.wrapping_add(*b);
    *b = b.wrapping_sub(*a) ^ a.rotate_left(6);
    *a = a.wrapping_add(*c);
    *c = c.wrapping_sub(*b) ^ b.rotate_left(8);
    *b = b.wrapping_add(*a);
    *a = a.wrapping_sub(*c) ^ c.rotate_left(16);
    *c = c.wrapping_add(*b);
    *b = b.wrapping_sub(*a) ^ a.rotate_left(19);
    *a = a.wrapping_add(*c);
    *c = c.wrapping_sub(*b) ^ b.rotate_left(4);
    *b = b.wrapping_add(*a);
}

fn final_mix(a: &mut u32, b: &mut u32, c: &mut u32) {
    *c = (*c ^ *b).wrapping_sub(b.rotate_left(14));
    *a = (*a ^ *c).wrapping_sub(c.rotate_left(11));
    *b = (*b ^ *a).wrapping_sub(a.rotate_left(25));
    *c = (*c ^ *b).wrapping_sub(b.rotate_left(16));
    *a = (*a ^ *c).wrapping_sub(c.rotate_left(4));
    *b = (*b ^ *a).wrapping_sub(a.rotate_left(14));
    *c = (*c ^ *b).wrapping_sub(b.rotate_left(24));
}

/// Two hashes of `key`, from two initial values.
pub fn jenkins_hashlittle2(key: &[u8], pc: u32, pb: u32) -> (u32, u32) {
    let mut a = 0xdead_beef_u32
        .wrapping_add(key.len() as u32)
        .wrapping_add(pc);
    let mut b = a;
    let mut c = a.wrapping_add(pb);
    let word = |s: &[u8]| {
        let mut w = [0; 4];
        w[..s.len()].copy_from_slice(s);
        u32::from_le_bytes(w)
    };

    let mut k = key;
    while k.len() > 12 {
        a = a.wrapping_add(word(&k[0..4]));
        b = b.wrapping_add(word(&k[4..8]));
        c = c.wrapping_add(word(&k[8..12]));
        mix(&mut a, &mut b, &mut c);
        k = &k[12..];
    }
    if k.is_empty() {
        return (c, b);
    }
    a = a.wrapping_add(word(&k[..k.len().min(4)]));
    b = b.wrapping_add(word(&k[k.len().min(4)..k.len().min(8)]));
    c = c.wrapping_add(word(&k[k.len().min(8)..]));
    final_mix(&mut a, &mut b, &mut c);
    (c, b)
}

pub fn jenkins_hash64(data: &[u8]) -> u64 {
    let (a, b) = jenkins_hashlittle2(data, 0, 0);
    u64::from(a) << 32 | u64::from(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// driver5() of the original.
    #[test]
    fn vectors() {
        assert_eq!(jenkins_hashlittle2(b"", 0, 0), (0xdeadbeef, 0xdeadbeef));
        assert_eq!(
            jenkins_hashlittle2(b"", 0, 0xdeadbeef),
            (0xbd5b7dde, 0xdeadbeef)
        );
        assert_eq!(
            jenkins_hashlittle2(b"", 0xdeadbeef, 0xdeadbeef),
            (0x9c093ccd, 0xbd5b7dde)
        );
        assert_eq!(
            jenkins_hashlittle2(b"Four score and seven years ago", 0, 0),
            (0x17770551, 0xce7226e6)
        );
        assert_eq!(
            jenkins_hashlittle2(b"Four score and seven years ago", 0, 1),
            (0xe3607cae, 0xbd371de4)
        );
        assert_eq!(
            jenkins_hashlittle2(b"Four score and seven years ago", 1, 0),
            (0xcd628161, 0x6cbea4b3)
        );
    }
}
