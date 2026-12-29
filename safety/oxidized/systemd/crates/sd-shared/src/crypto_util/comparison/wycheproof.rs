//! The vectors of Project Wycheproof, which are mostly about what should be refused. `$WYCHEPROOF` is the directory of its
//! JSON files.

use sd_basic::hexdecoct::unhexmem;
use sd_crypto::digest::Digest;
use sd_crypto::ec::{Curve, EcPrivateKey};
use serde_json::Value;

use super::*;

/// The cases of the files, each with its group. The names have `{}` for the digests, in lowercase.
fn cases(names: &[String]) -> Vec<(Value, Value)> {
    let directory = std::env::var("WYCHEPROOF").expect("$WYCHEPROOF is not set");
    let mut cases = Vec::new();
    for name in names {
        let text = std::fs::read_to_string(format!("{directory}/{name}_test.json")).unwrap();
        let mut file: Value = serde_json::from_str(&text).unwrap();
        for mut group in std::mem::take(file["testGroups"].as_array_mut().unwrap()) {
            for case in std::mem::take(group["tests"].as_array_mut().unwrap()) {
                cases.push((group.clone(), case));
            }
        }
    }
    cases
}

fn hex(v: &Value) -> Vec<u8> {
    unhexmem(v.as_str().unwrap()).unwrap()
}

fn number(v: &Value) -> usize {
    v.as_u64().unwrap() as usize
}

/// What the vector wants to happen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Valid,
    Invalid,
    /// Whoever implements it may choose.
    Acceptable,
}

fn verdict(case: &Value) -> Verdict {
    match case["result"].as_str().unwrap() {
        "valid" => Verdict::Valid,
        "invalid" => Verdict::Invalid,
        "acceptable" => Verdict::Acceptable,
        other => panic!("{other}"),
    }
}

/// Counts the verdicts, and collects where one of the two comes to another one.
#[derive(Default)]
struct Verdicts {
    valid: usize,
    invalid: usize,
    acceptable: usize,
    wrong: Vec<String>,
    wrong_in_library: Vec<String>,
}

impl Verdicts {
    fn add(&mut self, name: &str, case: &Value, library: bool, rust: bool) {
        let v = verdict(case);
        match v {
            Verdict::Valid => self.valid += 1,
            Verdict::Invalid => self.invalid += 1,
            Verdict::Acceptable => self.acceptable += 1,
        }
        let wanted = match v {
            Verdict::Valid => true,
            Verdict::Invalid => false,
            // Being stricter is fine.
            Verdict::Acceptable => library && rust,
        };
        let (id, comment, flags) = (&case["tcId"], &case["comment"], &case["flags"]);
        let what = format!("{name} {id} {comment} {flags}: {v:?}");
        if rust != wanted {
            self.wrong.push(what);
        } else if library != wanted && v != Verdict::Acceptable {
            self.wrong_in_library.push(what);
        }
    }

    #[track_caller]
    fn check(&self, what: &str) {
        println!(
            "{what}: {} valid, {} invalid, {} acceptable, {} of them wrong in the library",
            self.valid,
            self.invalid,
            self.acceptable,
            self.wrong_in_library.len()
        );
        for w in &self.wrong_in_library {
            println!("  wrong in the library: {w}");
        }
        assert!(self.wrong.is_empty(), "{what}: {:#?}", self.wrong);
    }
}

/// "sha256" of "SHA-256", as in the names of files
fn digests(prefix: &str, suffix: &str) -> Vec<(String, &'static str)> {
    [
        "sha1",
        "sha224",
        "sha256",
        "sha384",
        "sha512",
        "sha512_224",
        "sha512_256",
        "sha3_224",
        "sha3_256",
        "sha3_384",
        "sha3_512",
        "",
        "sm3",
    ]
    .into_iter()
    .zip(Digest::ALL)
    .filter(|(name, _)| !name.is_empty())
    .map(|(name, d)| (format!("{prefix}{name}{suffix}"), d.names()[0]))
    .collect()
}

