use sd_basic::hexdecoct::hexmem;

use super::*;

const ALL: [(&str, &str); 21] = [
    ("md4", "a448017aaf21d8525fc10ae87aa6729d"),
    (
        "MD5-SHA1",
        "900150983cd24fb0d6963f7d28e17f72a9993e364706816aba3e25717850c26c9cd0d89d",
    ),
    ("md5", "900150983cd24fb0d6963f7d28e17f72"),
    (
        "keccak-256",
        "4e03657aea45a94fc7d47ba826c8d667c0d1e6e33a64a036ec44f58fa12d6c45",
    ),
    ("sha1", "a9993e364706816aba3e25717850c26c9cd0d89d"),
    (
        "sha224",
        "23097d223405d8228642a477bda255b32aadbce4bda0b3f7e36c9da7",
    ),
    (
        "sha256",
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
    ),
    (
        "sha384",
        "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7",
    ),
    (
        "sha512",
        "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f",
    ),
    (
        "sha512-224",
        "4634270f707b6a54daae7530460842e20e37ed265ceee9a43e8924aa",
    ),
    (
        "sha512-256",
        "53048e2681941ef99b2e29b76b4c7dabe4c2d0c634fc6d46e0e2f13107e7af23",
    ),
    (
        "sm3",
        "66c7f0f462eeedd9d1f2d46bdc10e4e24167c4875cf2f7a2297da02b8f4ba8e0",
    ),
    (
        "sha3-224",
        "e642824c3f8cf24ad09234ee7d3c766fc9a3a5168d0c94ad73b46fdf",
    ),
    (
        "sha3-256",
        "3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532",
    ),
    (
        "sha3-384",
        "ec01498288516fc926459f58e2c6ad8df9b473cb0fc08c2596da7cf0e49be4b298d88cea927ac7f539f1edf228376d25",
    ),
    (
        "sha3-512",
        "b751850b1a57168a5693cd924b6b096e08f621827444f70d884f5d0240d2712e10e116e9192af3c91a7ec57647e3934057340b4cf408d5a56592f8274eec53f0",
    ),
    ("ripemd160", "8eb208f7e05d987a9b044a8e98c6b087f15a0bfc"),
    (
        "whirlpool",
        "4e2448a4c6f486bb16b6562c73b4020bf3043e3a731bce721ae1b303d97e6d4c7181eebdb6c57e277d0e34957114cbd6c797fc9d95d8b582d225292076d4eef5",
    ),
    (
        "blake2b-512",
        "ba80a53f981c4d0d6a2797b69f12f6e94c212f14685ac4b74b12bb6fdbffa2d17d87c5392aab792dc252d5de4533cc9518d38aa8dbf1925ab92386edd4009923",
    ),
    (
        "blake2s-256",
        "508c5e8c327c14e2e1a72ba34eeb452f37458b209ed63a294d999b4c86675982",
    ),
    (
        "stribog512",
        "28156e28317da7c98f4fe2bed6b542d0dab85bb224445fcedaf75d46e26d7eb8d5997f3e0915dd6b7f0aab08d9c8beb0d8c64bae2ab8b3c8c6bc53b3bf0db728",
    ),
];

/// "abc", from the standards
#[test]
fn hashes() {
    for (name, expected) in ALL {
        let h = Hash::from_name(name).unwrap();
        let digest = h.digest(&[b"a", b"", b"bc"]);
        assert_eq!(hexmem(&digest), expected, "{name}");
        assert_eq!(digest.len(), h.size());
    }
    assert_eq!(Hash::from_name("SHA256"), Some(Hash::Sha256));
    for unknown in ["", "sha", "mdc2", "sha256 1", "crc32c"] {
        assert_eq!(Hash::from_name(unknown), None);
    }
}

