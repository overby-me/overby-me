//! test-dnssec-crypto.c. Its two generators of vectors test nothing. Here keys are made and used by the tests at the end, as far as
//! sd-shared can make them.

use sd_basic::hexdecoct::unbase64mem;
use sd_shared::crypto_util::{
    NID_SECP384R1, NID_X9_62_PRIME256V1, Pkey, digest_and_sign, ecc_pkey_new,
    ecc_pkey_to_curve_x_y, openssl_pubkey_to_pem,
};

use super::*;

/// Whether there is no libcrypto, which is said then.
pub fn skip() -> bool {
    let missing = dlopen_libcrypto().is_err();
    if missing {
        eprintln!("skipped: no libcrypto");
    }
    missing
}

const RSA_SIGNATURE: &str = "\
    pmxg7ImQdLqaa3u+1Ub7XKGAFUyYHq4TQfHTnuZPV0dL7z7j3+9eL3aySmVygRnXbhzn7Us20QaqhgW+nItpgDB/\
    E7BvyFNCAOKexmTPg6yDOJrn30qACCJ0bBQg/n2SX1OotlnVrggRMA/yXT1pppT1+ljjcHVbaLFHEHK/l8WWlwWa\
    1TalhJlNDelH66isY61wDcFF8oRfWMzMd7RGwn4wtjV2jOgno4YyKedyXkEfXYE16EYXVVHIiJ5ymnjC7TwyVNZG\
    lOGczsFJLENTe33jxX52W0vgrDqv6v3GYmQMF7c3bBp9aeqEVBvVDp52ChK3KbTSYcQ4tvw00iCwkA==";
const DIGEST: &str = "ZOyIygCyaOW6GjVnihtTFtIS9PNmskdyMlNKiuyjfzw=";
const RSA_EXPONENT: &str = "AQAB";
const RSA_MODULUS: &str = "\
    pvnM7YFJ8IOn5RWT3WShZkD5RtI9FvuEUFNVuofLFbiYpNK0prRBK7QyCseK4KAvTvdXRNMnlIoQccU9pyXCP90a\
    owVzQdgcmf1/hOUJ0omTYcbWrG6d4PuGgUovCugRyH8rixujABUl8EQ5zUO8Ga3706c/Y8F4C2lGyOVuFXUIjsVn\
    t1FhirH/CsURMHHKiAI7/EAGEYoMD7J89NcH9IXNt3DMXiGgz7PnRz6rIHLD6s39uFB8qi/T8sGZvJw0/VMmhzU3\
    eKwZE0OzgJJ96+IFYr9Q3hgXdP+iW/0Uv90hpsu5Z85QBpEmcZdc8YE7aOjZ39PjzGGuc2zIbHtn0w==";

fn b64(s: &str) -> Vec<u8> {
    unbase64mem(s).unwrap()
}

/// With the lowest bit of a byte changed.
fn flip(data: &[u8], i: usize) -> Vec<u8> {
    let mut data = data.to_vec();
    data[i] ^= 1;
    data
}

/// Without the last byte.
fn cut(data: &[u8]) -> Vec<u8> {
    data[..data.len() - 1].to_vec()
}

#[test]
fn dnssec_rsa_verify_raw_() {
    if skip() {
        return;
    }
    let (signature, digest, exponent, modulus) = (
        b64(RSA_SIGNATURE),
        b64(DIGEST),
        b64(RSA_EXPONENT),
        b64(RSA_MODULUS),
    );
    let check = |s: &[u8], d: &[u8], e: &[u8], m: &[u8], expected| {
        assert_eq!(dnssec_rsa_verify_raw(Digest::Sha256, s, d, e, m), expected);
    };
    check(&signature, &digest, &exponent, &modulus, Ok(true));

    let bad = flip(&signature, 0);
    check(&bad, &digest, &exponent, &modulus, Ok(false));
    let bad = cut(&signature);
    check(&bad, &digest, &exponent, &modulus, Err(Errno::EINVAL));

    for bad in [flip(&digest, 0), cut(&digest)] {
        check(&signature, &bad, &exponent, &modulus, Ok(false));
    }
    for bad in [flip(&exponent, 0), cut(&exponent)] {
        check(&signature, &digest, &bad, &modulus, Ok(false));
    }
    for bad in [flip(&modulus, 0), flip(&modulus, modulus.len() - 1)] {
        check(&signature, &digest, &exponent, &bad, Ok(false));
    }
    let bad = cut(&modulus);
    check(&signature, &digest, &exponent, &bad, Err(Errno::EINVAL));
}

