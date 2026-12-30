//! The same functions made of crates in pure Rust, without anything of OpenSSL. docs/ARCHITECTURE.md has a table of these crates and of
//! what is wrong with them.

use std::fmt;

use nix::fcntl::AT_FDCWD;
use sd_basic::ask_password_api::{AskPasswordFlags, AskPasswordRequest, ask_password_tty};
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full};
use sd_basic::hexdecoct::hexmem;
use sd_basic::memory_util::Erased;
use sd_basic::random_util::crypto_random_bytes;
use sd_basic::sha256::sha256_direct;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_full};
use sd_crypto::cipher::Cipher;
use sd_crypto::digest::{Digest, Hasher};
use sd_crypto::ec::{Curve, EcPrivateKey, EcPublicKey};
use sd_crypto::eddsa::{EdCurve, EdPrivateKey};
use sd_crypto::key::{PrivateKey as Private, PublicKey as Public, curve_from_parameters};
use sd_crypto::rsa::{Pss, RsaPrivateKey, RsaPublicKey};
use sd_crypto::x509::Certificate;
use sd_crypto::{kdf, pkcs7};

use super::{
    Argon2IdParameters, CertificateSource, CertificateSourceType, EVP_PKEY_EC, EVP_PKEY_RSA,
    KeySource, KeySourceType, NID_SECP384R1, NID_SECP521R1, NID_X9_62_PRIME256V1, RsaPadding,
    X509_FINGERPRINT_SIZE,
};
use crate::log_error_synthetic;

const EVP_PKEY_RSA_PSS: i32 = 912;
const EVP_PKEY_ED25519: i32 = 1087;
const EVP_PKEY_ED448: i32 = 1088;

/// The numbers that OpenSSL has for the curves
const CURVES: [(i32, Curve); 9] = [
    (409, Curve::P192),
    (713, Curve::P224),
    (NID_X9_62_PRIME256V1, Curve::P256),
    (NID_SECP384R1, Curve::P384),
    (NID_SECP521R1, Curve::P521),
    (927, Curve::BrainpoolP256r1),
    (928, Curve::BrainpoolP256t1),
    (931, Curve::BrainpoolP384r1),
    (932, Curve::BrainpoolP384t1),
];

/// There is always something to work with.
pub fn dlopen_libcrypto(_log_level: i32) -> Result {
    Ok(())
}

pub fn dlopen_libcrypto_has_argon2id() -> bool {
    true
}

fn fetch_digest(digest_alg: &str) -> Result<Digest> {
    Digest::from_name(digest_alg).ok_or_else(|| {
        log_debug!("Digest algorithm '{digest_alg}' not supported.");
        Errno::EOPNOTSUPP
    })
}

/// How many bytes the digest has, `EOPNOTSUPP` if the algorithm is not known. Not for algorithms whose
/// size varies, like shake128.
pub fn openssl_digest_size(digest_alg: &str) -> Result<usize> {
    fetch_digest(digest_alg).map(Digest::size)
}

/// For the digest of data that comes in pieces
pub struct DigestContext(Hasher);

impl DigestContext {
    /// `EOPNOTSUPP` if the algorithm is not known.
    pub fn new(digest_alg: &str) -> Result<Self> {
        fetch_digest(digest_alg).map(|d| Self(Hasher::new(d)))
    }

    pub fn update(&mut self, data: &[u8]) -> Result {
        self.0.update(data);
        Ok(())
    }

    pub fn finish(self) -> Result<Vec<u8>> {
        Ok(self.0.finish())
    }
}

/// The digest of all of `data`, one after the other, `EOPNOTSUPP` if the algorithm is not known.
pub fn openssl_digest_many(digest_alg: &str, data: &[&[u8]]) -> Result<Vec<u8>> {
    fetch_digest(digest_alg).map(|d| d.digest(data))
}

pub fn openssl_digest(digest_alg: &str, data: &[u8]) -> Result<Vec<u8>> {
    openssl_digest_many(digest_alg, &[data])
}

pub fn string_hashsum(s: impl AsRef<[u8]>, md_algorithm: &str) -> Result<String> {
    openssl_digest(md_algorithm, s.as_ref()).map(hexmem)
}

pub fn string_hashsum_sha224(s: impl AsRef<[u8]>) -> Result<String> {
    string_hashsum(s, "SHA224")
}

