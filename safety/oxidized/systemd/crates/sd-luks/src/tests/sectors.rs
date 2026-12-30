use sd_basic::hexdecoct::{hexmem, unhexmem};

use super::*;

fn cipher(spec: &str, key: &[u8], sector_size: u32, large_iv: bool) -> Option<SectorCipher> {
    match SectorCipher::new(
        &CipherSpec::parse(spec).unwrap(),
        key,
        sector_size,
        large_iv,
    ) {
        Err(e @ (Errno::ENOTSUP | Errno::ENOENT)) => {
            println!("the kernel does not let us have {spec}, nothing tested: {e}");
            None
        }
        c => Some(c.unwrap()),
    }
}

#[test]
fn vectors() {
    let iv = |spec, sector_size, large, sector| {
        cipher(spec, &[1; 32], sector_size, large).map(|c| hexmem(c.iv(sector).unwrap()))
    };
    if iv("aes-cbc-null", 512, false, 0).is_none() {
        return;
    }
    let zeros = "0".repeat(16);
    for (spec, size, large, expected) in [
        ("aes-cbc-null", 512, false, format!("{zeros}{zeros}")),
        (
            "aes-cbc-plain",
            512,
            false,
            format!("0807060500000000{zeros}"),
        ),
        (
            "aes-cbc-plain64",
            512,
            false,
            format!("0807060504030201{zeros}"),
        ),
        (
            "aes-cbc-plain64",
            4096,
            true,
            format!("e1c0a08060402000{zeros}"),
        ),
        (
            "aes-cbc-plain64",
            4096,
            false,
            format!("0807060504030201{zeros}"),
        ),
        (
            "aes-cbc-plain64be",
            512,
            false,
            format!("{zeros}0102030405060708"),
        ),
        (
            "aes-cbc-benbi",
            512,
            false,
            format!("{zeros}20406080a0c0e101"),
        ),
    ] {
        assert_eq!(
            iv(spec, size, large, 0x0102_0304_0506_0708),
            Some(expected),
            "{spec}"
        );
    }
    // The number of the sector, encrypted with the hash of the key
    let essiv = iv("aes-cbc-essiv:sha256", 512, false, 5).unwrap();
    let salt = Hash::Sha256.digest(&[&[1; 32]]);
    let mut n = vec![0; 512];
    n[0] = 5;
    cipher("aes-ecb", &salt, 512, false)
        .unwrap()
        .crypt(Direction::Encrypt, 0, &mut n)
        .unwrap();
    assert_eq!(essiv, hexmem(&n[..16]));
}

#[test]
fn what_is_refused() {
    let new = |spec: &str, key: u8, size| {
        let key: Vec<u8> = (0..key).collect();
        SectorCipher::new(&CipherSpec::parse(spec).unwrap(), &key, size, false).map(drop)
    };
    for (spec, key, size, e) in [
        ("aes-xts-plain64", 31, 512, Errno::EINVAL),
        ("aes-xts-plain64", 0, 512, Errno::EINVAL),
        ("aes-xts-plain64", 32, 511, Errno::EINVAL),
        ("aes-xts-plain64", 32, 8192, Errno::EINVAL),
        ("aes-xts-nosuch", 32, 512, Errno::ENOENT),
        ("aes-xts-essiv:nosuch", 32, 512, Errno::ENOENT),
        ("aes-xts", 32, 512, Errno::EINVAL),
        ("nosuch-xts-plain64", 32, 512, Errno::ENOENT),
    ] {
        assert_eq!(new(spec, key, size), Err(e), "{spec} {key} {size}");
    }
    let c = cipher("aes-xts-plain64", &(0..32).collect::<Vec<u8>>(), 512, false).unwrap();
    assert_eq!(
        c.crypt(Direction::Encrypt, 0, &mut [0; 100]),
        Err(Errno::EINVAL)
    );
}

#[test]
fn no_encryption() {
    let c = SectorCipher::new(&CipherSpec::new("cipher_null", "ecb"), &[], 512, false).unwrap();
    let mut b = [7; 512];
    c.crypt(Direction::Encrypt, 0, &mut b).unwrap();
    assert_eq!(b, [7; 512]);
}

