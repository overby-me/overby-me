use std::ffi::{CStr, c_int, c_void};
use std::ptr::{null, null_mut};

use aes::{Aes128, Aes192};
use ccm::consts::*;
use sd_basic::hexdecoct::unhexmem;

use super::*;

/// What the crate says for sizes that are only known when the test runs: `None` if the tag is not right.
fn decrypt(key: &[u8], nonce: &[u8], adata: &[u8], data: &[u8], tag: &[u8]) -> Option<Vec<u8>> {
    macro_rules! sizes {
        ($cipher:ty: $($tag:literal $t:ty, $nonce:literal $n:ty;)*) => {
            match (tag.len(), nonce.len()) {
                $(($tag, $nonce) => {
                    let c = Ccm::<$cipher, $t, $n>::new_from_slice(key).unwrap();
                    let mut out = data.to_vec();
                    let (nonce, tag) = (nonce.try_into().unwrap(), tag.try_into().unwrap());
                    let ok = c.decrypt_inout_detached(nonce, adata, (&mut out[..]).into(), tag).is_ok();
                    assert!(ok || out.iter().all(|b| *b == 0), "something is left");
                    ok.then_some(out)
                })*
                sizes => panic!("{sizes:?}"),
            }
        };
    }
    macro_rules! all {
        ($cipher:ty) => {
            sizes!($cipher: 4 U4, 7 U7; 4 U4, 13 U13; 6 U6, 8 U8; 6 U6, 13 U13; 8 U8, 12 U12; 8 U8, 13 U13; 10 U10, 13 U13; 12 U12, 13 U13; 14 U14, 13 U13;
                16 U16, 7 U7; 16 U16, 8 U8; 16 U16, 9 U9; 16 U16, 10 U10; 16 U16, 11 U11; 16 U16, 12 U12; 16 U16, 13 U13;)
        };
    }
    match key.len() {
        16 => all!(Aes128),
        24 => all!(Aes192),
        _ => all!(Aes256),
    }
}

/// The four examples in the appendix of NIST's SP 800-38C
#[test]
fn examples_of_the_standard() {
    let key: Vec<u8> = (0x40..0x50).collect();
    let nonce: Vec<u8> = (0x10..0x1d).collect();
    let count = |from: u8, n: usize| {
        (0..n)
            .map(|i| from.wrapping_add(i as u8))
            .collect::<Vec<u8>>()
    };
    for (nonce_size, adata, payload, tag, ciphertext) in [
        (7, 8, 4, 4, "7162015b4dac255d"),
        (8, 16, 16, 6, "d2a1f0e051ea5f62081a7792073d593d1fc64fbfaccd"),
        (
            12,
            20,
            24,
            8,
            "e3b201a9f5b71a7a9b1ceaeccd97e70b6176aad9a4428aa5484392fbc1b09951",
        ),
        (
            13,
            65536,
            32,
            14,
            "69915dad1e84c6376a68c2967e4dab615ae0fd1faec44cc484828529463ccf72b4ac6bec93e8598e7f0dadbcea5b",
        ),
    ] {
        let c = unhexmem(ciphertext).unwrap();
        let (data, t) = c.split_at(c.len() - tag);
        let (nonce, adata) = (&nonce[..nonce_size], count(0, adata));
        assert_eq!(
            decrypt(&key, nonce, &adata, data, t),
            Some(count(0x20, payload)),
            "{ciphertext}"
        );
        let mut wrong = t.to_vec();
        wrong[0] ^= 1;
        assert_eq!(
            decrypt(&key, nonce, &adata, data, &wrong),
            None,
            "{ciphertext}"
        );
    }
}