pub fn string_hashsum_sha256(s: impl AsRef<[u8]>) -> Result<String> {
    string_hashsum(s, "SHA256")
}

/// The HMAC of all of `data`, one after the other, `EOPNOTSUPP` if the digest algorithm is not known.
pub fn openssl_hmac_many(digest_alg: &str, key: &[u8], data: &[&[u8]]) -> Result<Erased> {
    let d = fetch_digest(digest_alg)?;
    Ok(d.hmac(key, data))
}

pub fn openssl_hmac(digest_alg: &str, key: &[u8], data: &[u8]) -> Result<Erased> {
    openssl_hmac_many(digest_alg, key, &[data])
}

fn fetch_cipher(cipher: &str) -> Result<Cipher> {
    Cipher::from_name(cipher).ok_or_else(|| {
        log_debug!("Cipher algorithm '{cipher}' not supported.");
        Errno::EOPNOTSUPP
    })
}

/// Encrypts with the cipher `<alg>-<bits>-<mode>`, for example AES-128-CFB, `EOPNOTSUPP` if there is no
/// such cipher. Key and IV must not be shorter than it wants them, and an empty IV stands for zeros.
pub fn openssl_cipher_many(
    alg: &str,
    bits: usize,
    mode: &str,
    key: &[u8],
    iv: &[u8],
    data: &[&[u8]],
) -> Result<Vec<u8>> {
    let cipher = fetch_cipher(&format!("{alg}-{bits}-{mode}"))?;
    let (key_length, iv_length) = (cipher.key_length(), cipher.iv_length());
    if key_length > key.len() {
        log_debug!("Not enough key bytes provided, require {key_length}");
        return Err(Errno::EINVAL);
    }
    let zero_iv = vec![0; iv_length];
    let iv = if iv.is_empty() { &zero_iv } else { iv };
    let Some(iv) = iv.get(..iv_length) else {
        log_debug!("Not enough IV bytes provided, require {iv_length}");
        return Err(Errno::EINVAL);
    };
    cipher.encrypt(key, iv, &Erased::from(data.concat()))
}

pub fn openssl_cipher(
    alg: &str,
    bits: usize,
    mode: &str,
    key: &[u8],
    iv: &[u8],
    data: &[u8],
) -> Result<Vec<u8>> {
    openssl_cipher_many(alg, bits, mode, key, iv, &[data])
}

/// How long key and IV of a cipher are. The name is one like aes-256-xts, `EOPNOTSUPP` if there is no such cipher.
pub fn openssl_cipher_lengths(cipher: &str) -> Result<(usize, usize)> {
    fetch_cipher(cipher).map(|c| (c.key_length(), c.iv_length()))
}

/// Encrypts with a cipher of this name, see [`openssl_cipher_lengths()`]. A longer key is cut off.
pub fn openssl_encrypt(cipher: &str, key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    fetch_cipher(cipher)?.encrypt(key, iv, data)
}

/// The counterpart. `EBADMSG` if there is padding, and it is wrong.
pub fn openssl_decrypt(cipher: &str, key: &[u8], iv: &[u8], data: &[u8]) -> Result<Erased> {
    fetch_cipher(cipher)?.decrypt(key, iv, data)
}

/// Encrypts with authentication, for example with aes-256-gcm, and fills in the tag, which has 16 bytes.
pub fn openssl_aead_encrypt(
    cipher: &str,
    key: &[u8],
    iv: &[u8],
    data: &[u8],
    tag: &mut [u8],
) -> Result<Vec<u8>> {
    let (encrypted, t) = fetch_cipher(cipher)?.seal(key, iv, data)?;
    if tag.len() != t.len() {
        return Err(Errno::EINVAL);
    }
    tag.copy_from_slice(&t);
    Ok(encrypted)
}

/// The counterpart. `None` if key, data or tag are wrong.
pub fn openssl_aead_decrypt(
    cipher: &str,
    key: &[u8],
    iv: &[u8],
    data: &[u8],
    tag: &[u8],
) -> Result<Option<Erased>> {
    fetch_cipher(cipher)?.open(key, iv, data, tag)
}

pub fn openssl_pbkdf2_hmac(
    digest_alg: &str,
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    size: usize,
) -> Result<Erased> {
    let d = fetch_digest(digest_alg)?;
    kdf::pbkdf2(d, password, salt, iterations, size)
}