/// Both ways, and as sectors if it is large enough to be one.
fn check_xts(key: &[u8], tweak: [u8; 16], plain: &[u8], encrypted: &[u8]) {
    let c = AesXts::new(key).unwrap();
    let mut b = plain.to_vec();
    c.crypt(Direction::Encrypt, tweak, &mut b).unwrap();
    assert_eq!(hexmem(&b), hexmem(encrypted));
    c.crypt(Direction::Decrypt, tweak, &mut b).unwrap();
    assert_eq!(hexmem(&b), hexmem(plain));

    let number = u128::from_le_bytes(tweak);
    if let (512, Ok(number)) = (plain.len(), u64::try_from(number)) {
        let spec = CipherSpec::parse("aes-xts-plain64").unwrap();
        let c = SectorCipher::new(&spec, key, 512, false).unwrap();
        c.crypt(Direction::Encrypt, number, &mut b).unwrap();
        assert_eq!(hexmem(&b), hexmem(encrypted));
    }
}

/// The vectors of IEEE 1619-2007, and some of NIST's Cryptographic Algorithm Validation Program
#[test]
fn xts_vectors() {
    let mut n = 0;
    let lines = include_str!("xts_vectors.txt").lines();
    for line in lines.filter(|l| !l.starts_with('#')) {
        let f: Vec<Vec<u8>> = line.split(' ').map(|h| unhexmem(h).unwrap()).collect();
        check_xts(&f[0], f[1].as_slice().try_into().unwrap(), &f[2], &f[3]);
        n += 1;
    }
    assert_eq!(n, 14 + 48);
}

/// All of NIST's: `XTSGenAES128.rsp` and `XTSGenAES256.rsp`, in the directories `tweak-128hexstr` and `tweak-dataunitseqno`
#[test]
#[ignore = "wants the directory of the vectors in $CAVP_XTS"]
fn xts_vectors_of_nist() {
    let dir = std::env::var("CAVP_XTS").expect("where are they?");
    let (mut n, mut refused, mut bits_only) = (0, 0, 0);
    for kind in ["tweak-128hexstr", "tweak-dataunitseqno"] {
        for size in ["128", "256"] {
            let text =
                std::fs::read_to_string(format!("{dir}/{kind}/XTSGenAES{size}.rsp")).unwrap();
            for block in text.replace('\r', "").split("\n\n") {
                let field = |name: &str| {
                    block
                        .lines()
                        .find_map(|l| l.strip_prefix(name)?.strip_prefix(" = "))
                };
                let Some(key) = field("Key") else { continue };
                let hex = |name| unhexmem(field(name).unwrap()).unwrap();
                let tweak = match field("DataUnitSeqNumber") {
                    Some(n) => n.parse::<u128>().unwrap().to_le_bytes(),
                    None => hex("i").try_into().unwrap(),
                };
                let key = unhexmem(key).unwrap();
                let bits: usize = field("DataUnitLen").unwrap().parse().unwrap();
                if bits.is_multiple_of(128) {
                    check_xts(&key, tweak, &hex("PT"), &hex("CT"));
                    n += 1;
                } else if !bits.is_multiple_of(8) {
                    bits_only += 1;
                } else {
                    // Stealing, which no sector needs
                    let c = AesXts::new(&key).unwrap();
                    let r = c.crypt(Direction::Encrypt, tweak, &mut hex("PT"));
                    assert_eq!(r, Err(Errno::EINVAL));
                    refused += 1;
                }
            }
        }
    }
    println!(
        "{n} vectors of NIST, {refused} without whole blocks are refused, {bits_only} have no whole bytes"
    );
    assert_eq!(n + refused + bits_only, 4000);
}

#[test]
fn xts_refuses() {
    let c = AesXts::new(&(0..32).collect::<Vec<u8>>()).unwrap();
    for size in [0, 1, 15, 17, 31, 511, 513] {
        for direction in [Direction::Encrypt, Direction::Decrypt] {
            let r = c.crypt(direction, [0; 16], &mut vec![0; size]);
            assert_eq!(r, Err(Errno::EINVAL), "{size}");
        }
    }
    // Vector 1 of IEEE 1619 is such a key.
    for size in [0, 32, 64] {
        assert_eq!(
            AesXts::new(&vec![7; size]).map(drop),
            Err(Errno::EINVAL),
            "{size}"
        );
    }
    for size in [1, 16, 31, 33, 48, 63, 65, 128] {
        let key: Vec<u8> = (0..size).collect();
        assert_eq!(AesXts::new(&key).map(drop), Err(Errno::EINVAL), "{size}");
    }
}

/// `EVP_CipherInit_ex()` and what goes with it
struct Openssl(*mut libc::c_void);

impl Openssl {
    fn function(&self, name: &std::ffi::CStr) -> *mut libc::c_void {
        // SAFETY: the library is open, and the name is a string.
        let f = unsafe { libc::dlsym(self.0, name.as_ptr()) };
        assert!(!f.is_null(), "{name:?}");
        f
    }

