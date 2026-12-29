use sd_basic::hexdecoct::hexmem;

use super::*;
use crate::vector::Portable;

/// RFC 7914 has 64 bytes for each, of which these are the first half.
#[test]
fn scrypt() {
    for (password, salt, n, r, p, expected) in [
        (
            "",
            "",
            16,
            1,
            1,
            "77d6576238657b203b19ca42c18a0497f16b4844e3074ae8dfdffa3fede21442",
        ),
        (
            "password",
            "NaCl",
            1024,
            8,
            16,
            "fdbabe1c9d3472007856e7190d01e9fe7c6ad7cbc8237830e77376634b373162",
        ),
        (
            "pleaseletmein",
            "SodiumChloride",
            16384,
            8,
            1,
            "7023bdcb3afd7348461c06cd81fd38ebfda8fbba904f8e3ea9b543f6545da1f2",
        ),
    ] {
        let parameters = Parameters {
            flags: 0,
            n,
            r,
            p,
            t: 0,
        };
        let key = yescrypt_kdf(password.as_bytes(), salt.as_bytes(), &parameters).unwrap();
        assert_eq!(hexmem(key), expected);
    }
}

#[test]
fn vectors_or_not() {
    for (flags, n, r, p, t) in [
        (0, 64, 3, 2, 0),
        (WORM, 32, 2, 3, 1),
        (WORM, 32, 2, 1, 4),
        (DEFAULT_FLAGS, 64, 8, 1, 0),
        (DEFAULT_FLAGS, 64, 1, 3, 1),
        (DEFAULT_FLAGS, 256, 2, 5, 3),
        // With the first pass.
        (DEFAULT_FLAGS, 512, 256, 1, 0),
    ] {
        let parameters = Parameters { flags, n, r, p, t };
        let native = derive::<Native>(b"password", b"salt", &parameters);
        let portable = derive::<Portable>(b"password", b"salt", &parameters);
        assert!(native.is_ok());
        assert_eq!(native, portable);
    }
}

#[test]
fn parameters() {
    let good = Parameters {
        flags: DEFAULT_FLAGS,
        n: 64,
        r: 8,
        p: 1,
        t: 0,
    };
    assert_eq!(check(&good), Ok(()));
    for bad in [
        Parameters { n: 63, ..good },
        Parameters { n: 2, ..good },
        Parameters { n: 1 << 32, ..good },
        Parameters { r: 0, ..good },
        Parameters { p: 0, ..good },
        Parameters { p: 17, ..good },
        Parameters { r: 1 << 30, ..good },
        Parameters { flags: 3, ..good },
        Parameters {
            flags: DEFAULT_FLAGS ^ 4,
            ..good
        },
        Parameters {
            flags: 0,
            t: 1,
            ..good
        },
    ] {
        assert_eq!(check(&bad), Err(Errno::EINVAL));
    }
}

/// More than there is on any computer.
#[test]
fn too_much_memory() {
    let parameters = Parameters {
        flags: DEFAULT_FLAGS,
        n: 1 << 31,
        r: 1 << 29,
        p: 1,
        t: 0,
    };
    assert_eq!(yescrypt_kdf(b"", b"", &parameters), Err(Errno::ENOMEM));
}
