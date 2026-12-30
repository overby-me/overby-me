use sd_crypto::ec::Curve;

use super::certificates::openssl;
use super::*;
use crate::crypto_util::{NID_SECP384R1, NID_SECP521R1, NID_SM2, NID_X9_62_PRIME256V1};

const CURVES: [i32; 9] = [
    409,
    713,
    NID_X9_62_PRIME256V1,
    NID_SECP384R1,
    NID_SECP521R1,
    927,
    928,
    931,
    932,
];

/// The same key in the other way
pub(super) fn to_library(key: &rust::Pkey) -> library::Pkey {
    library::Pkey::from_pem(&key.to_pem().unwrap())
        .unwrap()
        .expect("the library reads our key")
}

pub(super) fn to_rust(key: &library::Pkey) -> rust::Pkey {
    rust::Pkey::from_pem(&key.to_pem().unwrap())
        .unwrap()
        .expect("we read the key of the library")
}

#[test]
#[ignore = "needs libcrypto"]
fn curves() {
    need_library();
    assert_eq!(CURVES.len(), Curve::ALL.len());
    let mut n = 0;
    for id in CURVES {
        for _ in 0..rounds(200) {
            let (l, r) = (
                library::ecc_pkey_new(id).unwrap(),
                rust::ecc_pkey_new(id).unwrap(),
            );
            for (l, r) in [(&l, &to_rust(&l)), (&to_library(&r), &r)] {
                assert_eq!(l.base_id(), r.base_id(), "{id}");
                assert_eq!(l.to_pem(), r.to_pem(), "{id}");
                assert_eq!(
                    library::openssl_pubkey_to_pem(l),
                    rust::openssl_pubkey_to_pem(r)
                );
                let coordinates = rust::ecc_pkey_to_curve_x_y(r).unwrap();
                assert_eq!(library::ecc_pkey_to_curve_x_y(l).unwrap(), coordinates);
                assert_eq!(
                    library::pubkey_fingerprint(l, "SHA256"),
                    rust::pubkey_fingerprint(r, "SHA256")
                );
                let (id, x, y) = coordinates;
                let from_x_y = rust::ecc_pkey_from_curve_x_y(id, &x, &y).unwrap();
                assert!(rust::evp_pkey_eq(&from_x_y, r));

                let params = crate::pkcs7::der::oid(&sd_crypto_oid(id));
                let point = [&[4][..], &x, &y].concat();
                let compressed = library::ecc_point_compress(&params, &point).unwrap();
                assert_eq!(rust::ecc_point_compress(&params, &point), Ok(compressed));
            }
            // Each has a private key and the public one of the other.
            let (peer_l, peer_r) = (
                library::openssl_pubkey_from_pem(
                    rust::openssl_pubkey_to_pem(&r).unwrap().as_bytes(),
                )
                .unwrap(),
                rust::openssl_pubkey_from_pem(
                    library::openssl_pubkey_to_pem(&l).unwrap().as_bytes(),
                )
                .unwrap(),
            );
            let secret = rust::ecc_ecdh(&r, &peer_r).unwrap();
            assert_eq!(
                library::ecc_ecdh(&l, &peer_l).unwrap()[..],
                secret[..],
                "{id}"
            );
            n += 1;
        }
    }
    println!(
        "{n} pairs of keys on {} curves: files, coordinates and ECDH are the same",
        CURVES.len()
    );
}

fn sd_crypto_oid(id: i32) -> String {
    let i = CURVES.iter().position(|c| *c == id).unwrap();
    Curve::ALL[i].oid().to_string()
}

/// Points that are not on the curve, and numbers that are too large
#[test]
#[ignore = "needs libcrypto"]
fn points() {
    need_library();
    let mut random = Random::new();
    let mut count = Count::default();
    for id in CURVES {
        for i in 0..rounds(300) {
            let (_, mut x, mut y) =
                library::ecc_pkey_to_curve_x_y(&library::ecc_pkey_new(id).unwrap()).unwrap();
            match i % 6 {
                0 => x = random.damage(&x),
                1 => y = random.damage(&y),
                2 => x = [&[0; 3][..], &x].concat(),
                3 => (x, y) = (vec![0], vec![0]),
                _ => {}
            }
            let l = library::ecc_pkey_from_curve_x_y(id, &x, &y)
                .map(|k| library::openssl_pubkey_to_pem(&k).unwrap());
            let r = rust::ecc_pkey_from_curve_x_y(id, &x, &y)
                .map(|k| rust::openssl_pubkey_to_pem(&k).unwrap());
            count.same(&l, &r, (id, x, y));
        }
    }
    // SM2 is in upstream's table, but does not work with OpenSSL either.
    for id in [NID_SM2, 0, 99999] {
        let l = library::ecc_pkey_from_curve_x_y(id, &[1], &[2]).map(drop);
        assert_eq!(
            l,
            rust::ecc_pkey_from_curve_x_y(id, &[1], &[2]).map(drop),
            "{id}"
        );
        println!("curve {id}: {l:?}");
    }
    count.print("points");
}

