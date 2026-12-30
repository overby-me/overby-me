//! Keys and signatures that GnuTLS and OpenSSL know and ring does not: P-521, Ed448, RSA keys of less than 2048 bits, and others that
//! only sign certificates. [`sd_shared::crypto_util`] does it: libcrypto, which is not loaded before somebody has one of them, or crates.

use std::fmt;
use std::sync::Arc;

use rustls::pki_types::SubjectPublicKeyInfoDer;
use rustls::sign::{Signer, SigningKey};
use rustls::{Error, SignatureAlgorithm, SignatureScheme};
use sd_basic::log::LOG_DEBUG;
use sd_shared::crypto_util::{
    Pkey, RsaPadding, digest_and_sign_full, digest_verify_full, dlopen_libcrypto, evp_pkey_eq,
    openssl_pubkey_from_der,
};
#[cfg(any(test, crypto_in_rust, feature = "own-certificates"))]
use sd_shared::crypto_util::{x509_from_der, x509_verify};

use crate::x509::{Certificate, KeyKind};

/// What signs with a scheme of TLS, and how. Those with SHA-1 are missing, both libraries refuse them.
fn scheme_details(
    scheme: SignatureScheme,
) -> Option<(&'static [KeyKind], Option<&'static str>, RsaPadding)> {
    use KeyKind as K;
    const RSA: &[KeyKind] = &[K::Rsa];
    const EC: &[KeyKind] = &[K::P256, K::P384, K::P521];
    let (kinds, digest, padding) = match u16::from(scheme) {
        0x0401 => (RSA, "SHA256", RsaPadding::Pkcs1),
        0x0501 => (RSA, "SHA384", RsaPadding::Pkcs1),
        0x0601 => (RSA, "SHA512", RsaPadding::Pkcs1),
        0x0804 => (RSA, "SHA256", RsaPadding::Pss),
        0x0805 => (RSA, "SHA384", RsaPadding::Pss),
        0x0806 => (RSA, "SHA512", RsaPadding::Pss),
        0x0809 => (&[K::RsaPss][..], "SHA256", RsaPadding::Pss),
        0x080a => (&[K::RsaPss][..], "SHA384", RsaPadding::Pss),
        0x080b => (&[K::RsaPss][..], "SHA512", RsaPadding::Pss),
        0x0403 => (EC, "SHA256", RsaPadding::Pkcs1),
        0x0503 => (EC, "SHA384", RsaPadding::Pkcs1),
        0x0603 => (EC, "SHA512", RsaPadding::Pkcs1),
        0x0808 => return Some((&[K::Ed448], None, RsaPadding::Pkcs1)),
        _ => return None,
    };
    Some((kinds, Some(digest), padding))
}

/// The schemes that a peer may use in addition to those of ring. None without libcrypto.
pub fn more_schemes() -> Vec<SignatureScheme> {
    if dlopen_libcrypto(LOG_DEBUG).is_err() {
        return Vec::new();
    }
    [0x0603, 0x0808, 0x0809, 0x080a, 0x080b]
        .map(SignatureScheme::from)
        .to_vec()
}

/// Whether the peer has the key of its certificate.
pub fn verify_handshake_signature(
    certificate: &Certificate,
    scheme: SignatureScheme,
    message: &[u8],
    signature: &[u8],
    tls13: bool,
) -> bool {
    let Some((kinds, digest, padding)) = scheme_details(scheme) else {
        return false;
    };
    let kind = certificate.key_kind();
    // Only up to version 1.2 any curve goes with any digest, and only there RSA has the old padding.
    let suits = match (tls13, u16::from(scheme)) {
        (true, 0x0403) => kind == KeyKind::P256,
        (true, 0x0503) => kind == KeyKind::P384,
        (true, 0x0603) => kind == KeyKind::P521,
        (true, 0x0401 | 0x0501 | 0x0601) => false,
        _ => kinds.contains(&kind),
    };
    suits
        && openssl_pubkey_from_der(certificate.key_info())
            .and_then(|key| digest_verify_full(digest, &key, signature, message, padding))
            == Ok(true)
}