    fn xts(&self, direction: Direction, key: &[u8], tweak: &[u8; 16], input: &[u8]) -> Vec<u8> {
        use std::ffi::{c_int, c_void};
        type New = extern "C" fn() -> *mut c_void;
        type Free = extern "C" fn(*mut c_void);
        type Init = extern "C" fn(
            *mut c_void,
            *const c_void,
            *mut c_void,
            *const u8,
            *const u8,
            c_int,
        ) -> c_int;
        type Update = extern "C" fn(*mut c_void, *mut u8, *mut c_int, *const u8, c_int) -> c_int;
        let cipher = if key.len() == 32 {
            c"EVP_aes_128_xts"
        } else {
            c"EVP_aes_256_xts"
        };
        // SAFETY: these are the types of the functions in evp.h, here and below.
        let cipher = unsafe { std::mem::transmute::<*mut c_void, New>(self.function(cipher)) }();
        // SAFETY: as above.
        let new = unsafe {
            std::mem::transmute::<*mut c_void, New>(self.function(c"EVP_CIPHER_CTX_new"))
        };
        // SAFETY: as above.
        let free = unsafe {
            std::mem::transmute::<*mut c_void, Free>(self.function(c"EVP_CIPHER_CTX_free"))
        };
        // SAFETY: as above.
        let init = unsafe {
            std::mem::transmute::<*mut c_void, Init>(self.function(c"EVP_CipherInit_ex"))
        };
        // SAFETY: as above.
        let update = unsafe {
            std::mem::transmute::<*mut c_void, Update>(self.function(c"EVP_CipherUpdate"))
        };
        let context = new();
        let mut out = vec![0; input.len()];
        let mut n = 0;
        let engine = std::ptr::null_mut();
        assert_eq!(
            init(
                context,
                cipher,
                engine,
                key.as_ptr(),
                tweak.as_ptr(),
                direction as c_int
            ),
            1
        );
        assert_eq!(
            update(
                context,
                out.as_mut_ptr(),
                &raw mut n,
                input.as_ptr(),
                input.len() as c_int
            ),
            1
        );
        assert_eq!(n as usize, input.len());
        free(context);
        out
    }
}

/// Random keys, tweaks, sizes and sectors: OpenSSL gets the same, and can undo what we have done.
#[test]
#[ignore = "wants the path of libcrypto.so.3 in $LIBCRYPTO"]
fn xts_and_openssl() {
    use sd_basic::random_util::{random_bytes, random_u32};
    let path = std::ffi::CString::new(std::env::var("LIBCRYPTO").expect("where is it?")).unwrap();
    // SAFETY: the path is a string.
    let library = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW) };
    assert!(!library.is_null());
    let openssl = Openssl(library);
    let random = |size: usize| {
        let mut b = vec![0; size];
        random_bytes(&mut b);
        b
    };
    for i in 0..20_000 {
        let key = random(if i % 2 == 0 { 32 } else { 64 });
        let plain = random((1 + random_u32() as usize % 300) * 16);
        let tweak: [u8; 16] = random(16).try_into().unwrap();
        let c = AesXts::new(&key).unwrap();
        for (direction, back) in [
            (Direction::Encrypt, Direction::Decrypt),
            (Direction::Decrypt, Direction::Encrypt),
        ] {
            let mut ours = plain.clone();
            c.crypt(direction, tweak, &mut ours).unwrap();
            assert!(ours == openssl.xts(direction, &key, &tweak, &plain), "{i}");
            assert!(plain == openssl.xts(back, &key, &tweak, &ours), "{i}");
        }
    }
    // Whole areas, as slots are read and written
    let spec = CipherSpec::parse("aes-xts-plain64").unwrap();
    for i in 0..500 {
        let sector_size = 512usize << (random_u32() % 4);
        let large = random_u32() % 2 == 0;
        let key = random(if i % 2 == 0 { 32 } else { 64 });
        // The first sector is one that a vector can begin with.
        let first = u64::from(random_u32()) << 8 << (random_u32() % 20);
        let plain = random(sector_size * (1 + random_u32() as usize % 20));
        let c = SectorCipher::new(&spec, &key, sector_size as u32, large).unwrap();
        for direction in [Direction::Encrypt, Direction::Decrypt] {
            let mut ours = plain.clone();
            c.crypt(direction, first, &mut ours).unwrap();
            for (j, sector) in plain.chunks(sector_size).enumerate() {
                let unit = sector_size as u64 / 512;
                let number = first + j as u64 * unit;
                let number = if large { number / unit } else { number };
                let tweak = u128::from(number).to_le_bytes();
                let theirs = openssl.xts(direction, &key, &tweak, sector);
                assert!(ours[j * sector_size..][..sector_size] == theirs, "{i} {j}");
            }
        }
    }
}