/// Argon2id. An empty password or salt is refused.
///
/// # Panics
/// If `size` or one of the parameters is 0.
#[expect(clippy::panic_in_result_fn, reason = "assertions in C, too")]
pub fn kdf_argon2id_derive(
    pass: &[u8],
    salt: &[u8],
    params: &Argon2IdParameters,
    size: usize,
) -> Result<Erased> {
    assert!(size > 0, "there is something to derive");
    assert!(
        params.memcost_bytes > 0 && params.iterations > 0 && params.lanes > 0,
        "all parameters are set"
    );
    let Ok(memory_kb) = u32::try_from(params.memcost_bytes / 1024) else {
        log_debug!(
            "Argon2id memory cost too large: {} bytes",
            params.memcost_bytes
        );
        return Err(Errno::EINVAL);
    };
    kdf::argon2id(pass, salt, memory_kb, params.iterations, params.lanes, size)
}

/// HKDF (RFC 5869) with the key as input keying material, which must not be empty, while salt and info may
/// be. The size is at most 255 times that of the digest.
///
/// # Panics
/// If `key` is empty, or `size` is 0.
#[expect(clippy::panic_in_result_fn, reason = "assertions in C, too")]
pub fn kdf_hkdf_derive(
    digest: &str,
    key: &[u8],
    salt: &[u8],
    info: &[u8],
    size: usize,
) -> Result<Erased> {
    assert!(!key.is_empty(), "there is something to derive from");
    assert!(size > 0, "there is something to derive");
    let d = fetch_digest(digest)?;
    kdf::hkdf(d, key, salt, info, size)
}

pub fn kdf_hkdf_sha256(key: &[u8], salt: &[u8], info: &[u8], size: usize) -> Result<Erased> {
    kdf_hkdf_derive("SHA256", key, salt, info, size)
}

/// A public key, or a private one, which includes the public one
pub struct Pkey {
    public: Public,
    private: Option<Private>,
}

pub type PrivateKey = Pkey;

impl From<Public> for Pkey {
    fn from(public: Public) -> Self {
        let private = None;
        Self { public, private }
    }
}

impl TryFrom<Private> for Pkey {
    type Error = Errno;

    fn try_from(private: Private) -> Result<Self> {
        Ok(Self {
            public: private.public_key()?,
            private: Some(private),
        })
    }
}

impl fmt::Debug for Pkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Pkey({})", self.type_name())
    }
}

impl Pkey {
    /// `EVP_PKEY_get_base_id()`: [`EVP_PKEY_RSA`], [`EVP_PKEY_EC`] or something else
    pub fn base_id(&self) -> i32 {
        match &self.public {
            Public::Rsa(_) => EVP_PKEY_RSA,
            Public::RsaPss(..) => EVP_PKEY_RSA_PSS,
            Public::Ec(_) => EVP_PKEY_EC,
            Public::Ed(k) if k.curve() == EdCurve::Ed448 => EVP_PKEY_ED448,
            Public::Ed(_) => EVP_PKEY_ED25519,
        }
    }