#[test]
#[ignore = "needs $WYCHEPROOF and libcrypto"]
fn macs_and_key_derivation() {
    need_library();
    let mut v = Verdicts::default();
    for (file, digest) in digests("hmac_", "") {
        for (group, case) in cases(&[file.clone()]) {
            let (key, msg, tag) = (hex(&case["key"]), hex(&case["msg"]), hex(&case["tag"]));
            assert_eq!(number(&group["tagSize"]), tag.len() * 8);
            let right = |mac: Result<_>| {
                mac.is_ok_and(|m: sd_basic::memory_util::Erased| m[..tag.len()] == tag)
            };
            let l = right(library::openssl_hmac(digest, &key, &msg));
            v.add(
                &file,
                &case,
                l,
                right(rust::openssl_hmac(digest, &key, &msg)),
            );
        }
    }
    v.check("HMAC");

    let mut v = Verdicts::default();
    for (file, digest) in digests("hkdf_", "") {
        if !matches!(digest, "SHA1" | "SHA2-256" | "SHA2-384" | "SHA2-512") {
            continue;
        }
        for (_, case) in cases(&[file.clone()]) {
            let (ikm, salt, info) = (hex(&case["ikm"]), hex(&case["salt"]), hex(&case["info"]));
            let (size, okm) = (number(&case["size"]), hex(&case["okm"]));
            let l = library::kdf_hkdf_derive(digest, &ikm, &salt, &info, size);
            let r = rust::kdf_hkdf_derive(digest, &ikm, &salt, &info, size);
            v.add(
                &file,
                &case,
                l.is_ok_and(|k| k[..] == okm),
                r.is_ok_and(|k| k[..] == okm),
            );
        }
    }
    v.check("HKDF");

    let mut v = Verdicts::default();
    for (file, digest) in digests("pbkdf2_hmac", "").into_iter().take(5) {
        for (_, case) in cases(&[file.clone()]) {
            let (password, salt, dk) =
                (hex(&case["password"]), hex(&case["salt"]), hex(&case["dk"]));
            let (iterations, size) = (
                number(&case["iterationCount"]) as u32,
                number(&case["dkLen"]),
            );
            let l = library::openssl_pbkdf2_hmac(digest, &password, &salt, iterations, size);
            let r = rust::openssl_pbkdf2_hmac(digest, &password, &salt, iterations, size);
            v.add(
                &file,
                &case,
                l.is_ok_and(|k| k[..] == dk),
                r.is_ok_and(|k| k[..] == dk),
            );
        }
    }
    v.check("PBKDF2");
}

#[test]
#[ignore = "needs $WYCHEPROOF and libcrypto"]
fn ciphers() {
    need_library();
    let mut v = Verdicts::default();
    for (file, algorithm, mode) in [
        ("aes_cbc_pkcs5", "aes", "cbc"),
        ("aria_cbc_pkcs5", "aria", "cbc"),
        ("camellia_cbc_pkcs5", "camellia", "cbc"),
    ] {
        for (group, case) in cases(&[file.to_owned()]) {
            let name = format!("{algorithm}-{}-{mode}", group["keySize"]);
            let (key, iv, msg, ct) = (
                hex(&case["key"]),
                hex(&case["iv"]),
                hex(&case["msg"]),
                hex(&case["ct"]),
            );
            let l = library::openssl_decrypt(&name, &key, &iv, &ct).is_ok_and(|p| p[..] == msg);
            let r = rust::openssl_decrypt(&name, &key, &iv, &ct).is_ok_and(|p| p[..] == msg);
            v.add(file, &case, l, r);
            if verdict(&case) == Verdict::Valid {
                assert_eq!(rust::openssl_encrypt(&name, &key, &iv, &msg), Ok(ct));
            }
        }
    }
    v.check("CBC");

    // The initialization vector is the number of the sector in 8 bytes.
    let mut v = Verdicts::default();
    for (group, case) in cases(&["aes_xts".to_owned()]) {
        let name = format!("aes-{}-xts", number(&group["keySize"]) / 2);
        let (key, mut iv, msg, ct) = (
            hex(&case["key"]),
            hex(&case["iv"]),
            hex(&case["msg"]),
            hex(&case["ct"]),
        );
        iv.resize(16, 0);
        if rust::openssl_cipher_lengths(&name).is_err() {
            assert!(library::openssl_cipher_lengths(&name).is_err(), "{name}");
            continue;
        }
        let l = library::openssl_encrypt(&name, &key, &iv, &msg) == Ok(ct.clone());
        v.add(
            "aes_xts",
            &case,
            l,
            rust::openssl_encrypt(&name, &key, &iv, &msg) == Ok(ct),
        );
    }
    v.check("XTS");

    let mut v = Verdicts::default();
    for (group, case) in cases(&["aes_gcm".to_owned()]) {
        // systemd only has nonces of 12 bytes and nothing in addition.
        if number(&group["ivSize"]) != 96 || case["aad"] != "" {
            continue;
        }
        let name = format!("aes-{}-gcm", group["keySize"]);
        let (key, iv, msg) = (hex(&case["key"]), hex(&case["iv"]), hex(&case["msg"]));
        let (ct, tag) = (hex(&case["ct"]), hex(&case["tag"]));
        let right = |o: Result<Option<sd_basic::memory_util::Erased>>| {
            o.is_ok_and(|o| o.is_some_and(|p| p[..] == msg))
        };
        let l = right(library::openssl_aead_decrypt(&name, &key, &iv, &ct, &tag));
        v.add(
            "aes_gcm",
            &case,
            l,
            right(rust::openssl_aead_decrypt(&name, &key, &iv, &ct, &tag)),
        );
    }
    v.check("GCM");
}

