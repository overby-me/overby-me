//! What is only there with libcrypto, and not in upstream's test

use super::*;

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

/// Callers take `EOPNOTSUPP` for insecure, so nothing that goes wrong may look like it.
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