    fn type_name(&self) -> &'static str {
        match self.base_id() {
            EVP_PKEY_RSA => "rsaEncryption",
            EVP_PKEY_RSA_PSS => "RSASSA-PSS",
            EVP_PKEY_EC => "id-ecPublicKey",
            EVP_PKEY_ED448 => "ED448",
            _ => "ED25519",
        }
    }

    fn private(&self) -> Result<&Private> {
        self.private.as_ref().ok_or_else(|| {
            log_debug!("This is not a private key.");
            Errno::ENOTRECOVERABLE
        })
    }

    fn ec(&self) -> Result<&EcPublicKey> {
        match &self.public {
            Public::Ec(k) => Ok(k),
            _ => Err(self.wrong_type()),
        }
    }

    fn rsa(&self) -> Result<&RsaPublicKey> {
        match &self.public {
            Public::Rsa(k) => Ok(k),
            _ => Err(self.wrong_type()),
        }
    }

    fn wrong_type(&self) -> Errno {
        log_debug!(
            "This cannot be done with a key of the type {}.",
            self.type_name()
        );
        Errno::ENOTRECOVERABLE
    }

    /// A new private key.
    pub fn generate_ed25519() -> Result<Self> {
        EdPrivateKey::generate(EdCurve::Ed25519)
            .and_then(|k| Private::Ed(k).try_into())
            .map_err(|_e| log_error_synthetic!(Errno::EIO, "Failed to generate Ed25519 key pair."))
    }

    /// A new private key with the public exponent 65537.
    pub fn generate_rsa(bits: u16) -> Result<Self> {
        RsaPrivateKey::generate(bits.into())
            .and_then(|k| Private::Rsa(k).try_into())
            .map_err(|_e| log_error_synthetic!(Errno::EIO, "Failed to generate RSA key pair."))
    }

    /// The private key in a PEM file with these contents, `None` if there is none.
    pub fn from_pem(pem: &[u8]) -> Result<Option<Self>> {
        // The library does not say either why it finds nothing.
        Ok(Private::from_pem(pem, ask_passphrase)
            .unwrap_or(None)
            .and_then(|k| k.try_into().ok()))
    }

    /// The private key, not encrypted.
    pub fn to_pem(&self) -> Result<Vec<u8>> {
        self.private()?.to_pem().map(|pem| pem.to_vec())
    }

    /// With a salt that is as long as the digest
    fn pss(&self, digest: Option<Digest>) -> Pss {
        let digest = digest.unwrap_or(self.public.default_digest());
        let salt = digest.size();
        Pss { digest, salt }
    }

    pub fn bits(&self) -> u32 {
        u32::try_from(self.public.bits()).unwrap_or_default()
    }

    /// The public part in DER, as in a certificate (SubjectPublicKeyInfo)
    pub fn public_to_der(&self) -> Result<Vec<u8>> {
        self.public.to_der()
    }
}

/// Upstream leaves this to libcrypto, which asks on the terminal, and only there.
fn ask_passphrase() -> Result<Erased> {
    let request = AskPasswordRequest {
        message: Some("Enter PEM pass phrase:"),
        until: sd_basic::time::USEC_INFINITY,
        ..Default::default()
    };
    let l = ask_password_tty(&request, AskPasswordFlags::empty())?;
    let first = l.first().ok_or(Errno::ENOANO)?;
    Ok(Erased::from(first.as_bytes().to_vec()))
}

pub fn openssl_pubkey_from_pem(pem: &[u8]) -> Result<Pkey> {
    // The library has the same error for everything that it cannot read.
    match Public::from_pem(pem) {
        Ok(Some(key)) => Ok(key.into()),
        _ => {
            log_debug!("Failed to parse PEM");
            Err(Errno::EOPNOTSUPP)
        }
    }
}

pub fn openssl_pubkey_to_pem(pkey: &Pkey) -> Result<String> {
    String::from_utf8(pkey.public.to_pem()?).map_err(|_e| Errno::EBADMSG)
}

/// A public key in DER, as in a certificate (SubjectPublicKeyInfo)
pub fn openssl_pubkey_from_der(der: &[u8]) -> Result<Pkey> {
    Public::from_der(der).map(Pkey::from)
}

/// The public part of a key.
pub fn openssl_extract_public_key(private_key: &Pkey) -> Result<Pkey> {
    Ok(private_key.public.clone().into())
}

/// Whether two keys have the same public part. What the owner of a key for PSS has limited it to does not count.
pub fn evp_pkey_eq(a: &Pkey, b: &Pkey) -> bool {
    match (&a.public, &b.public) {
        (Public::RsaPss(a, _), Public::RsaPss(b, _)) => a == b,
        (a, b) => a == b,
    }
}

/// Encrypts with RSA-OAEP and this digest algorithm, for the mask as well, `EOPNOTSUPP` if it is not known.
///
/// The NUL at the end of the C string is part of the label, as the TPM 2.0 specification wants it: pass
/// "DUPLICATE", and the label is these letters and a NUL. No label and an empty one, which is a NUL, are
/// different things.
///
/// # Panics
/// If there is nothing to encrypt.
#[expect(clippy::panic_in_result_fn, reason = "an assertion in C, too")]
pub fn rsa_oaep_encrypt_bytes(
    pkey: &Pkey,
    digest_alg: &str,
    label: Option<&str>,
    decrypted: &[u8],
) -> Result<Vec<u8>> {
    assert!(!decrypted.is_empty(), "there is something to encrypt");
    let d = fetch_digest(digest_alg)?;
    if label.is_some_and(|l| l.contains('\0')) {
        return Err(Errno::EINVAL);
    }
    let label = label.map_or(Vec::new(), |l| [l.as_bytes(), b"\0"].concat());
    pkey.rsa()?.encrypt_oaep(d, &label, decrypted)
}

