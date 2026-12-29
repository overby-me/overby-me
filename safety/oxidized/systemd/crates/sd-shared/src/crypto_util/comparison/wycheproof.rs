//! The vectors of Project Wycheproof, which are mostly about what should be refused. `$WYCHEPROOF` is the directory of its
//! JSON files.

use sd_basic::hexdecoct::unhexmem;
use sd_crypto::digest::Digest;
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

/// Counts verdicts, and what became of the cases: `(library, rust)`.
#[derive(Default)]
struct Verdicts {
    valid: usize,
    invalid: usize,
    acceptable: usize,
    differences: Vec<String>,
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
            Verdict::Acceptable => library,
        };
        if library != wanted || rust != wanted {
            let (id, comment, flags) = (&case["tcId"], &case["comment"], &case["flags"]);
            self.differences.push(format!(
                "{name} {id} {comment} {flags}: {v:?}, library {library}, rust {rust}"
            ));
        }
    }

    /// `known` are the differences that we have an explanation for.
    #[track_caller]
    fn check(&self, what: &str, known: usize) {
        println!(
            "{what}: {} valid, {} invalid, {} acceptable",
            self.valid, self.invalid, self.acceptable
        );
        for d in &self.differences {
            println!("  {d}");
        }
        assert_eq!(self.differences.len(), known, "{what}");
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
    v.check("HMAC", 0);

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
    v.check("HKDF", 0);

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
    v.check("PBKDF2", 0);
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
    v.check("CBC", 0);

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
    v.check("XTS", 0);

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
    v.check("GCM", 0);
}
