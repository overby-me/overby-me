//! The signature is of the root hash 000102...1f, made like the man page of systemd-dissect says:
//! `openssl smime -sign -nocerts -noattr -binary -in hash -inkey key -signer verity.crt -outform der`.

use sd_basic::log::LOG_DEBUG;

use super::*;

const SIGNATURE: &[u8] = include_bytes!("data/verity.roothash.p7s");
const HASH: &[u8] = b"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

#[test]
fn signers_are_found_in_the_signature() {
    let signers = pkcs7_extract_signers(SIGNATURE).unwrap();
    let [(issuer, serial)] = signers.as_slice() else {
        panic!("{signers:?}")
    };
    assert_eq!(serial, &[0x02, 6, 0, 0x80, 1, 2, 3, 4]);
    assert_eq!(issuer[0], 0x30);
    assert!(issuer.windows(15).any(|w| w == b"sd-dissect test"));
    assert_eq!(
        pkcs7_extract_signers(&SIGNATURE[..100]),
        Err(Errno::EBADMSG)
    );
    assert_eq!(pkcs7_extract_signers(b""), Err(Errno::EBADMSG));
}

#[test]
fn only_the_right_certificate_verifies() {
    if dlopen_libcrypto(LOG_DEBUG).is_err() {
        eprintln!("There is no libcrypto, not testing.");
        return;
    }
    let own = ("own".to_owned(), include_bytes!("data/verity.crt").to_vec());
    let other = (
        "other".to_owned(),
        include_bytes!("data/other.crt").to_vec(),
    );
    let broken = ("broken".to_owned(), b"whatever".to_vec());
    let verify = |data: &[u8], certs: &[_]| pkcs7_verify_detached(SIGNATURE, data, certs);
    assert_eq!(verify(HASH, std::slice::from_ref(&own)), Ok(true));
    assert_eq!(
        verify(HASH, &[broken, other.clone(), own.clone()]),
        Ok(true)
    );
    assert_eq!(verify(HASH, &[other]), Ok(false));
    assert_eq!(verify(HASH, &[]), Ok(false));
    assert_eq!(verify(&HASH[1..], &[own]), Ok(false));
    assert_eq!(pkcs7_verify_detached(b"xyz", HASH, &[]), Err(Errno::EINVAL));
}

/// `src/test/test-pkcs7-util.c`
const UPSTREAM_SIGNATURE: &str = "\
MIIEgwYJKoZIhvcNAQcCoIIEdDCCBHACAQExDzANBglghkgBZQMEAgEFADALBgkqhkiG9w0BBwGgggLp\
MIIC5TCCAc2gAwIBAgIURlvlj5ak0ZhvNS8hENNKwVv60x0wDQYJKoZIhvcNAQELBQAwGzEZMBcGA1UE\
AwwQbWtvc2kgb2YgbGVubmFydDAeFw0yNTAyMDMxMTAwMjNaFw0yNzAyMDMxMTAwMjNaMBsxGTAXBgNV\
BAMMEG1rb3NpIG9mIGxlbm5hcnQwggEiMA0GCSqGSIb3DQEBAQUAA4IBDwAwggEKAoIBAQCldQdmHVgU\
m4saaSqEpF1EVRf9pcIxpVShROBGAbxpxs4BQ7vV7zCg5bXwEVaqaENlIyzqPAj+YQifQS3Dj6LQfH3i\
War+ciKAv4PYcESG+pcdBb2kJOS8cVD6abZlO9rInvdhXK6PhYF7VohMwMPj/yJYdO50skwA5OQsCHO6\
amowh0tVzNzpbaJZg6wWIyTf3+ZzZdnOl5EvBCaUqeUhbaxRV9SrAw51rzAOnndUhW1we/vVKEGAPk3c\
SCb0LLPBG20XX2C00UXgnCWBkU5rkq6BnWSuInhFKCa48avstIet1ZFBA5T5J83ncU9UOVFksEYBXFoc\
lzcmcbx/2/oFAgMBAAGjITAfMB0GA1UdDgQWBBQewILFCixwq2rejOvJqmZSug2BBDANBgkqhkiG9w0B\
AQsFAAOCAQEAIvaeNPaJUoIUN5lQC/kcCiKeys96WNRGL2wbTp5PqdnRw14sbWY5iC2z13ih3dmTI9NF\
TBa7C/ji+5BaAfiJF17LOV00Y8eP5V94fHz4isb0sv5RzLsE4h8X7QFk4JBdV5GiCDzPXjxQAx9kM2so\
9RGtL8EhHpNygYDgyZ18YeiwcUPkCXT+xG2rM6s/Xlsji0s/18ycI4G8AC8dj5HycyS9BiZHgKrkgqTb\
VPo4zHYzhZdh0Qrd0J4YpoaotzQ35bkH9PtIkF6C7mE1Z7uMSGFkGQASgJ0BDTpM8QPAf2HIR2xxEtJR\
ZXkwxxdC+W9AJAzqJldmCHYGSrSR54J0rDGCAV4wggFaAgEBMDMwGzEZMBcGA1UEAwwQbWtvc2kgb2Yg\
bGVubmFydAIURlvlj5ak0ZhvNS8hENNKwVv60x0wDQYJYIZIAWUDBAIBBQAwDQYJKoZIhvcNAQEBBQAE\
ggEAXccqvpiEWsz/xvuLhINVZKIOznVdqjkERbZSqCBK94BYESSd+cijaB4XbYaFUZ45Bb3uUDQ56Ojq\
WoY1elEfqPyCb4vc887QoHmxI0BtdIaHhIDfCGBxhX8fwMknxqjgFa9YvONmDtv4QG4syTw+U3SEqBaa\
Avftqaa4v4eLk4uZ0nMIgMkx4qOlaxknpP404/nyZPANkOIwDxviNtRBCN9zSiPSqo1zre1vqzaM57Ww\
8zJASsPEzNR7OsPoLaIZv2OHXpowsRB78TuXGkQnm74T6xdG6DNs24jTYJuCPfGuYLHbrytdhXpFBS6m\
Orz9715jK2NU5VvGhNVXX4chcw==";

#[test]
fn extract_signers() {
    use sd_basic::hexdecoct::{base64mem, unbase64mem};
    let signers = pkcs7_extract_signers(&unbase64mem(UPSTREAM_SIGNATURE).unwrap()).unwrap();
    let [(issuer, serial)] = signers.as_slice() else {
        panic!("{signers:?}")
    };
    assert_eq!(issuer.len(), 29);
    assert_eq!(serial.len(), 22);
    assert_eq!(
        base64mem(issuer),
        "MBsxGTAXBgNVBAMMEG1rb3NpIG9mIGxlbm5hcnQ="
    );
    assert_eq!(base64mem(serial), "AhRGW+WPlqTRmG81LyEQ00rBW/rTHQ==");
}