/// How long a key is, 0 if libcrypto does not know it either.
#[cfg(any(test, crypto_in_rust, feature = "own-certificates"))]
pub fn key_bits(key_info: &[u8]) -> u32 {
    openssl_pubkey_from_der(key_info).map_or(0, |key| key.bits())
}

/// Whether the owner of this key has signed the certificate, `None` without libcrypto.
#[cfg(any(test, crypto_in_rust, feature = "own-certificates"))]
pub fn verify_certificate(certificate: &[u8], issuer_key_info: &[u8]) -> Option<bool> {
    dlopen_libcrypto(LOG_DEBUG).ok()?;
    let good = x509_from_der(certificate)
        .and_then(|c| Ok(x509_verify(&c, &openssl_pubkey_from_der(issuer_key_info)?)));
    Some(good == Ok(true))
}

/// The private key of a server or client.
struct Key {
    key: Pkey,
    kind: KeyKind,
    public: Vec<u8>,
}

// SAFETY: a key of libcrypto may be used by several threads at once as long as none changes it, and nobody does.
unsafe impl Send for Key {}
// SAFETY: as above.
unsafe impl Sync for Key {}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.kind.fmt(f)
    }
}

#[derive(Debug)]
struct LibcryptoKey(Arc<Key>);

impl SigningKey for LibcryptoKey {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
        let ours: &[u16] = match self.0.kind {
            KeyKind::P521 => &[0x0603],
            KeyKind::Ed448 => &[0x0808],
            KeyKind::Rsa => &[0x0806, 0x0805, 0x0804, 0x0601, 0x0501, 0x0401],
            KeyKind::RsaPss => &[0x080b, 0x080a, 0x0809],
            // There is no scheme for them. The handshake fails, but not before that.
            _ => &[],
        };
        // The padding has two digests in it and two bytes more.
        let size = self.0.key.bits() / 8;
        let fits = |scheme: u16| match scheme {
            0x0806 | 0x080b => size >= 2 * 64 + 2,
            0x0805 | 0x080a => size >= 2 * 48 + 2,
            _ => true,
        };
        let scheme = ours
            .iter()
            .filter(|s| fits(**s))
            .map(|s| SignatureScheme::from(*s))
            .find(|s| offered.contains(s))?;
        Some(Box::new(LibcryptoSigner {
            key: self.0.clone(),
            scheme,
        }))
    }

    fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
        Some(self.0.public.as_slice().into())
    }

    fn algorithm(&self) -> SignatureAlgorithm {
        match self.0.kind {
            KeyKind::Rsa | KeyKind::RsaPss => SignatureAlgorithm::RSA,
            KeyKind::Ed448 => SignatureAlgorithm::ED448,
            _ => SignatureAlgorithm::ECDSA,
        }
    }
}

#[derive(Debug)]
struct LibcryptoSigner {
    key: Arc<Key>,
    scheme: SignatureScheme,
}

impl Signer for LibcryptoSigner {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, Error> {
        scheme_details(self.scheme)
            .and_then(|(_, digest, padding)| {
                digest_and_sign_full(digest, &self.key.key, message, padding).ok()
            })
            .ok_or_else(|| Error::General("signing failed".into()))
    }

    fn scheme(&self) -> SignatureScheme {
        self.scheme
    }
}

/// The key in a PEM file. `None` if there is none or no libcrypto, `Some(None)` if it does not belong to the certificate.
pub fn load_key(pem: &[u8], certificate: &Certificate) -> Option<Option<Arc<dyn SigningKey>>> {
    let key = Pkey::from_pem(pem).ok()??;
    let public = openssl_pubkey_from_der(certificate.key_info()).ok()?;
    if !evp_pkey_eq(&key, &public) {
        return Some(None);
    }
    Some(Some(Arc::new(LibcryptoKey(Arc::new(Key {
        public: key.public_to_der().ok()?,
        kind: certificate.key_kind(),
        key,
    })))))
}
