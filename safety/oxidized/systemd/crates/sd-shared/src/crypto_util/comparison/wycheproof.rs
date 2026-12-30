//! The vectors of Project Wycheproof, which are mostly about what should be refused. `$WYCHEPROOF` is the directory of its
//! JSON files.

use sd_basic::hexdecoct::unhexmem;
use sd_basic::json::Value;
use sd_crypto::digest::Digest;
use sd_crypto::ec::{Curve, EcPrivateKey};

use super::*;
use crate::crypto_util::RsaPadding;

fn directory() -> String {
    std::env::var("WYCHEPROOF").expect("$WYCHEPROOF is not set")
}

/// The cases of the files, each with its group.
fn cases(names: &[String]) -> Vec<(Value, Value)> {
    let directory = directory();
    let mut cases = Vec::new();
    for name in names {
        let text = std::fs::read_to_string(format!("{directory}/{name}_test.json")).unwrap();
        let mut file: Value = text.parse().unwrap();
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

    let mut v = Verdicts::default();
    for (file, digest, bits) in pbes2_files() {
        let name = format!("aes-{bits}-cbc");
        for (_, case) in cases(&[file.clone()]) {
            let of = |name: &str| hex(&case[name]);
            let (password, salt, iv, msg, ct) =
                (of("password"), of("salt"), of("iv"), of("msg"), of("ct"));
            let iterations = number(&case["iterationCount"]) as u32;
            let l = library::openssl_pbkdf2_hmac(digest, &password, &salt, iterations, bits / 8)
                .and_then(|k| library::openssl_decrypt(&name, &k, &iv, &ct));
            let r = rust::openssl_pbkdf2_hmac(digest, &password, &salt, iterations, bits / 8)
                .and_then(|k| rust::openssl_decrypt(&name, &k, &iv, &ct));
            v.add(
                &file,
                &case,
                l.is_ok_and(|p| p[..] == msg),
                r.is_ok_and(|p| p[..] == msg),
            );
        }
    }
    v.check("PBES2");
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
    std::path::Path::new(&format!("{}/{name}_test.json", directory())).exists()
}

/// The names of all signatures of a kind, with the names of their digests
fn signature_files(kinds: &[String]) -> Vec<(String, &'static str)> {
    let files = kinds.iter().flat_map(|k| digests(&format!("{k}_"), ""));
    files.filter(|(file, _)| exists(file)).collect()
}

fn ecdsa_files() -> Vec<(String, &'static str)> {
    let curves = CURVES.iter().map(|(c, _)| *c).chain(["secp192r1"]);
    signature_files(&curves.map(|c| format!("ecdsa_{c}")).collect::<Vec<_>>())
}

fn rsa_files() -> Vec<(String, &'static str)> {
    signature_files(&[2048, 3072, 4096, 8192].map(|bits| format!("rsa_signature_{bits}")))
}

/// Signatures with a salt that is as long as the digest. With `_params` the key says so as well.
const PSS_FILES: [&str; 13] = [
    "rsa_pss_2048_sha1_mgf1_20",
    "rsa_pss_2048_sha1_mgf1_20_params",
    "rsa_pss_2048_sha256_mgf1_32",
    "rsa_pss_2048_sha256_mgf1_32_params",
    "rsa_pss_2048_sha384_mgf1_48",
    "rsa_pss_2048_sha512_224_mgf1_28",
    "rsa_pss_2048_sha512_256_mgf1_32",
    "rsa_pss_3072_sha256_mgf1_32",
    "rsa_pss_3072_sha256_mgf1_32_params",
    "rsa_pss_4096_sha256_mgf1_32",
    "rsa_pss_4096_sha384_mgf1_48",
    "rsa_pss_4096_sha512_mgf1_64",
    "rsa_pss_4096_sha512_mgf1_64_params",
];

fn pbes2_files() -> Vec<(String, &'static str, usize)> {
    let digests = digests("pbes2_hmac", "").into_iter().take(5);
    let files = digests.flat_map(|(file, digest)| {
        [128, 192, 256].map(|bits| (format!("{file}_aes_{bits}"), digest, bits))
    });
    files.collect()
}

/// What the other files are about, by how they begin or end. None of it is a function of ours.
const OTHERS: [(&str, &[&str]); 9] = [
    (
        "other ciphers, and modes of ciphers",
        &[
            "a128cbc_",
            "a192cbc_",
            "a256cbc_",
            "aead_",
            "aegis",
            "aes_ccm",
            "aes_eax",
            "aes_ff1",
            "aes_gcm_siv",
            "aes_kwp",
            "aes_siv",
            "aes_wrap",
            "aria_ccm",
            "aria_gcm",
            "aria_kwp",
            "aria_wrap",
            "ascon",
            "camellia_ccm",
            "camellia_wrap",
            "chacha20",
            "morus",
            "seed_",
            "sm4_",
            "xchacha20",
        ],
    ),
    (
        "other MACs",
        &[
            "aes_cmac",
            "aes_gmac",
            "aria_cmac",
            "camellia_cmac",
            "kmac",
            "siphash",
            "vmac",
        ],
    ),
    (
        "other curves",
        &[
            "ec_prime_order_curves",
            "ecdh_brainpoolP224r1",
            "ecdh_brainpoolP320r1",
            "ecdh_brainpoolP512r1",
            "ecdh_secp256k1",
            "ecdh_sect",
            "ecdsa_brainpoolP224r1",
            "ecdsa_brainpoolP320r1",
            "ecdsa_brainpoolP512r1",
            "ecdsa_secp160",
            "ecdsa_secp192k1",
            "ecdsa_secp224k1",
            "ecdsa_secp256k1",
            "x25519",
            "x448",
        ],
    ),
    ("DSA, ML-DSA and ML-KEM", &["dsa_", "mldsa", "mlkem"]),
    (
        "decryption with a RSA key",
        &[
            "rsa_oaep",
            "rsa_three_primes_oaep",
            "rsa_pkcs1_2048",
            "rsa_pkcs1_3072",
            "rsa_pkcs1_4096",
        ],
    ),
    ("PSS with another salt or mask", &["rsa_pss"]),
    ("SHAKE", &["*_shake128", "*_shake256"]),
    (
        "keys and signatures in other formats, among them JSON",
        &["*_p1363", "*_webcrypto", "*_ecpoint", "json_web"],
    ),
    ("prime numbers", &["primality"]),
];

/// Whether every file that could be about us is used
#[test]
#[ignore = "needs $WYCHEPROOF"]
fn all_files() {
    let mut used = Vec::new();
    let names = |files: Vec<(String, _)>| files.into_iter().map(|(name, _)| name);
    used.extend(names(digests("hmac_", "")));
    used.extend(names(digests("hkdf_", "")).filter(|f| exists(f)));
    used.extend(names(digests("pbkdf2_hmac", "")).filter(|f| exists(f)));
    used.extend(names(ecdsa_files()));
    used.extend(names(rsa_files()));
    used.extend(pbes2_files().into_iter().map(|(name, ..)| name));
    used.extend(PSS_FILES.map(str::to_owned));
    used.extend(
        [
            "aes_cbc_pkcs5",
            "aria_cbc_pkcs5",
            "camellia_cbc_pkcs5",
            "aes_xts",
            "aes_gcm",
            "ed25519",
            "ed448",
        ]
        .map(str::to_owned),
    );
    used.extend([1024, 1536, 2048, 3072, 4096].map(|bits| format!("rsa_pkcs1_{bits}_sig_gen")));
    for (curve, _) in CURVES {
        used.extend(
            ["", "_pem"]
                .map(|e| format!("ecdh_{curve}{e}"))
                .into_iter()
                .filter(|f| exists(f)),
        );
    }

    let (mut files, mut all) = (0, 0);
    let mut others = std::collections::BTreeMap::<&str, (usize, usize)>::new();
    for e in std::fs::read_dir(directory()).unwrap() {
        let name = e.unwrap().file_name().into_string().unwrap();
        let Some(name) = name.strip_suffix("_test.json") else {
            continue;
        };
        let n = cases(&[name.to_owned()]).len();
        (files, all) = (files + 1, all + n);
        if let Some(i) = used.iter().position(|u| u == name) {
            used.swap_remove(i);
            let entry = others.entry("used").or_default();
            *entry = (entry.0 + 1, entry.1 + n);
            continue;
        }
        let is = |p: &str| {
            p.strip_prefix('*')
                .map_or(name.starts_with(p), |end| name.ends_with(end))
        };
        let why = OTHERS
            .iter()
            .find(|(_, patterns)| patterns.iter().any(|p| is(p)));
        let (why, _) = why.unwrap_or_else(|| panic!("nobody uses {name}"));
        let entry = others.entry(why).or_default();
        *entry = (entry.0 + 1, entry.1 + n);
    }
    println!("{files} files with {all} cases");
    for (why, (files, cases)) in &others {
        println!("{files:6} {cases:6} {why}");
    }
    assert!(used.is_empty(), "not there: {used:?}");
    assert_eq!((files, all, others["used"]), (336, 144_395, (117, 32_681)));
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
    for (what, files) in [("ECDSA", ecdsa_files()), ("RSA", rsa_files())] {
        let mut v = Verdicts::default();
        println!("{} files", files.len());
        for (file, digest) in files {
            verify(&mut v, &file, Some(digest));
        }
        v.check(what);
    }

    let mut v = Verdicts::default();
    for file in PSS_FILES {
        for (group, case) in cases(&[file.to_owned()]) {
            let digest = group["sha"].as_str().unwrap();
            assert_eq!(group["sha"], group["mgfSha"]);
            assert_eq!(
                library::openssl_digest_size(digest),
                Ok(number(&group["sLen"]))
            );
            let der = hex(&group["publicKeyDer"]);
            let (msg, sig) = (hex(&case["msg"]), hex(&case["sig"]));
            let l = library::openssl_pubkey_from_der(&der).and_then(|k| {
                library::digest_verify_full(Some(digest), &k, &sig, &msg, RsaPadding::Pss)
            });
            let r = rust::openssl_pubkey_from_der(&der).and_then(|k| {
                rust::digest_verify_full(Some(digest), &k, &sig, &msg, RsaPadding::Pss)
            });
            v.add(file, &case, l == Ok(true), r == Ok(true));
        }
    }
    v.check("RSA-PSS");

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

    let mut v = Verdicts::default();
    for (name, _) in CURVES {
        let file = format!("ecdh_{name}_pem");
        if !exists(&file) {
            continue;
        }
        for (_, case) in cases(&[file.clone()]) {
            let of = |name: &str| case[name].as_str().unwrap().as_bytes();
            let (public, private, shared) = (of("public"), of("private"), hex(&case["shared"]));
            let l = library::openssl_pubkey_from_pem(public)
                .and_then(|p| library::ecc_ecdh(&library::Pkey::from_pem(private)?.unwrap(), &p));
            let r = rust::openssl_pubkey_from_pem(public)
                .and_then(|p| rust::ecc_ecdh(&rust::Pkey::from_pem(private)?.unwrap(), &p));
            v.add(
                &file,
                &case,
                l.is_ok_and(|s| s[..] == shared),
                r.is_ok_and(|s| s[..] == shared),
            );
        }
    }
    v.check("ECDH, in PEM");
}