/// "secp256r1" of a file, and the curve
const CURVES: [(&str, Curve); 6] = [
    ("secp224r1", Curve::P224),
    ("secp256r1", Curve::P256),
    ("secp384r1", Curve::P384),
    ("secp521r1", Curve::P521),
    ("brainpoolP256r1", Curve::BrainpoolP256r1),
    ("brainpoolP384r1", Curve::BrainpoolP384r1),
];

fn exists(name: &str) -> bool {
    let directory = std::env::var("WYCHEPROOF").expect("$WYCHEPROOF is not set");
    std::path::Path::new(&format!("{directory}/{name}_test.json")).exists()
}

#[test]
#[ignore = "needs $WYCHEPROOF and libcrypto"]
fn signatures() {
    need_library();
    let verify = |v: &mut Verdicts, file: &str, digest: Option<&str>| {
        for (group, case) in cases(&[file.to_owned()]) {
            let der = hex(&group["publicKeyDer"]);
            let (msg, sig) = (hex(&case["msg"]), hex(&case["sig"]));
            let l = library::openssl_pubkey_from_der(&der)
                .and_then(|k| library::digest_verify(digest, &k, &sig, &msg));
            let r = rust::openssl_pubkey_from_der(&der)
                .and_then(|k| rust::digest_verify(digest, &k, &sig, &msg));
            v.add(file, &case, l == Ok(true), r == Ok(true));
        }
    };
    let mut files = 0;
    let mut v = Verdicts::default();
    for (curve, _) in CURVES {
        for (file, digest) in digests(&format!("ecdsa_{curve}_"), "") {
            if exists(&file) {
                files += 1;
                verify(&mut v, &file, Some(digest));
            }
        }
    }
    println!("{files} files");
    v.check("ECDSA");

    let (mut files, mut v) = (0, Verdicts::default());
    for bits in [2048, 3072, 4096, 8192] {
        for (file, digest) in digests(&format!("rsa_signature_{bits}_"), "") {
            if exists(&file) {
                files += 1;
                verify(&mut v, &file, Some(digest));
            }
        }
    }
    println!("{files} files");
    v.check("RSA");

    let mut v = Verdicts::default();
    verify(&mut v, "ed25519", None);
    v.check("Ed25519");
    let mut v = Verdicts::default();
    verify(&mut v, "ed448", None);
    v.check("Ed448");

    // Signatures to be made, which are always the same with PKCS#1 v1.5
    let (mut n, mut unbalanced) = (0, 0);
    for bits in [1024, 1536, 2048, 3072, 4096] {
        for (group, case) in cases(&[format!("rsa_pkcs1_{bits}_sig_gen")]) {
            let pem = group["privateKeyPem"].as_str().unwrap();
            // The crate wants primes of the same size, which all keys have but these.
            let Some(key) = rust::Pkey::from_pem(pem.as_bytes()).unwrap() else {
                unbalanced += 1;
                continue;
            };
            let digest = group["sha"].as_str().unwrap();
            let sig = rust::digest_and_sign(Some(digest), &key, &hex(&case["msg"])).unwrap();
            assert_eq!(sig, hex(&case["sig"]), "{bits} {digest} {}", case["tcId"]);
            n += 1;
        }
    }
    println!(
        "{n} RSA signatures are the ones that they should be, {unbalanced} are with keys that we refuse"
    );
    assert!(n > 3 * unbalanced);
}

#[test]
#[ignore = "needs $WYCHEPROOF and libcrypto"]
fn ecdh() {
    need_library();
    let mut v = Verdicts::default();
    for (name, curve) in CURVES {
        let file = format!("ecdh_{name}");
        for (_, case) in cases(&[file.clone()]) {
            let (public, shared) = (hex(&case["public"]), hex(&case["shared"]));
            // The number is signed.
            let private = EcPrivateKey::from_secret(curve, &hex(&case["private"])).unwrap();
            let pem = sd_crypto::key::PrivateKey::Ec(private).to_pem().unwrap();
            let l = library::openssl_pubkey_from_der(&public)
                .and_then(|p| library::ecc_ecdh(&library::Pkey::from_pem(&pem)?.unwrap(), &p));
            let r = rust::openssl_pubkey_from_der(&public)
                .and_then(|p| rust::ecc_ecdh(&rust::Pkey::from_pem(&pem)?.unwrap(), &p));
            v.add(
                &file,
                &case,
                l.is_ok_and(|s| s[..] == shared),
                r.is_ok_and(|s| s[..] == shared),
            );
        }
    }
    v.check("ECDH");
}