/// The size of a disk encryption key to encrypt with this RSA key, as PKCS#11 tokens do. `EBADMSG` if it is
/// not an RSA key.
pub fn rsa_pkey_to_suitable_key_size(pkey: &Pkey) -> Result<usize> {
    let Public::Rsa(key) = &pkey.public else {
        log_debug!("X.509 certificate does not refer to RSA key.");
        return Err(Errno::EBADMSG);
    };
    log_debug!("Bits in RSA key: {}", key.bits());
    // OAEP needs twice the size of the digest and 2 bytes. Half the size of the modulus leaves room for it.
    Ok(key.bits() / 8 / 2)
}

/// A public RSA key. Both numbers are big-endian.
///
/// # Panics
/// If one of them is empty.
#[expect(clippy::panic_in_result_fn, reason = "an assertion in C, too")]
pub fn rsa_pkey_from_n_e(n: &[u8], e: &[u8]) -> Result<Pkey> {
    assert!(!n.is_empty() && !e.is_empty(), "both numbers are there");
    RsaPublicKey::from_n_e(n, e).map(|k| Public::Rsa(k).into())
}

/// "n" and "e" of an RSA key, big-endian and without leading zeros.
pub fn rsa_pkey_to_n_e(pkey: &Pkey) -> Result<(Vec<u8>, Vec<u8>)> {
    match &pkey.public {
        Public::RsaPss(k, _) => Ok(k.n_e()),
        _ => pkey.rsa().map(RsaPublicKey::n_e),
    }
}

/// `ENOTRECOVERABLE` for another one, which includes SM2: with that it is the same in C, though upstream has it in its table.
fn curve(curve_id: i32) -> Result<Curve> {
    CURVES
        .iter()
        .find_map(|(id, curve)| (*id == curve_id).then_some(*curve))
        .ok_or_else(|| {
            log_debug!("ECC curve id {curve_id} not supported");
            Errno::ENOTRECOVERABLE
        })
}

/// A public key on the curve with this NID. Both coordinates are big-endian.
pub fn ecc_pkey_from_curve_x_y(curve_id: i32, x: &[u8], y: &[u8]) -> Result<Pkey> {
    EcPublicKey::from_x_y(curve(curve_id)?, x, y).map(|k| Public::Ec(k).into())
}

/// The NID of the curve, and the coordinates, big-endian and as wide as the field of the curve: TPMs refuse
/// a key without its leading zeros, and the name of an object is a hash of them.
pub fn ecc_pkey_to_curve_x_y(pkey: &Pkey) -> Result<(i32, Vec<u8>, Vec<u8>)> {
    let key = pkey.ec()?;
    let id = CURVES
        .iter()
        .find_map(|(id, curve)| (*curve == key.curve()).then_some(*id));
    let (x, y) = key.x_y();
    Ok((id.ok_or(Errno::EOPNOTSUPP)?, x.to_vec(), y.to_vec()))
}

/// Generates a private key on the curve with this NID.
pub fn ecc_pkey_new(curve_id: i32) -> Result<Pkey> {
    Private::Ec(EcPrivateKey::generate(curve(curve_id)?)?).try_into()
}

/// The secret that two keys share: it is the same with the private key of either and the public one of the
/// other.
pub fn ecc_ecdh(private_pkey: &Pkey, peer_pkey: &Pkey) -> Result<Erased> {
    match private_pkey.private()? {
        Private::Ec(k) => k.ecdh(peer_pkey.ec()?),
        _ => Err(private_pkey.wrong_type()),
    }
}

/// A digest of the public key: of `RSAPublicKey` in DER, or of the uncompressed point on a curve.
pub fn pubkey_fingerprint(pkey: &Pkey, digest_alg: &str) -> Result<Vec<u8>> {
    openssl_digest(digest_alg, &pkey.public.to_raw()?)
}

/// Signs the digest of `data`, or `data` itself without an algorithm, which only some types of keys can,
/// such as Ed25519.
pub fn digest_and_sign(
    digest_alg: Option<&str>,
    private_key: &Pkey,
    data: &[u8],
) -> Result<Vec<u8>> {
    digest_and_sign_full(digest_alg, private_key, data, RsaPadding::Pkcs1)
}