/// The files of NIST's CAVP: a group has a part of the fields for all that follow it.
#[test]
#[ignore = "wants the directory of the vectors in $CAVP_CCM"]
fn vectors_of_nist() {
    use std::collections::HashMap;
    let dir = std::env::var("CAVP_CCM").expect("where are they?");
    let (mut good, mut bad) = (0, 0);
    for kind in ["DVPT", "VADT", "VNT", "VPT", "VTT"] {
        for size in ["128", "192", "256"] {
            let text = std::fs::read_to_string(format!("{dir}/{kind}{size}.rsp")).unwrap();
            let mut fields = HashMap::new();
            for block in text.replace('\r', "").split("\n\n") {
                for f in block
                    .lines()
                    .flat_map(|l| l.trim_matches(['[', ']']).split(", "))
                {
                    if let Some((name, value)) = f.split_once(" = ") {
                        fields.insert(name.to_owned(), value.to_owned());
                    }
                }
                if !block.contains("Count = ") {
                    continue;
                }
                let number = |name: &str| fields[name].parse::<usize>().unwrap();
                // Nothing is written as 00.
                let hex = |name: &str, size: usize| {
                    let mut b = unhexmem(&fields[name]).unwrap();
                    b.truncate(size);
                    b
                };
                let c = unhexmem(&fields["CT"]).unwrap();
                let (data, tag) = c.split_at(c.len() - number("Tlen"));
                let (key, nonce) = (unhexmem(&fields["Key"]).unwrap(), hex("Nonce", 13));
                let out = decrypt(&key, &nonce, &hex("Adata", number("Alen")), data, tag);
                if fields.get("Result").is_some_and(|r| r.starts_with("Fail")) {
                    assert_eq!(out, None, "{kind}{size} {block}");
                    bad += 1;
                } else {
                    assert_eq!(
                        out,
                        Some(hex("Payload", number("Plen"))),
                        "{kind}{size} {block}"
                    );
                    good += 1;
                }
            }
        }
    }
    println!("{good} vectors of NIST are right, {bad} have a wrong tag and are refused");
    assert_eq!((good, bad), (2400, 480));
}

#[test]
fn what_is_refused() {
    let (nonce, tag) = ([0; NONCE], [0; TAG]);
    for size in [0, 16, 24, 31, 33] {
        let r = unwrap_key(&vec![1; size], &nonce, b"data", &tag);
        assert_eq!(r.err(), Some(Errno::EINVAL), "{size}");
    }
    assert_eq!(
        unwrap_key(&[1; 32], &nonce, b"data", &tag).err(),
        Some(Errno::EPERM)
    );
    assert_eq!(
        unwrap_key(&[1; 32], &nonce, b"", &tag).err(),
        Some(Errno::EPERM)
    );
}