#[test]
fn dnssec_ecdsa_verify_raw_() {
    if skip() {
        return;
    }
    let (r, s, digest, key) = (
        b64("C4E5RajNGxLWn6mI8ig5E1kd5+7qkocKLHryO/s+yzs="),
        b64("dM18C1Kle/VjhNXZ0svjzlUFEXzh/lW0VC5uHP9Q5ZI="),
        b64(DIGEST),
        b64(
            "BCMffQjsIM3eA5Onskdz697TWr41AdoxK3thz9Iwv7+3bw2GCjJGttyw0Kc/Xd3dubtrAWGTLBomZV9GseHH\
             HSE=",
        ),
    );
    let check = |r: &[u8], s: &[u8], d: &[u8], k: &[u8], expected| {
        let result = dnssec_ecdsa_verify_raw(Digest::Sha256, c"prime256v1", r, s, d, k);
        assert_eq!(result, expected);
    };
    check(&r, &s, &digest, &key, Ok(true));
    for bad in [flip(&r, 0), cut(&r)] {
        check(&bad, &s, &digest, &key, Ok(false));
    }
    for bad in [flip(&s, 0), cut(&s)] {
        check(&r, &bad, &digest, &key, Ok(false));
    }
    for bad in [flip(&digest, 0), cut(&digest)] {
        check(&r, &s, &bad, &key, Ok(false));
    }
    for bad in [flip(&key, key.len() - 1), cut(&key)] {
        check(&r, &s, &digest, &bad, Err(Errno::ENOTRECOVERABLE));
    }
}

/// Not in upstream's test.
#[test]
fn der() {
    for (r, s, expected) in [
        (
            &b"\x01"[..],
            &b"\x7f"[..],
            &b"\x30\x06\x02\x01\x01\x02\x01\x7f"[..],
        ),
        (
            b"\x00\x00\x05",
            b"\x80",
            b"\x30\x07\x02\x01\x05\x02\x02\x00\x80",
        ),
        (b"", b"\x00", b"\x30\x06\x02\x01\x00\x02\x01\x00"),
        (
            b"\xff\x00",
            b"\x01",
            b"\x30\x08\x02\x03\x00\xff\x00\x02\x01\x01",
        ),
    ] {
        assert_eq!(ecdsa_signature_to_der(r, s).as_deref(), Ok(expected));
    }
    assert_eq!(ecdsa_signature_to_der(&[1; 128], &[1]), Err(Errno::EINVAL));
}

/// Not in upstream's test.
#[test]
fn digests() {
    if skip() {
        return;
    }
    for (algorithm, expected) in [
        (Digest::Sha1, "qZk+NkcGgWq6PiVxeFDCbJzQ2J0="),
        (
            Digest::Sha256,
            "ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=",
        ),
        (
            Digest::Sha384,
            "ywB1P0WjXou1oD1pmsZQBycsMqsO3tFjGotgWkP/W+2AhgcroefMI1i67KE0yCWn",
        ),
        (
            Digest::Sha512,
            "3a81oZNherrMQXNJriBBMRLm+k6JqX6iCp7u5ktV05ohkpkqJ0/BqDa6PCOj/uu9RU1EI2Q86A4qmslPpUyk\
             nw==",
        ),
    ] {
        let hash = digest(algorithm, &[b"a", b"", b"bc"]).unwrap();
        assert_eq!(hash, b64(expected), "{algorithm:?}");
        assert_eq!(hash.len(), algorithm.size());
    }
}

/// The numbers in a signature in DER.
fn numbers(der: &[u8]) -> [&[u8]; 2] {
    let mut d = &der[2..];
    [(); 2].map(|()| {
        let (number, rest) = d[2..].split_at(d[1].into());
        assert_eq!(d[0], 2);
        d = rest;
        number
    })
}

