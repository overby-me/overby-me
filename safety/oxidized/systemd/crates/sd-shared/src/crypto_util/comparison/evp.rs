//! The vectors of OpenSSL's `test_evp`: `$OPENSSL_TESTS` is the directory `test` of its sources. A file has stanzas of `NAME = VALUE`, the
//! first of which says what to do, and keys in between, which later stanzas name.

use std::collections::BTreeMap;

use sd_basic::hexdecoct::unhexmem;
use sd_basic::memory_util::Erased;

use super::*;
use crate::crypto_util::{Argon2IdParameters, EVP_PKEY_EC, EVP_PKEY_RSA, RsaPadding};

type Stanza = Vec<(String, String)>;

/// What comes first, but is not what to do
const CONDITIONS: [&str; 4] = ["Availablein", "FIPSversion", "Unapproved", "Securitycheck"];
const KEYS: [&str; 5] = [
    "PrivateKey",
    "PublicKey",
    "PrivateKeyRaw",
    "PublicKeyRaw",
    "ParamKey",
];

fn stanzas(text: &str) -> Vec<Stanza> {
    let mut all = vec![Stanza::new()];
    let mut in_pem = false;
    for line in text.lines() {
        let current = all.last_mut().unwrap();
        in_pem |= line.starts_with("-----BEGIN");
        if in_pem {
            let (_, value) = current.last_mut().unwrap();
            value.push('\n');
            value.push_str(line);
            in_pem = !line.starts_with("-----END");
        } else if line.trim().is_empty() {
            all.push(Stanza::new());
        } else if !line.starts_with('#') {
            let (name, value) = line.split_once('=').unwrap_or((line, ""));
            current.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    all.retain(|s| !s.is_empty() && s[0].0 != "Title");
    all
}

/// Hexadecimal, or text in quotes
fn bytes(value: &str) -> Vec<u8> {
    match value.strip_prefix('"') {
        Some(text) => text
            .strip_suffix('"')
            .unwrap()
            .replace("\\n", "\n")
            .into_bytes(),
        None if value == "NULL" => Vec::new(),
        None => unhexmem(value).unwrap_or_else(|e| panic!("{e}: {value}")),
    }
}

/// Of a bare key in PEM, which only our two backends want: what comes before the bytes in DER is always the same.
fn pem_of_raw(kind: &str, bytes: &[u8], is_private: bool) -> Option<String> {
    let before = match (kind, is_private) {
        ("ED25519", true) => "302e020100300506032b657004220420",
        ("ED25519", false) => "302a300506032b6570032100",
        ("ED448", true) => "3047020100300506032b6571043b0439",
        ("ED448", false) => "3043300506032b6571033a00",
        _ => return None,
    };
    let der = [&unhexmem(before).unwrap(), bytes].concat();
    let label = if is_private {
        "PRIVATE KEY"
    } else {
        "PUBLIC KEY"
    };
    let pem = sd_crypto::pem::encode(label, &der);
    Some(String::from_utf8(pem.to_vec()).unwrap())
}

/// The keys of one file in PEM
#[derive(Default)]
struct Keys {
    private: BTreeMap<String, String>,
    public: BTreeMap<String, String>,
}

impl Keys {
    fn add(&mut self, stanza: &Stanza) {
        let (what, value) = &stanza[0];
        let is_private = what.starts_with("Private");
        let (name, pem) = if what.ends_with("Raw") {
            let mut parts = value.splitn(3, ':');
            let mut next = || parts.next().unwrap();
            let (name, kind) = (next(), next().to_uppercase());
            let key = unhexmem(next()).unwrap_or_default();
            (name, pem_of_raw(&kind, &key, is_private))
        } else {
            let (name, pem) = value.split_once('\n').unwrap_or((value, ""));
            (name.trim(), Some(pem.to_owned()))
        };
        let of = if is_private {
            &mut self.private
        } else {
            &mut self.public
        };
        of.insert(name.to_owned(), pem.unwrap_or_default());
    }
}

/// How one backend does it: the functions have the same names, but other types.
trait Backend {
    type Key;

    fn private(pem: &str) -> Option<Self::Key>;
    fn public(pem: &str) -> Option<Self::Key>;
    fn public_of(key: &Self::Key) -> Self::Key;
    fn is_same(a: &Self::Key, b: &Self::Key) -> bool;
    fn sign(digest: Option<&str>, key: &Self::Key, data: &[u8], p: RsaPadding) -> Result<Vec<u8>>;
    fn verify(
        digest: Option<&str>,
        key: &Self::Key,
        signature: &[u8],
        data: &[u8],
        p: RsaPadding,
    ) -> Result<bool>;
    fn ecdh(private: &Self::Key, public: &Self::Key) -> Result<Erased>;
    fn digest(name: &str, data: &[u8]) -> Result<Vec<u8>>;
    fn hmac(name: &str, key: &[u8], data: &[u8]) -> Result<Erased>;
    fn hkdf(name: &str, key: &[u8], salt: &[u8], info: &[u8], size: usize) -> Result<Erased>;
    fn pbkdf2(name: &str, key: &[u8], salt: &[u8], iterations: u32, size: usize) -> Result<Erased>;
    fn argon2id(key: &[u8], salt: &[u8], p: &Argon2IdParameters, size: usize) -> Result<Erased>;
    fn encrypt(name: &str, key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>>;
    fn decrypt(name: &str, key: &[u8], iv: &[u8], data: &[u8]) -> Result<Erased>;
    fn seal(name: &str, key: &[u8], iv: &[u8], data: &[u8], tag: &mut [u8]) -> Result<Vec<u8>>;
    fn open(name: &str, key: &[u8], iv: &[u8], data: &[u8], tag: &[u8]) -> Result<Option<Erased>>;
}

macro_rules! backend {
    ($Name:ident, $of:ident) => {
        struct $Name;

        impl Backend for $Name {
            type Key = $of::Pkey;

            fn private(pem: &str) -> Option<Self::Key> {
                $of::Pkey::from_pem(pem.as_bytes()).ok()?
            }
            fn public(pem: &str) -> Option<Self::Key> {
                $of::openssl_pubkey_from_pem(pem.as_bytes()).ok()
            }
            fn public_of(key: &Self::Key) -> Self::Key {
                $of::openssl_extract_public_key(key).unwrap()
            }
            fn is_same(a: &Self::Key, b: &Self::Key) -> bool {
                $of::evp_pkey_eq(a, b)
            }
            fn sign(
                digest: Option<&str>,
                key: &Self::Key,
                data: &[u8],
                p: RsaPadding,
            ) -> Result<Vec<u8>> {
                $of::digest_and_sign_full(digest, key, data, p)
            }
            fn verify(
                digest: Option<&str>,
                key: &Self::Key,
                signature: &[u8],
                data: &[u8],
                p: RsaPadding,
            ) -> Result<bool> {
                $of::digest_verify_full(digest, key, signature, data, p)
            }
            fn ecdh(private: &Self::Key, public: &Self::Key) -> Result<Erased> {
                $of::ecc_ecdh(private, public)
            }
            fn digest(name: &str, data: &[u8]) -> Result<Vec<u8>> {
                $of::openssl_digest(name, data)
            }
            fn hmac(name: &str, key: &[u8], data: &[u8]) -> Result<Erased> {
                $of::openssl_hmac(name, key, data)
            }
            fn hkdf(
                name: &str,
                key: &[u8],
                salt: &[u8],
                info: &[u8],
                size: usize,
            ) -> Result<Erased> {
                $of::kdf_hkdf_derive(name, key, salt, info, size)
            }
            fn pbkdf2(
                name: &str,
                key: &[u8],
                salt: &[u8],
                iterations: u32,
                size: usize,
            ) -> Result<Erased> {
                $of::openssl_pbkdf2_hmac(name, key, salt, iterations, size)
            }
            fn argon2id(
                key: &[u8],
                salt: &[u8],
                p: &Argon2IdParameters,
                size: usize,
            ) -> Result<Erased> {
                $of::kdf_argon2id_derive(key, salt, p, size)
            }
            fn encrypt(name: &str, key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>> {
                $of::openssl_encrypt(name, key, iv, data)
            }
            fn decrypt(name: &str, key: &[u8], iv: &[u8], data: &[u8]) -> Result<Erased> {
                $of::openssl_decrypt(name, key, iv, data)
            }
            fn seal(
                name: &str,
                key: &[u8],
                iv: &[u8],
                data: &[u8],
                tag: &mut [u8],
            ) -> Result<Vec<u8>> {
                $of::openssl_aead_encrypt(name, key, iv, data, tag)
            }
            fn open(
                name: &str,
                key: &[u8],
                iv: &[u8],
                data: &[u8],
                tag: &[u8],
            ) -> Result<Option<Erased>> {
                $of::openssl_aead_decrypt(name, key, iv, data, tag)
            }
        }
    };
}

backend!(Library, library);
backend!(Rust, rust);

/// Why a case is not about us
type Other = &'static str;

/// One stanza with something to do
struct Case<'a> {
    what: &'a str,
    value: &'a str,
    rest: BTreeMap<&'a str, &'a str>,
    /// In pieces, each of which comes that many times
    input: Vec<(&'a str, usize)>,
    /// `NAME:VALUE` of what sets a parameter
    parameters: BTreeMap<&'a str, &'a str>,
}

impl<'a> Case<'a> {
    fn new(stanza: &'a Stanza) -> Self {
        let first = stanza
            .iter()
            .position(|(name, _)| !CONDITIONS.contains(&&name[..]));
        let (what, value) = &stanza[first.unwrap()];
        let (mut rest, mut parameters) = (BTreeMap::new(), BTreeMap::new());
        let mut input = Vec::new();
        for (name, value) in stanza {
            if name.starts_with("Ctrl") {
                let (name, value) = value.split_once(':').unwrap_or((value, ""));
                parameters.insert(name, value);
            } else if name == "Input" {
                input.push((&value[..], 1));
            } else if name == "Count" || name == "Ncopy" {
                input.last_mut().unwrap().1 *= value.parse::<usize>().unwrap();
            } else {
                rest.insert(&name[..], &value[..]);
            }
        }
        Self {
            what,
            value,
            rest,
            input,
            parameters,
        }
    }

    fn get(&self, name: &str) -> &'a str {
        self.rest.get(name).copied().unwrap_or_default()
    }

    fn bytes(&self, name: &str) -> Vec<u8> {
        bytes(self.get(name))
    }

    fn input(&self) -> Vec<u8> {
        let pieces = self.input.iter();
        pieces.flat_map(|(i, n)| bytes(i).repeat(*n)).collect()
    }

    /// As text, or in hexadecimal with another name
    fn parameter(&self, name: &str) -> Vec<u8> {
        let hex = format!("hex{name}");
        match self.parameters.get(&hex[..]) {
            Some(v) => unhexmem(v).unwrap(),
            None => self
                .parameters
                .get(name)
                .copied()
                .unwrap_or_default()
                .into(),
        }
    }

    fn number(&self, name: &str) -> u32 {
        self.parameters.get(name).map_or(0, |v| v.parse().unwrap())
    }

    fn is_good(&self) -> bool {
        !self.rest.contains_key("Result")
    }

    fn run<B: Backend>(&self, keys: &Keys) -> std::result::Result<bool, Other> {
        let wanted = self.bytes_or_empty("Output");
        let is = |r: Result<bool>| Ok((r == Ok(true)) == self.is_good());
        match self.what {
            "Digest" => {
                digest_of(self.value)?;
                is(B::digest(self.value, &self.input()).map(|d| d == wanted))
            }
            "MAC" if self.value == "HMAC" => {
                let name = self.get("Algorithm");
                digest_of(name)?;
                is(B::hmac(name, &self.bytes("Key"), &self.input()).map(|m| m[..] == wanted))
            }
            "KDF" | "PKEYKDF" if self.value.starts_with("HKDF") => {
                let name = self.value.strip_prefix("HKDF-");
                let name = name
                    .or(self.parameters.get("digest").copied())
                    .or(self.parameters.get("md").copied());
                let mode = self.parameters.get("mode").copied();
                if mode.is_some_and(|m| m != "EXTRACT_AND_EXPAND") {
                    return Err("one of the two steps of HKDF");
                }
                let name =
                    name.ok_or("parameters that are missing, or that our functions do not have")?;
                digest_of(name)?;
                let key = self.parameters.get("hexkey").copied().unwrap_or_default();
                let (key, size) = (unhexmem(key).unwrap(), wanted.len());
                if key.is_empty() || size == 0 {
                    return Err("parameters that are missing, or that our functions do not have");
                }
                let (salt, info) = (self.parameter("salt"), self.parameter("info"));
                is(B::hkdf(name, &key, &salt, &info, size).map(|k| k[..] == wanted))
            }
            "KDF" if self.value == "PBKDF2" => {
                let name = self.parameters["digest"];
                digest_of(name)?;
                let (iterations, size) = (self.number("iter"), wanted.len());
                if iterations == 0 || size == 0 {
                    return Err("limits that PKCS5_PBKDF2_HMAC() does not have");
                }
                is(B::pbkdf2(
                    name,
                    &self.parameter("pass"),
                    &self.parameter("salt"),
                    iterations,
                    size,
                )
                .map(|k| k[..] == wanted))
            }
            "PBE" if self.value == "pbkdf2" => {
                let (name, wanted) = (self.get("MD"), self.bytes("Key"));
                digest_of(name)?;
                let iterations = self.get("iter").parse().unwrap();
                is(B::pbkdf2(
                    name,
                    &self.bytes("Password"),
                    &self.bytes("Salt"),
                    iterations,
                    wanted.len(),
                )
                .map(|k| k[..] == wanted))
            }
            "KDF" if self.value == "ARGON2ID" => {
                if self.parameters.contains_key("hexsecret")
                    || self.parameters.contains_key("hexad")
                {
                    return Err("parameters that are missing, or that our functions do not have");
                }
                let p = Argon2IdParameters {
                    memcost_bytes: u64::from(self.number("memcost")) * 1024,
                    iterations: self.number("iter"),
                    lanes: self.number("lanes"),
                };
                is(B::argon2id(
                    &self.parameter("pass"),
                    &self.parameter("salt"),
                    &p,
                    wanted.len(),
                )
                .map(|k| k[..] == wanted))
            }
            "Cipher" => self.cipher::<B>(),
            "PrivPubKeyPair" => {
                let (private, public) = self.value.split_once(':').unwrap();
                let (private, public) = (
                    private_key::<B>(keys, private)?,
                    public_key::<B>(keys, public)?,
                );
                is(Ok(B::is_same(&B::public_of(&private), &public)))
            }
            "Derive" => {
                let private = private_key::<B>(keys, self.value)?;
                let public = public_key::<B>(keys, self.get("PeerKey"))?;
                if self.parameters.contains_key("kdf-type") {
                    return Err("parameters that are missing, or that our functions do not have");
                }
                let wanted = self.bytes("SharedSecret");
                is(B::ecdh(&private, &public).map(|s| s[..] == wanted))
            }
            "DigestSign" | "OneShotDigestSign" | "DigestVerify" | "OneShotDigestVerify" => {
                self.signature::<B>(keys, &wanted)
            }
            "Sign" | "Verify" | "VerifyRecover" => {
                Err("signatures of a digest that somebody else has made")
            }
            "Decrypt" => Err("decryption with a private key, which tokens and TPMs do"),
            "KeyGen" | "KeyFromData" => Err("new keys, and keys from numbers"),
            "Sign-Message" | "Verify-Message" | "Verify-Message-Public" => {
                Err("signatures with ML-DSA, SLH-DSA and LMS")
            }
            "Kem" => Err("key encapsulation"),
            "RAND" => Err("random numbers"),
            "Encoding" => Err("Base64, which has other tests"),
            "MAC" => Err("other MACs than HMAC"),
            "KDF" | "PKEYKDF" | "PBE" => Err("other key derivation functions"),
            other => panic!("{other}"),
        }
    }

    fn bytes_or_empty(&self, name: &str) -> Vec<u8> {
        self.rest.get(name).map(|v| bytes(v)).unwrap_or_default()
    }

    fn cipher<B: Backend>(&self) -> std::result::Result<bool, Other> {
        let (key_length, iv_length) = rust::openssl_cipher_lengths(self.value)
            .map_err(|_e| "ciphers that systemd does not use")?;
        let (key, iv) = (self.bytes("Key"), self.bytes("IV"));
        let (plain, cipher) = (
            self.bytes_or_empty("Plaintext"),
            self.bytes_or_empty("Ciphertext"),
        );
        let operation = self.get("Operation");
        let ends_with = |mode| self.value.to_lowercase().ends_with(mode);
        let (is_gcm, is_cbc) = (ends_with("-gcm"), ends_with("-cbc"));
        if self.rest.contains_key("XTSStandard") {
            return Err("parameters that are missing, or that our functions do not have");
        }
        if is_gcm
            && (!self.get("AAD").is_empty()
                || iv.len() != iv_length
                || self.bytes_or_empty("Tag").len() != 16)
        {
            return Err("GCM with more data, another nonce or another tag than systemd has");
        }
        if key.len() != key_length || iv.len() != iv_length {
            return Err("a key or initialization vector of a wrong length");
        }

        let mut right = true;
        if operation != "DECRYPT" || is_cbc {
            let r = if is_gcm {
                let mut tag = [0; 16];
                B::seal(self.value, &key, &iv, &plain, &mut tag)
                    .map(|c| c == cipher && tag[..] == self.bytes("Tag"))
            } else {
                // OpenSSL's test switches padding off. A block of that comes at the end here.
                B::encrypt(self.value, &key, &iv, &plain).map(|c| {
                    c.starts_with(&cipher)
                        && B::decrypt(self.value, &key, &iv, &c).is_ok_and(|p| p[..] == plain)
                })
            };
            right &= (r == Ok(true)) == self.is_good();
        }
        if operation != "ENCRYPT" && !is_cbc {
            let r = if is_gcm {
                B::open(self.value, &key, &iv, &cipher, &self.bytes("Tag"))
                    .map(|p| p.is_some_and(|p| p[..] == plain))
            } else {
                B::decrypt(self.value, &key, &iv, &cipher).map(|p| p[..] == plain)
            };
            right &= (r == Ok(true)) == self.is_good();
        }
        Ok(right)
    }

    fn signature<B: Backend>(
        &self,
        keys: &Keys,
        wanted: &[u8],
    ) -> std::result::Result<bool, Other> {
        let digest = Some(self.value).filter(|d| *d != "NULL");
        if self.parameters.contains_key("instance")
            || self.parameters.contains_key("hexcontext-string")
        {
            return Err("EdDSA with a context, or of a digest");
        }
        let padding = match self.parameters.get("rsa_padding_mode").copied() {
            None | Some("pkcs1") => RsaPadding::Pkcs1,
            Some("pss") => RsaPadding::Pss,
            Some(_) => return Err("other paddings of RSA"),
        };
        if self.parameters.contains_key("rsa_pss_saltlen")
            || self.parameters.contains_key("rsa_mgf1_md")
        {
            return Err("PSS with another salt or mask than systemd has");
        }
        let (key, input) = (self.get("Key"), self.input());
        let is = |r: Result<bool>| Ok((r == Ok(true)) == self.is_good());
        if self.what.ends_with("Verify") {
            let public = match public_key::<B>(keys, key) {
                Ok(k) => k,
                Err(why) => B::public_of(&private_key::<B>(keys, key).map_err(|_| why)?),
            };
            if let Some(d) = digest {
                digest_of(d)?;
            }
            return is(B::verify(digest, &public, wanted, &input, padding));
        }
        let private = private_key::<B>(keys, key)?;
        if let Some(d) = digest {
            digest_of(d)?;
        }
        let made = B::sign(digest, &private, &input, padding);
        // Those with a random number in them are not the same again.
        let is_same = made.as_ref().is_ok_and(|s| s[..] == *wanted);
        let verified =
            made.and_then(|s| B::verify(digest, &B::public_of(&private), &s, &input, padding));
        let pem = &keys.private[key];
        let k = library::Pkey::from_pem(pem.as_bytes()).unwrap().unwrap();
        if k.base_id() == EVP_PKEY_EC || padding == RsaPadding::Pss {
            Ok((verified == Ok(true))
                == (self.is_good() || self.get("Result") == "SIGNATURE_MISMATCH"))
        } else {
            is(verified.map(|v| v && is_same))
        }
    }
}

fn digest_of(name: &str) -> std::result::Result<(), Other> {
    rust::openssl_digest_size(name)
        .map(drop)
        .map_err(|_e| "digests that systemd does not use")
}

/// By OpenSSL a key that we have to know: RSA, one of our curves, or EdDSA
fn is_ours(key: &library::Pkey) -> bool {
    const ED25519: i32 = 1087;
    const ED448: i32 = 1088;
    const RSA_PSS: i32 = 912;
    const CURVES: [i32; 9] = [409, 713, 415, 715, 716, 927, 928, 931, 932];
    match key.base_id() {
        EVP_PKEY_RSA | RSA_PSS | ED25519 | ED448 => true,
        EVP_PKEY_EC => {
            library::ecc_pkey_to_curve_x_y(key).is_ok_and(|(id, _, _)| CURVES.contains(&id))
        }
        _ => false,
    }
}

/// Where ours does not do what OpenSSL does, by file and number
const JUDGED: [(&str, &[&str]); 2] = [
    (
        "p192 has no signatures. Nobody has that curve but old tokens, which sign themselves.",
        &["evppkey_ecdsa_rfc6979 "],
    ),
    (
        "The key may only sign with a negative length of the salt. OpenSSL reads it, and refuses to use it.",
        &["evppkey_rsa_common 107:"],
    ),
];

const OTHER_KEYS: Other = "other kinds of keys and curves";
const REFUSED: Other = "keys of our kinds that ours refuses";

fn private_key<B: Backend>(keys: &Keys, name: &str) -> std::result::Result<B::Key, Other> {
    let pem = keys.private.get(name).ok_or(OTHER_KEYS)?;
    let key = library::Pkey::from_pem(pem.as_bytes()).unwrap();
    key.filter(is_ours).ok_or(OTHER_KEYS)?;
    B::private(pem).ok_or(REFUSED)
}

fn public_key<B: Backend>(keys: &Keys, name: &str) -> std::result::Result<B::Key, Other> {
    let pem = keys.public.get(name).ok_or(OTHER_KEYS)?;
    let key = library::openssl_pubkey_from_pem(pem.as_bytes()).ok();
    key.filter(is_ours).ok_or(OTHER_KEYS)?;
    B::public(pem).ok_or(REFUSED)
}

#[test]
#[ignore = "needs $OPENSSL_TESTS and libcrypto"]
fn vectors_of_openssl() {
    need_library();
    let directory = std::env::var("OPENSSL_TESTS").expect("$OPENSSL_TESTS is not set");
    let mut files: Vec<_> = std::fs::read_dir(format!("{directory}/recipes/30-test_evp_data"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();

    let (mut all, mut applied) = (0, 0);
    let mut others = BTreeMap::<Other, usize>::new();
    let mut kinds = BTreeMap::<String, usize>::new();
    let mut wrong = [Vec::new(), Vec::new()];
    for path in files {
        let text = std::fs::read_to_string(&path).unwrap();
        let name = path.file_stem().unwrap().to_str().unwrap();
        let mut keys = Keys::default();
        for (i, stanza) in stanzas(&text).iter().enumerate() {
            if KEYS.contains(&&stanza[0].0[..]) {
                keys.add(stanza);
                continue;
            }
            all += 1;
            let case = Case::new(stanza);
            let what = || {
                format!(
                    "{name} {i}: {} {} {}",
                    case.what,
                    case.value,
                    case.get("Result")
                )
            };
            let results = if case
                .rest
                .get("Availablein")
                .is_some_and(|p| !p.contains("default"))
            {
                [Err("other providers: FIPS, and old algorithms"); 2]
            } else {
                [case.run::<Library>(&keys), case.run::<Rust>(&keys)]
            };
            match results[1] {
                Err(why) if why != REFUSED => *others.entry(why).or_default() += 1,
                _ => {
                    applied += 1;
                    *kinds.entry(case.what.to_owned()).or_default() += 1;
                }
            }
            for (r, wrong) in results.iter().zip(&mut wrong) {
                if *r == Ok(false) || *r == Err(REFUSED) {
                    wrong.push(what());
                }
            }
        }
    }
    println!("{all} cases, {applied} apply: {kinds:?}");
    for (why, n) in &others {
        println!("{n:6} {why}");
    }
    let [library, rust] = wrong;
    assert!(library.is_empty(), "{library:#?}");
    let judged = |what: &String| {
        JUDGED
            .iter()
            .any(|(_, names)| names.iter().any(|n| what.starts_with(n)))
    };
    let (judged, unexpected): (Vec<_>, Vec<_>) = rust.into_iter().partition(judged);
    assert!(unexpected.is_empty(), "{unexpected:#?}");
    assert_eq!([all, applied, judged.len()], [14267, 1015, 11]);
}