pub fn digest_and_sign_full(
    digest_alg: Option<&str>,
    private_key: &Pkey,
    data: &[u8],
    padding: RsaPadding,
) -> Result<Vec<u8>> {
    let d = digest_alg.map(fetch_digest).transpose()?;
    let key = private_key.private()?;
    match padding {
        RsaPadding::Pkcs1 => key.sign(d, data),
        RsaPadding::Pss => key.sign_pss(private_key.pss(d), data),
    }
}

/// Whether `signature` is one of `data` by this key, as [`digest_and_sign()`] makes them.
pub fn digest_verify(
    digest_alg: Option<&str>,
    public_key: &Pkey,
    signature: &[u8],
    data: &[u8],
) -> Result<bool> {
    digest_verify_full(digest_alg, public_key, signature, data, RsaPadding::Pkcs1)
}

pub fn digest_verify_full(
    digest_alg: Option<&str>,
    public_key: &Pkey,
    signature: &[u8],
    data: &[u8],
    padding: RsaPadding,
) -> Result<bool> {
    let d = digest_alg.map(fetch_digest).transpose()?;
    match padding {
        RsaPadding::Pkcs1 => public_key.public.verify(d, signature, data),
        RsaPadding::Pss => public_key
            .public
            .verify_pss(public_key.pss(d), signature, data),
    }
}

/// A new key for a volume, and what to save so that the holder of the private key can get at it again: the
/// key encrypted with RSA-OAEP, or the public key of an ephemeral key pair, with which ECDH leads to it.
/// The digest algorithm for OAEP is SHA-1 if there is none.
pub fn pkey_generate_volume_keys(
    pkey: &Pkey,
    rsa_oaep_digest_alg: Option<&str>,
) -> Result<(Erased, Vec<u8>)> {
    match &pkey.public {
        Public::Rsa(_) => {
            let size = rsa_pkey_to_suitable_key_size(pkey)?;
            log_debug!("Generating {size} bytes random key.");
            let mut decrypted_key = Erased::from(vec![0; size]);
            crypto_random_bytes(&mut decrypted_key)
                .map_err(|e| log_debug_errno!(e, "Failed to generate random key"))?;
            // No label is what CKZ_DATA_SPECIFIED with an empty source is for PKCS#11.
            let digest_alg = rsa_oaep_digest_alg.unwrap_or("SHA-1");
            let saved_key = rsa_oaep_encrypt_bytes(pkey, digest_alg, None, &decrypted_key)
                .map_err(|e| log_debug_errno!(e, "Failed to RSA-OAEP encrypt random key"))?;
            Ok((decrypted_key, saved_key))
        }
        Public::Ec(peer) => {
            let ephemeral = EcPrivateKey::generate(peer.curve())
                .map_err(|e| log_debug_errno!(e, "Failed to generate a new EC keypair"))?;
            let decrypted_key = ephemeral
                .ecdh(peer)
                .map_err(|e| log_debug_errno!(e, "Failed to derive shared secret"))?;
            Ok((decrypted_key, ephemeral.public_key().point().to_vec()))
        }
        _ => {
            log_debug!("Unsupported public key type: {}", pkey.type_name());
            Err(Errno::EOPNOTSUPP)
        }
    }
}

/// A public EC key as PKCS#11 has it: `CKA_EC_PARAMS` (ECParameters) and `CKA_EC_POINT` (an octet string), both in DER.
/// The curve has to have a name.
pub fn ecc_pkey_from_params_point(params: &[u8], mut point: &[u8]) -> Result<Pkey> {
    use crate::pkcs7::der;

    let curve = curve_from_parameters(params).map_err(|e| {
        log_debug!("Unable to decode CKA_EC_PARAMS.");
        if e == Errno::EBADMSG {
            Errno::EINVAL
        } else {
            e
        }
    })?;
    let Some((der::OCTET_STRING, point, _)) = der::read(&mut point) else {
        log_debug!("Unable to decode CKA_EC_POINT.");
        return Err(Errno::EINVAL);
    };
    EcPublicKey::from_point(curve, point).map(|k| Public::Ec(k).into())
}

