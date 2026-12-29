use sd_basic::hexdecoct::hexmem;

use super::*;
use crate::md5::Md5;
use crate::sm3::Sm3;
use crate::streebog::Streebog256;

/// In one piece and in small ones.
fn check<H: Hash>(input: &[u8], expected: &str) {
    assert_eq!(hexmem(digest::<H>(&[input])), expected);
    for size in [1, 7, 63, 64, 65] {
        let pieces: Vec<_> = input.chunks(size).collect();
        assert_eq!(hexmem(digest::<H>(&pieces)), expected);
    }
}

/// The test suite of RFC 1321.
#[test]
fn md5() {
    check::<Md5>(b"", "d41d8cd98f00b204e9800998ecf8427e");
    check::<Md5>(b"abc", "900150983cd24fb0d6963f7d28e17f72");
    check::<Md5>(b"message digest", "f96b697d7cb7938d525a2f31aaf161d0");
    let digits = "1234567890".repeat(8);
    check::<Md5>(digits.as_bytes(), "57edf4a22be3c955ac49da2e2107b67a");
}

/// The examples of GB/T 32905-2016.
#[test]
fn sm3() {
    let abc = "66c7f0f462eeedd9d1f2d46bdc10e4e24167c4875cf2f7a2297da02b8f4ba8e0";
    check::<Sm3>(b"abc", abc);
    let long = "abcd".repeat(16);
    let expected = "debe9ff92275b8a138604889c18e5a4d6fdb70e5387e5765293dcba39c0c5732";
    check::<Sm3>(long.as_bytes(), expected);
}

/// The first example of RFC 6986, and one block more.
#[test]
fn streebog() {
    let digits = "0123456789".repeat(10);
    let expected = "9d151eefd8590b89daa6ba6cb74af9275dd051026bb149a452fd84e5e57b5500";
    check::<Streebog256>(&digits.as_bytes()[..63], expected);
    let expected = "3f539a213e97c802cc229d474c6aa32a825a360b2a933a949fd925208d9ce1bb";
    check::<Streebog256>(b"", expected);
}

/// The first two of RFC 4231, and the one with a key that is longer than a block.
#[test]
fn hmac_sha256() {
    for (key, data, expected) in [
        (
            [0x0b; 20].as_slice(),
            "Hi There",
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
        ),
        (
            b"Jefe",
            "what do ya want for nothing?",
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
        ),
        (
            &[0xaa; 131],
            "Test Using Larger Than Block-Size Key - Hash Key First",
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54",
        ),
    ] {
        assert_eq!(hexmem(hmac::<Sha256>(key, data.as_bytes())), expected);
    }
}

/// The first vector of RFC 7914 for PBKDF2, whose 64 bytes are two blocks.
#[test]
fn pbkdf2() {
    let mut out = [0; 64];
    pbkdf2_sha256(b"passwd", b"salt", &mut out);
    assert_eq!(
        hexmem(out),
        "55ac046e56e3089fec1691c22544b605f94185216dde0465e68b9d57c20dacbc\
         49ca9cccf179b645991664b39d77ef317c71b845b1e30bd509112041d3a19783"
    );
}