#[test]
#[ignore = "needs libcrypto"]
fn oaep_and_rsa_numbers() {
    need_library();
    let mut random = Random::new();
    let keys: Vec<_> = (0..4).map(|_| library::tests::rsa_pkey_new()).collect();
    let mut n = 0;
    for pem in &keys {
        let r = rust::Pkey::from_pem(pem).unwrap().unwrap();
        let l = library::Pkey::from_pem(pem).unwrap().unwrap();
        assert_eq!(r.to_pem().unwrap(), *pem);
        assert_eq!(
            library::openssl_pubkey_to_pem(&l),
            rust::openssl_pubkey_to_pem(&r)
        );
        assert_eq!(library::rsa_pkey_to_n_e(&l), rust::rsa_pkey_to_n_e(&r));
        assert_eq!(
            library::pubkey_fingerprint(&l, "SHA256"),
            rust::pubkey_fingerprint(&r, "SHA256")
        );
        assert_eq!(
            library::rsa_pkey_to_suitable_key_size(&l),
            rust::rsa_pkey_to_suitable_key_size(&r)
        );
        for _ in 0..rounds(200) {
            let digest = random.pick(&["sha1", "sha256", "sha384", "sha512"]);
            let label = random.pick(&[None, Some(""), Some("DUPLICATE"), Some("SECRET")]);
            let data = [random.bytes(1), random.up_to(200)].concat();
            let encrypted = rust::rsa_oaep_encrypt_bytes(&r, digest, label, &data);
            let by_library = library::rsa_oaep_encrypt_bytes(&l, digest, label, &data);
            assert_eq!(
                encrypted.is_ok(),
                by_library.is_ok(),
                "{digest} {}",
                data.len()
            );
            let Ok(encrypted) = encrypted else { continue };
            let with_nul = label.map(|l| [l.as_bytes(), b"\0"].concat());
            let decrypted =
                library::tests::rsa_oaep_decrypt(pem, digest, with_nul.as_deref(), &encrypted);
            assert_eq!(decrypted.unwrap(), data);
            n += 1;
        }
    }
    println!("{n} times the library decrypts what we encrypt with OAEP");
}

/// Files with keys, and what becomes of them when they are damaged.
#[test]
#[ignore = "needs $CERTIFICATES and libcrypto"]
fn files() {
    need_library();
    let mut random = Random::new();
    let files = corpus();
    let (mut public, mut private) = (Compared::default(), Compared::default());
    let n = rounds(20);
    for (path, _, whole) in pem_blocks(&files, "PUBLIC KEY") {
        for i in 0..n {
            let der = if i == 0 {
                whole.clone()
            } else {
                random.damage(&whole)
            };
            let l = library::openssl_pubkey_from_der(&der)
                .and_then(|k| Ok((library::openssl_pubkey_to_pem(&k)?, k.bits(), k.base_id())));
            let r = rust::openssl_pubkey_from_der(&der)
                .and_then(|k| Ok((rust::openssl_pubkey_to_pem(&k)?, k.bits(), k.base_id())));
            public.add(&l, &r, &path, &whole, &der);
        }
    }
    for (path, pem, whole) in pem_blocks(&files, "PRIVATE KEY") {
        if pem.windows(9).any(|w| w == b"ENCRYPTED") {
            continue;
        }
        let label = String::from_utf8_lossy(&pem).lines().next().unwrap()[11..]
            .trim_end_matches('-')
            .to_owned();
        for i in 0..n {
            let der = if i == 0 {
                whole.clone()
            } else {
                random.damage(&whole)
            };
            let pem = sd_crypto::pem::encode(&label, &der);
            let l = library::Pkey::from_pem(&pem)
                .unwrap()
                .ok_or(sd_basic::Errno::EBADMSG)
                .and_then(|k| library::openssl_pubkey_to_pem(&k));
            let r = rust::Pkey::from_pem(&pem)
                .unwrap()
                .ok_or(sd_basic::Errno::EBADMSG)
                .and_then(|k| rust::openssl_pubkey_to_pem(&k));
            private.add(&l, &r, &path, &whole, &der);
        }
    }
    public.print("public keys");
    private.print("private keys");
}