/// The compressed form of a point on the curve that ECParameters in DER describe.
pub fn ecc_point_compress(params: &[u8], uncompressed_point: &[u8]) -> Result<Vec<u8>> {
    let curve = curve_from_parameters(params)
        .map_err(|_e| log_error_synthetic!(Errno::EINVAL, "Unable to decode CKA_EC_PARAMS"))?;
    EcPublicKey::from_point(curve, uncompressed_point)
        .map(|k| k.compressed_point())
        .map_err(|_e| {
            log_error_synthetic!(Errno::EINVAL, "Unable to decode an uncompressed EC point")
        })
}

pub struct X509(Certificate);

impl fmt::Debug for X509 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("X509")
    }
}

/// Engines and providers are libraries for OpenSSL.
fn only_files(source: Option<&str>) -> Errno {
    log_debug!(
        "This systemd was built without OpenSSL, and cannot use its engine or provider '{}'.",
        source.unwrap_or_default()
    );
    Errno::EOPNOTSUPP
}

/// Reads a certificate from a PEM file. `EOPNOTSUPP` for a provider.
pub fn openssl_load_x509_certificate(
    source: &CertificateSource,
    certificate: &str,
) -> Result<X509> {
    let r = if source.kind == CertificateSourceType::File {
        let flags = ReadFullFileFlags::CONNECT_SOCKET;
        read_full_file_full(AT_FDCWD, certificate, None, None, flags, None)
            .map_err(|e| log_debug_errno!(e, "Failed to read certificate file '{certificate}'"))
            .and_then(|pem| Certificate::from_pem(&pem))
    } else {
        Err(only_files(source.source.as_deref()))
    };
    r.map(X509).map_err(|e| {
        let source = source.source.as_deref().unwrap_or("(null)");
        log_debug_errno!(
            e,
            "Failed to load certificate '{certificate}' from OpenSSL certificate source {source}"
        )
    })
}

/// Reads a private key from a PEM file. `EOPNOTSUPP` for an engine or provider, which is what the PIN would be for.
pub fn openssl_load_private_key_with_request(
    source: &KeySource,
    private_key: &str,
    _request: &AskPasswordRequest,
) -> Result<Pkey> {
    openssl_load_private_key(source, private_key)
}

pub fn openssl_load_private_key(source: &KeySource, private_key: &str) -> Result<Pkey> {
    if source.kind != KeySourceType::File {
        return Err(only_files(source.source.as_deref()));
    }
    let flags = ReadFullFileFlags::SECURE
        | ReadFullFileFlags::WARN_WORLD_READABLE
        | ReadFullFileFlags::CONNECT_SOCKET;
    let rawkey = read_full_file_full(AT_FDCWD, private_key, None, None, flags, None)
        .map(Erased::from)
        .map_err(|e| log_debug_errno!(e, "Failed to read key file '{private_key}'"))?;
    Private::from_pem(&rawkey, ask_passphrase)?
        .ok_or_else(|| {
            log_debug!("Failed to parse PEM private key");
            Errno::EOPNOTSUPP
        })?
        .try_into()
}

pub fn x509_to_der(certificate: &X509, _log_level: i32) -> Result<Vec<u8>> {
    Ok(certificate.0.der().to_vec())
}

pub fn x509_get_pubkey(certificate: &X509) -> Result<Pkey> {
    certificate.0.public_key().map(Pkey::from)
}

/// Whether the certificate has a good signature by this key. Says nothing about how strong it is.
pub fn x509_verify(certificate: &X509, issuer: &Pkey) -> bool {
    certificate.0.is_signed_by(&issuer.public).unwrap_or(false)
}

/// Whom the certificate is for, as text.
pub fn x509_get_subject_oneline(certificate: &X509) -> Result<String> {
    certificate.0.subject_oneline()
}

/// The SHA-256 digest of the certificate in DER
pub fn x509_fingerprint(certificate: &X509) -> Result<[u8; X509_FINGERPRINT_SIZE]> {
    Ok(sha256_direct(certificate.0.der()))
}

/// A certificate in DER, `EBADMSG` if it is none. What comes after the certificate is ignored.
pub fn x509_from_der(der: &[u8]) -> Result<X509> {
    Certificate::from_der(der).map(X509)
}