/// RFC 4231, test case 2
#[test]
fn hmac() {
    let mac = Hash::Sha256.hmac(b"Jefe", &[b"what do ya want ", b"for nothing?"]);
    assert_eq!(
        hexmem(mac.unwrap()),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
}

/// RFC 6070 for SHA-1, and RFC 7914 for SHA-256. For the others both ways to calculate it have to agree.
#[test]
fn pbkdf2_of_the_standards() {
    let key = |h: Hash, p: &[u8], s: &[u8], n, size| hexmem(h.pbkdf2(p, s, n, size).unwrap());
    assert_eq!(
        key(Hash::Sha1, b"password", b"salt", 4096, 20),
        "4b007901b765489abead49d926f721d065a429c1"
    );
    assert_eq!(
        key(
            Hash::Sha1,
            &[b"password".as_slice(), b"PASSWORD", b"password"].concat(),
            b"saltSALTsaltSALTsaltSALTsaltSALTsalt",
            4096,
            25
        ),
        "3d2eec4fe41c849b80c8d83662c0e44a8b291a964cf2f07038"
    );
    assert_eq!(
        key(Hash::Sha256, b"passwd", b"salt", 1, 64),
        "55ac046e56e3089fec1691c22544b605f94185216dde0465e68b9d57c20dacbc49ca9cccf179b645991664b39d77ef317c71b845b1e30bd509112041d3a19783"
    );
    for (name, _) in ALL {
        let h = Hash::from_name(name).unwrap();
        // The definition, for the first block
        let first = h.hmac(b"key", &[b"salt", &[0, 0, 0, 1]]).unwrap();
        let second = h.hmac(b"key", &[&first]).unwrap();
        let sum: Vec<u8> = first
            .iter()
            .zip(second.iter())
            .map(|(a, b)| a ^ b)
            .collect();
        assert_eq!(
            h.pbkdf2(b"key", b"salt", 2, h.size()).unwrap()[..],
            sum[..],
            "{name}"
        );
    }
}

#[test]
fn comparisons() {
    assert!(same_secret(b"abc", b"abc"));
    assert!(!same_secret(b"abc", b"abx"));
    assert!(!same_secret(b"abc", b"ab"));
}

/// PBKDF2 with random input, and how long it takes
#[test]
#[ignore = "wants the path of libcrypto.so.3 in $LIBCRYPTO"]
fn pbkdf2_and_openssl() {
    use std::ffi::{c_char, c_int, c_void};
    use std::time::Instant;

    use sd_basic::random_util::{random_bytes, random_u32};
    type Digest = extern "C" fn(*const c_char) -> *const c_void;
    type Pbkdf2 = extern "C" fn(
        *const u8,
        c_int,
        *const u8,
        c_int,
        c_int,
        *const c_void,
        c_int,
        *mut u8,
    ) -> c_int;
    let path = std::ffi::CString::new(std::env::var("LIBCRYPTO").expect("where is it?")).unwrap();
    // SAFETY: the path is a string.
    let library = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW) };
    assert!(!library.is_null());
    // SAFETY: the library is open, and the names are strings, here and below.
    let digest = unsafe { libc::dlsym(library, c"EVP_get_digestbyname".as_ptr()) };
    // SAFETY: as above.
    let pbkdf2 = unsafe { libc::dlsym(library, c"PKCS5_PBKDF2_HMAC".as_ptr()) };
    assert!(!digest.is_null() && !pbkdf2.is_null());
    // SAFETY: these are the types that evp.h has for the functions.
    let digest = unsafe { std::mem::transmute::<*mut c_void, Digest>(digest) };
    // SAFETY: as above.
    let pbkdf2 = unsafe { std::mem::transmute::<*mut c_void, Pbkdf2>(pbkdf2) };
    let openssl = |md, password: &[u8], salt: &[u8], iterations: u32, size: usize| {
        let mut key = vec![0; size];
        let (n, m) = (password.len() as c_int, salt.len() as c_int);
        let r = pbkdf2(
            password.as_ptr(),
            n,
            salt.as_ptr(),
            m,
            iterations as c_int,
            md,
            size as c_int,
            key.as_mut_ptr(),
        );
        assert_eq!(r, 1);
        key
    };
    for (hash, name) in [
        (Hash::Sha1, c"sha1"),
        (Hash::Sha256, c"sha256"),
        (Hash::Sha512, c"sha512"),
        (Hash::Blake2s256, c"blake2s256"),
        (Hash::Sha3_256, c"sha3-256"),
        (Hash::Ripemd160, c"ripemd160"),
    ] {
        let md = digest(name.as_ptr());
        if md.is_null() {
            println!("OpenSSL does not have {name:?}");
            continue;
        }
        for _ in 0..200 {
            let mut input = vec![0; 1 + random_u32() as usize % 200];
            random_bytes(&mut input);
            let (password, salt) = input.split_at(input.len() / 2);
            let (iterations, size) = (1 + random_u32() % 20, 1 + random_u32() as usize % 200);
            let ours = hash.pbkdf2(password, salt, iterations, size).unwrap();
            assert_eq!(ours[..], openssl(md, password, salt, iterations, size)[..]);
        }
        let start = Instant::now();
        hash.pbkdf2(b"secret", &[1; 64], 100_000, 192).unwrap();
        let ours = start.elapsed();
        let start = Instant::now();
        openssl(md, b"secret", &[1; 64], 100_000, 192);
        println!(
            "{name:?}: {} ms, OpenSSL {} ms",
            ours.as_millis(),
            start.elapsed().as_millis()
        );
    }
    for hash in [Hash::Whirlpool, Hash::Streebog512] {
        let start = Instant::now();
        hash.pbkdf2(b"secret", &[1; 64], 100_000, 192).unwrap();
        println!("{hash:?}: {} ms", start.elapsed().as_millis());
    }
}