/// A number with as many bytes as this, whatever zeros it begins with.
fn pad(n: &[u8], size: usize) -> Vec<u8> {
    let n = &n[n.iter().take_while(|b| **b == 0).count()..];
    [&vec![0; size - n.len()], n].concat()
}

/// A new key for `ECDSAP256SHA256`, and its public part as in a DNSKEY record.
pub fn new_key() -> (Pkey, Vec<u8>) {
    let private = ecc_pkey_new(NID_X9_62_PRIME256V1).unwrap();
    let (_, x, y) = ecc_pkey_to_curve_x_y(&private).unwrap();
    (private, [pad(&x, 32), pad(&y, 32)].concat())
}

/// A signature as in a RRSIG record.
pub fn sign(private: &Pkey, data: &[u8]) -> Vec<u8> {
    let der = digest_and_sign(Some("SHA256"), private, data).unwrap();
    numbers(&der).map(|n| pad(n, 32)).concat()
}

/// Not in upstream's test: signatures by new keys.
#[test]
fn ecdsa_with_new_keys() {
    if skip() {
        return;
    }
    for (nid, curve, size, algorithm, name) in [
        (
            NID_X9_62_PRIME256V1,
            c"prime256v1",
            32,
            Digest::Sha256,
            "SHA256",
        ),
        (NID_SECP384R1, c"secp384r1", 48, Digest::Sha384, "SHA384"),
    ] {
        let private = ecc_pkey_new(nid).unwrap();
        let (_, x, y) = ecc_pkey_to_curve_x_y(&private).unwrap();
        let key = [&[4][..], &pad(&x, size), &pad(&y, size)].concat();
        // Some of the numbers begin with zeros, or with a bit that would make them negative.
        for i in 0..64u8 {
            let der = digest_and_sign(Some(name), &private, &[i]).unwrap();
            let [r, s] = numbers(&der);
            assert_eq!(ecdsa_signature_to_der(r, s).as_deref(), Ok(&der[..]));
            let verify = |data: u8| {
                let hash = digest(algorithm, &[&[data]]).unwrap();
                dnssec_ecdsa_verify_raw(algorithm, curve, r, s, &hash, &key)
            };
            assert_eq!(verify(i), Ok(true));
            assert_eq!(verify(i + 1), Ok(false));
        }
    }
}

/// Not in upstream's test: signatures by a new key.
#[test]
fn eddsa_with_new_key() {
    if skip() {
        return;
    }
    let private = Pkey::generate_ed25519().unwrap();
    let pem = openssl_pubkey_to_pem(&private).unwrap();
    let der: String = pem.lines().filter(|l| !l.starts_with('-')).collect();
    // The key itself is at the end.
    let der = b64(&der);
    let key = der.last_chunk::<32>().unwrap();

    let signature = digest_and_sign(None, &private, b"Hello").unwrap();
    let verify = |signature: &[u8], data: &[u8]| dnssec_eddsa_verify_raw(signature, data, key);
    assert_eq!(verify(&signature, b"Hello"), Ok(true));
    assert_eq!(verify(&signature, b"hello"), Ok(false));
    assert_eq!(verify(&flip(&signature, 5), b"Hello"), Ok(false));
}

/// Not in upstream's test: callers take `EOPNOTSUPP` for insecure, so nothing that goes wrong may look like it.
#[test]
fn errors() {
    assert_eq!(dnssec_verify_errno(Errno::EOPNOTSUPP), Errno::EIO);
    assert_eq!(dnssec_verify_errno(Errno::EINVAL), Errno::EINVAL);
    for (e, errno) in [
        (0x0300_0000 | 268 | 2 << 18, Errno::EOPNOTSUPP),
        (0x0300_0000 | 256 | 3 << 18, Errno::ENOMEM),
        (0x0300_0000 | 101, Errno::ENOTRECOVERABLE),
        (0x8000_0000 | 2, Errno::ENOENT),
        (0x8000_0000, Errno::ENOTRECOVERABLE),
    ] {
        assert_eq!(openssl_to_errno(e), errno, "{e:x}");
    }
}