/// A detached PKCS#7 signature of `data` without any attributes, in DER.
pub fn pkcs7_sign_detached(
    certificate: &X509,
    private_key: &Pkey,
    data: &[u8],
    log_level: i32,
) -> Result<Vec<u8>> {
    pkcs7::sign_detached(&certificate.0, private_key.private()?, data)
        .inspect_err(|_| log_full!(log_level, "Failed to calculate PKCS7 signature"))
}

/// Whether one of these certificates, given as (name, PEM), made the detached signature of the data. Neither the
/// validity of the certificates is checked nor who issued them. `EINVAL` if the signature is not one in DER.
pub fn pkcs7_verify_detached(
    signature: &[u8],
    data: &[u8],
    certificates: &[(String, Vec<u8>)],
) -> Result<bool> {
    let certificates: Vec<_> = certificates
        .iter()
        .filter_map(|(name, pem)| {
            Certificate::from_pem(pem)
                .inspect_err(|_| log_debug!("Failed to load X509 certificate '{name}', ignoring."))
                .ok()
        })
        .collect();
    let good = pkcs7::verify_detached(signature, data, &certificates)?;
    if good {
        log_debug!("Userspace PKCS#7 validation succeeded.");
    }
    Ok(good)
}

#[cfg(test)]
#[allow(
    clippy::duplicate_mod,
    reason = "the other way has to pass the same tests"
)]
#[path = "../tests/crypto_util.rs"]
mod interface_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto_util::{
        parse_openssl_certificate_source_argument, parse_openssl_key_source_argument,
    };

    /// OpenSSL's `test_evp`: "PrivPubKeyPair = RSA-PSS:RSA-PSS-DEFAULT"
    #[test]
    fn limits_of_a_key_do_not_change_it() {
        let key = |n: u8, limits| {
            let Public::Rsa(k) = rsa_pkey_from_n_e(&[n; 256], &[1, 0, 1]).unwrap().public else {
                panic!("a RSA key");
            };
            Pkey::from(Public::RsaPss(k, limits))
        };
        let limits = |salt| {
            Some(Pss {
                digest: Digest::Sha256,
                salt,
            })
        };
        assert!(evp_pkey_eq(&key(0xc5, None), &key(0xc5, limits(32))));
        assert!(evp_pkey_eq(&key(0xc5, limits(20)), &key(0xc5, limits(32))));
        assert!(!evp_pkey_eq(&key(0xc5, None), &key(0xc7, None)));
        let plain = rsa_pkey_from_n_e(&[0xc5; 256], &[1, 0, 1]).unwrap();
        assert!(!evp_pkey_eq(&plain, &key(0xc5, None)));
    }

    /// `openssl pkcs8 -topk8 -v2 aes-128-cbc -v2prf hmacWithSHA1 -iter 1` with the password "password"
    #[test]
    fn key_encrypted_with_sha1() {
        const KEY: &str = "\
            MIGUMFAGCSqGSIb3DQEFDTBDMCIGCSqGSIb3DQEFDDAVBBD0cs4seyeRDJgQn6o+\
            xX5fAgEBMB0GCWCGSAFlAwQBAgQQPyPgkb8G5URdiEKXRSzDIgRAGW4axOCp49iP\
            Rl2EYjucBt8yVO/eaT9WY30TQ5+XO6eTLIfn6kIEcoz3lYpB0bFQx5QckZ0CUrpQ\
            INnzySPaDg==";
        let der = sd_basic::hexdecoct::unbase64mem(KEY).unwrap();
        let pem = sd_crypto::pem::encode("ENCRYPTED PRIVATE KEY", &der);
        let read = |password: &str| {
            let password = Erased::from(password.as_bytes().to_vec());
            Private::from_pem(&pem, || Ok(password))
        };
        assert!(matches!(read("password"), Ok(Some(Private::Ed(_)))));
        assert!(read("passwort").is_err());
    }

    #[test]
    fn neither_engines_nor_providers() {
        for source in ["engine:pkcs11", "provider:default"] {
            let source = parse_openssl_key_source_argument(source).unwrap();
            let key = openssl_load_private_key(&source, "file:/dev/null");
            assert_eq!(key.err(), Some(Errno::EOPNOTSUPP));
        }
        let source = parse_openssl_certificate_source_argument("provider:default").unwrap();
        let certificate = openssl_load_x509_certificate(&source, "file:/dev/null");
        assert_eq!(certificate.err(), Some(Errno::EOPNOTSUPP));
    }
}