/// Random keys: we undo what OpenSSL has done and the reverse, and both refuse the same after one bit has changed.
#[test]
#[ignore = "wants the path of libcrypto.so.3 in $LIBCRYPTO"]
fn and_openssl() {
    use sd_basic::random_util::{random_bytes, random_u32};
    type New = extern "C" fn() -> *mut c_void;
    type Free = extern "C" fn(*mut c_void);
    type Control = extern "C" fn(*mut c_void, c_int, c_int, *mut c_void) -> c_int;
    type Init = extern "C" fn(
        *mut c_void,
        *const c_void,
        *mut c_void,
        *const u8,
        *const u8,
        c_int,
    ) -> c_int;
    type Update = extern "C" fn(*mut c_void, *mut u8, *mut c_int, *const u8, c_int) -> c_int;
    type Final = extern "C" fn(*mut c_void, *mut u8, *mut c_int) -> c_int;
    const SET_IVLEN: c_int = 0x9;
    const GET_TAG: c_int = 0x10;
    const SET_TAG: c_int = 0x11;

    let path = std::ffi::CString::new(std::env::var("LIBCRYPTO").expect("where is it?")).unwrap();
    // SAFETY: the path is a string.
    let library = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW) };
    assert!(!library.is_null());
    let function = |name: &CStr| {
        // SAFETY: the library is open, and the name is a string.
        let f = unsafe { libc::dlsym(library, name.as_ptr()) };
        assert!(!f.is_null(), "{name:?}");
        f
    };
    macro_rules! get {
        ($name:literal, $t:ty) => {
            // SAFETY: this is the type that evp.h has for the function.
            unsafe { std::mem::transmute::<*mut c_void, $t>(function($name)) }
        };
    }
    let cipher = get!(c"EVP_aes_256_ccm", New)();
    let (new, free) = (
        get!(c"EVP_CIPHER_CTX_new", New),
        get!(c"EVP_CIPHER_CTX_free", Free),
    );
    let (control, init) = (
        get!(c"EVP_CIPHER_CTX_ctrl", Control),
        get!(c"EVP_CipherInit_ex", Init),
    );
    let (update, finish) = (
        get!(c"EVP_CipherUpdate", Update),
        get!(c"EVP_CipherFinal_ex", Final),
    );

    // With a tag it decrypts.
    let openssl = |key: &[u8], nonce: &[u8], input: &[u8], tag: Option<&[u8]>| {
        let c = new();
        let encrypt = c_int::from(tag.is_none());
        let (mut out, mut n) = (vec![0u8; input.len() + 16], 0);
        assert_eq!(init(c, cipher, null_mut(), null(), null(), encrypt), 1);
        assert_eq!(control(c, SET_IVLEN, NONCE as c_int, null_mut()), 1);
        let t = tag.map_or(null_mut(), |t| t.as_ptr().cast_mut().cast());
        assert_eq!(control(c, SET_TAG, TAG as c_int, t), 1);
        assert_eq!(
            init(c, null(), null_mut(), key.as_ptr(), nonce.as_ptr(), encrypt),
            1
        );
        let ok = update(
            c,
            out.as_mut_ptr(),
            &raw mut n,
            input.as_ptr(),
            input.len() as c_int,
        ) == 1;
        out.truncate(input.len());
        let mut new_tag = [0u8; TAG];
        if tag.is_none() {
            let mut last = [0u8; 16];
            assert_eq!(finish(c, last.as_mut_ptr(), &raw mut n), 1);
            assert_eq!(
                control(c, GET_TAG, TAG as c_int, new_tag.as_mut_ptr().cast()),
                1
            );
        }
        free(c);
        ok.then_some((out, new_tag))
    };
    let random = |size: usize| {
        let mut b = vec![0; size];
        random_bytes(&mut b);
        b
    };
    for i in 0..20_000 {
        let (key, plain) = (random(32), random(1 + random_u32() as usize % 300));
        let nonce: [u8; NONCE] = random(NONCE).try_into().unwrap();
        let (data, tag) = openssl(&key, &nonce, &plain, None).unwrap();
        assert_eq!(
            unwrap_key(&key, &nonce, &data, &tag).unwrap()[..],
            plain[..],
            "{i}"
        );

        let c = Ccm::<Aes256, U16, U12>::new_from_slice(&key).unwrap();
        let mut ours = plain.clone();
        let t = c
            .encrypt_inout_detached((&nonce).into(), &[], (&mut ours[..]).into())
            .unwrap();
        assert_eq!((&ours, &t[..]), (&data, &tag[..]), "{i}");
        assert_eq!(
            openssl(&key, &nonce, &ours, Some(&t)).unwrap().0,
            plain,
            "{i}"
        );

        let (mut data, mut tag, mut key, mut nonce) = (data, tag, key, nonce);
        let bit = 1u8 << (random_u32() % 8);
        let at = random_u32() as usize;
        match i % 4 {
            0 => {
                let n = data.len();
                data[at % n] ^= bit;
            }
            1 => tag[at % TAG] ^= bit,
            2 => key[at % 32] ^= bit,
            _ => nonce[at % NONCE] ^= bit,
        }
        assert_eq!(
            unwrap_key(&key, &nonce, &data, &tag).err(),
            Some(Errno::EPERM),
            "{i}"
        );
        assert!(openssl(&key, &nonce, &data, Some(&tag)).is_none(), "{i}");
    }
}