/// Encrypted keys, as OpenSSL's recipe `25-test_pkcs8.t` has its program make them, and with the other ciphers and digests that it knows
#[test]
#[ignore = "needs libcrypto and openssl"]
fn encrypted_keys() {
    use sd_crypto::key::PrivateKey;

    let original = openssl(
        &[
            "genpkey",
            "-algorithm",
            "RSA",
            "-pkeyopt",
            "rsa_keygen_bits:2048",
        ],
        b"",
    );
    let read = |pem: &[u8], password: &str| {
        PrivateKey::from_pem(pem, || Ok(password.as_bytes().to_vec().into()))
    };
    let der =
        |pem: &[u8], password| read(pem, password).map(|k| k.unwrap().to_pem().unwrap().to_vec());
    let plain = der(&original, "").unwrap();
    let make = |options: &[&str]| {
        let args = ["pkcs8", "-topk8", "-passout", "pass:password"];
        openssl(&[&args, options].concat(), &original)
    };
    // Those of the recipe first
    let known: [&[&str]; 14] = [
        &[],
        &["-saltlen", "8"],
        &["-scrypt"],
        &["-scrypt", "-saltlen", "8"],
        &["-iter", "1"],
        &[
            "-scrypt",
            "-scrypt_N",
            "1024",
            "-scrypt_r",
            "1",
            "-scrypt_p",
            "2",
        ],
        &["-v2", "aes-128-cbc"],
        &["-v2", "aes-192-cbc"],
        &["-v2", "aes-256-cbc", "-v2prf", "hmacWithSHA1"],
        &["-v2", "aes-256-cbc", "-v2prf", "hmacWithSHA224"],
        &["-v2", "aes-256-cbc", "-v2prf", "hmacWithSHA256"],
        &["-v2", "aes-256-cbc", "-v2prf", "hmacWithSHA384"],
        &["-v2", "aes-256-cbc", "-v2prf", "hmacWithSHA512"],
        &["-v2", "aes-128-cbc", "-saltlen", "32"],
    ];
    let mut random = Random::new();
    let mut opened = 0;
    for options in known {
        let pem = make(options);
        assert_eq!(der(&pem, "password").as_ref(), Ok(&plain), "{options:?}");
        assert!(der(&pem, "passwort").is_err(), "{options:?}");
        assert!(der(&pem, "").is_err(), "{options:?}");
        let whole = sd_crypto::pem::blocks(&pem).next().unwrap().data.unwrap();
        for _ in 0..rounds(30) {
            // Not where a damaged number of rounds would take hours.
            let mut damaged = whole.to_vec();
            let n = damaged.len();
            damaged[n - 1 - random.below(1200)] ^= 1 << random.below(8);
            let damaged = sd_crypto::pem::encode("ENCRYPTED PRIVATE KEY", &damaged);
            opened += usize::from(der(&damaged, "password").is_ok());
        }
    }
    // CBC does not notice what is wrong. Mostly the key makes no sense then.
    println!("{opened} damaged ones make sense");
    for options in [
        &["-v2", "sm4", "-v2prf", "hmacWithSM3"][..],
        &["-v2", "aria-256-cbc"],
    ] {
        assert!(der(&make(options), "password").is_err(), "{options:?}");
    }
}

/// Counts the cases, and collects where only one of them accepts something.
#[derive(Default)]
pub(super) struct Compared {
    count: Count,
    only_library: std::collections::BTreeMap<String, usize>,
    only_rust: Vec<String>,
}

impl Compared {
    pub(super) fn add<T: PartialEq + Debug>(
        &mut self,
        l: &Result<T>,
        r: &Result<T>,
        path: &str,
        whole: &[u8],
        der: &[u8],
    ) {
        let file = path.rsplit('/').next().unwrap();
        match (l, r) {
            (Ok(_), Err(e)) => {
                self.count.cases += 1;
                let what = if whole == der {
                    format!("whole: {e:?} {path}")
                } else {
                    format!("damaged: {e:?}")
                };
                *self.only_library.entry(what).or_default() += 1;
            }
            (Err(e), Ok(_)) => {
                self.count.cases += 1;
                self.only_rust
                    .push(format!("{e:?} {file} {}", difference(whole, der)));
            }
            _ => self.count.same(l, r, (file, difference(whole, der))),
        }
    }

    #[track_caller]
    pub(super) fn print(&self, what: &str) {
        let c = &self.count;
        println!(
            "{what}: {} cases, {} succeed in both, other errno: {:?}",
            c.cases, c.succeeded, c.other_errno
        );
        for (kind, n) in &self.only_library {
            println!("  {n:6} only the library accepts, {kind}");
        }
        for case in &self.only_rust {
            println!("  only we accept: {case}");
        }
        assert!(
            self.only_rust.is_empty(),
            "{what}: we accept more than the library"
        );
    }
}
