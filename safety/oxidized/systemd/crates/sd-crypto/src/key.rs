//! Keys of any kind, and the files that they are in

use der::asn1::{AnyRef, BitStringRef, ObjectIdentifier, OctetStringRef};
use der::{Decode, Encode, SliceReader};
use pkcs8::{EncryptedPrivateKeyInfoRef, PrivateKeyInfoRef};
use sd_basic::memory_util::Erased;
use sd_basic::{Errno, Result};
use sec1::{EcParameters, EcPrivateKey as Sec1PrivateKey};
use spki::{AlgorithmIdentifierRef, SubjectPublicKeyInfoRef};

use crate::digest::Digest;
use crate::ec::{Curve, EcPrivateKey, EcPublicKey};
use crate::eddsa::{EdCurve, EdPrivateKey, EdPublicKey};
use crate::pem;
use crate::rsa::{Pss, RsaPrivateKey, RsaPublicKey};

const RSA_ENCRYPTION: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.1");
pub(crate) const RSASSA_PSS: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.10");
const EC_PUBLIC_KEY: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10045.2.1");
const ED25519: ObjectIdentifier = EdCurve::Ed25519.oid();
const ED448: ObjectIdentifier = EdCurve::Ed448.oid();

const PRIVATE_KEY: &str = "PRIVATE KEY";
const ENCRYPTED_PRIVATE_KEY: &str = "ENCRYPTED PRIVATE KEY";
const EC_PRIVATE_KEY: &str = "EC PRIVATE KEY";
const RSA_PRIVATE_KEY: &str = "RSA PRIVATE KEY";
const PUBLIC_KEY: &str = "PUBLIC KEY";

fn malformed(what: impl std::fmt::Display) -> Errno {
    log_debug!("Failed to parse a key: {what}");
    Errno::EBADMSG
}

fn unsupported(what: impl std::fmt::Display) -> Errno {
    log_debug!("This kind of key is not supported: {what}");
    Errno::EOPNOTSUPP
}

/// One element, whatever comes after it.
fn decode<'a, T: Decode<'a>>(der: &'a [u8]) -> Result<T>
where
    T::Error: std::fmt::Display,
{
    let mut reader = SliceReader::new(der).map_err(malformed)?;
    T::decode(&mut reader).map_err(malformed)
}

/// Only by its name. A curve that is described by its parameters could be any, also one on which the attacker knows the private
/// key that belongs to a public key of somebody else (CVE-2020-0601).
fn curve_of_parameters(parameters: Option<AnyRef<'_>>) -> Result<Curve> {
    let oid = parameters
        .ok_or_else(|| malformed("there is no curve"))?
        .decode_as::<ObjectIdentifier>()
        .map_err(|e| unsupported(format_args!("a curve without a name: {e}")))?;
    Curve::from_oid(oid).ok_or_else(|| unsupported(format_args!("the curve {oid}")))
}

/// The same for `ECParameters` in DER, as PKCS#11 has them.
pub fn curve_from_parameters(der: &[u8]) -> Result<Curve> {
    curve_of_parameters(Some(decode(der)?))
}

/// The types of keys that have no parameters say so by leaving them out.
fn no_parameters(algorithm: &AlgorithmIdentifierRef<'_>) -> Result {
    match algorithm.parameters {
        None => Ok(()),
        Some(_) => Err(malformed("this algorithm has no parameters")),
    }
}

/// `NULL`, or left out
fn null_parameters(algorithm: &AlgorithmIdentifierRef<'_>) -> Result {
    match algorithm.parameters {
        Some(p) if !p.is_null() => Err(malformed("this algorithm has no parameters")),
        _ => Ok(()),
    }
}

/// For keys that may only make signatures with PSS: in which way, if it matters
fn pss_parameters(algorithm: &AlgorithmIdentifierRef<'_>) -> Result<Option<Pss>> {
    algorithm.parameters.map(Pss::from_parameters).transpose()
}

/// What such a key does with this digest, and a salt of this length if one is wanted. `ENOTRECOVERABLE` if that is against its limits.
fn within(limits: Option<Pss>, digest: Digest, salt: Option<usize>) -> Result<Pss> {
    let salt = salt.unwrap_or(limits.map_or(digest.size(), |l| l.salt));
    if limits.is_some_and(|l| l.digest != digest || salt < l.salt) {
        log_debug!("This RSA key may not be used in this way.");
        return Err(Errno::ENOTRECOVERABLE);
    }
    Ok(Pss { digest, salt })
}

#[derive(Clone, Debug, PartialEq)]
pub enum PublicKey {
    Rsa(RsaPublicKey),
    /// Only for signatures with PSS, and maybe only for some of them
    RsaPss(RsaPublicKey, Option<Pss>),
    Ec(EcPublicKey),
    Ed(EdPublicKey),
}

impl PublicKey {
    /// `SubjectPublicKeyInfo`, as in a certificate. `EBADMSG` if it is damaged, `EOPNOTSUPP` for other kinds of keys.
    pub fn from_der(der: &[u8]) -> Result<Self> {
        Self::from_info(&decode(der)?)
    }

    pub(crate) fn from_info(info: &SubjectPublicKeyInfoRef<'_>) -> Result<Self> {
        let key = info
            .subject_public_key
            .as_bytes()
            .ok_or_else(|| malformed("its size is not in whole bytes"))?;
        let ed = |curve| {
            no_parameters(&info.algorithm)?;
            EdPublicKey::from_bytes(curve, key)
                .map(Self::Ed)
                .map_err(malformed)
        };
        match info.algorithm.oid {
            RSA_ENCRYPTION => {
                null_parameters(&info.algorithm)?;
                RsaPublicKey::from_der(key)
                    .map(Self::Rsa)
                    .map_err(malformed)
            }
            RSASSA_PSS => {
                let limits = pss_parameters(&info.algorithm)?;
                RsaPublicKey::from_der(key)
                    .map(|k| Self::RsaPss(k, limits))
                    .map_err(malformed)
            }
            EC_PUBLIC_KEY => {
                let curve = curve_of_parameters(info.algorithm.parameters)?;
                EcPublicKey::from_point(curve, key)
                    .map(Self::Ec)
                    .map_err(malformed)
            }
            ED25519 => ed(EdCurve::Ed25519),
            ED448 => ed(EdCurve::Ed448),
            other => Err(unsupported(other)),
        }
    }

    pub fn to_der(&self) -> Result<Vec<u8>> {
        let info = |algorithm: AlgorithmIdentifierRef<'_>, key: &[u8]| {
            SubjectPublicKeyInfoRef {
                algorithm,
                subject_public_key: BitStringRef::from_bytes(key).map_err(malformed)?,
            }
            .to_der()
            .map_err(malformed)
        };
        match self {
            Self::Rsa(k) => info(rsa_algorithm(), &k.to_der()?),
            Self::RsaPss(k, limits) => with_pss_algorithm(*limits, |a| info(a, &k.to_der()?)),
            Self::Ec(k) => info(ec_algorithm(&k.curve().oid()), &k.encoded_point()),
            Self::Ed(k) => info(ed_algorithm(k.curve()), k.bytes()),
        }
    }

    /// The first public key in a file, `None` if there is none.
    pub fn from_pem(text: &[u8]) -> Result<Option<Self>> {
        let Some(block) = pem::blocks(text).find(|b| b.label == PUBLIC_KEY) else {
            return Ok(None);
        };
        let der = block.data.ok_or_else(|| malformed("it is not base64"))?;
        Self::from_der(&der).map(Some)
    }

    pub fn to_pem(&self) -> Result<Vec<u8>> {
        Ok(pem::encode(PUBLIC_KEY, &self.to_der()?).to_vec())
    }

    /// Only the key, without its type: `RSAPublicKey` in DER, or the point
    pub fn to_raw(&self) -> Result<Vec<u8>> {
        match self {
            Self::Rsa(k) | Self::RsaPss(k, _) => k.to_der(),
            Self::Ec(k) => Ok(k.encoded_point()),
            Self::Ed(k) => Ok(k.bytes().to_vec()),
        }
    }

    /// How long the key is, as OpenSSL counts it.
    pub fn bits(&self) -> usize {
        match self {
            Self::Rsa(k) | Self::RsaPss(k, _) => k.bits(),
            Self::Ec(k) => k.curve().bits(),
            Self::Ed(k) => k.bytes().len() * 8,
        }
    }

    /// The digest for signatures if nobody asks for one
    pub fn default_digest(&self) -> Digest {
        match self {
            Self::RsaPss(_, Some(limits)) => limits.digest,
            _ => Digest::Sha256,
        }
    }

    /// Whether this is a signature of data: with PKCS#1 v1.5, or PSS if the key wants that, ECDSA in DER, or EdDSA. The digest is
    /// that of [`Self::default_digest()`] if none is given, except for EdDSA, which cannot have any: `ENOTRECOVERABLE`.
    pub fn verify(&self, digest: Option<Digest>, signature: &[u8], data: &[u8]) -> Result<bool> {
        let d = digest.unwrap_or(self.default_digest());
        match self {
            Self::Rsa(k) => Ok(k.verify(d, &d.digest(&[data]), signature)),
            Self::RsaPss(k, limits) => {
                within(*limits, d, None)?;
                let salt = limits.map(|l| l.salt);
                Ok(k.verify_pss(d, &d.digest(&[data]), signature, salt))
            }
            Self::Ec(k) => Ok(k.verify(&d.digest(&[data]), signature)),
            Self::Ed(_) if digest.is_some() => Err(Errno::ENOTRECOVERABLE),
            Self::Ed(k) => Ok(k.verify(data, signature)),
        }
    }

    /// The same with PSS, for RSA keys of either kind. `ENOTRECOVERABLE` for others, or if the key is limited to something else.
    pub fn verify_pss(&self, pss: Pss, signature: &[u8], data: &[u8]) -> Result<bool> {
        let (k, limits) = match self {
            Self::Rsa(k) => (k, None),
            Self::RsaPss(k, limits) => (k, *limits),
            _ => return Err(Errno::ENOTRECOVERABLE),
        };
        let Pss { digest, salt } = within(limits, pss.digest, Some(pss.salt))?;
        Ok(k.verify_pss(digest, &digest.digest(&[data]), signature, Some(salt)))
    }
}

fn with_pss_algorithm<T>(
    limits: Option<Pss>,
    f: impl FnOnce(AlgorithmIdentifierRef<'_>) -> Result<T>,
) -> Result<T> {
    let der = limits.map(Pss::to_parameters).transpose()?;
    let parameters = der.as_deref().map(AnyRef::from_der).transpose();
    f(AlgorithmIdentifierRef {
        oid: RSASSA_PSS,
        parameters: parameters.map_err(malformed)?,
    })
}

fn rsa_algorithm() -> AlgorithmIdentifierRef<'static> {
    AlgorithmIdentifierRef {
        oid: RSA_ENCRYPTION,
        parameters: Some(AnyRef::NULL),
    }
}

fn ec_algorithm(curve: &ObjectIdentifier) -> AlgorithmIdentifierRef<'_> {
    AlgorithmIdentifierRef {
        oid: EC_PUBLIC_KEY,
        parameters: Some(curve.into()),
    }
}

fn ed_algorithm(curve: EdCurve) -> AlgorithmIdentifierRef<'static> {
    AlgorithmIdentifierRef {
        oid: curve.oid(),
        parameters: None,
    }
}

#[derive(Clone)]
pub enum PrivateKey {
    Rsa(RsaPrivateKey),
    RsaPss(RsaPrivateKey, Option<Pss>),
    Ec(EcPrivateKey),
    Ed(EdPrivateKey),
}

impl PrivateKey {
    pub fn public_key(&self) -> Result<PublicKey> {
        Ok(match self {
            Self::Rsa(k) => PublicKey::Rsa(k.public_key()),
            Self::RsaPss(k, limits) => PublicKey::RsaPss(k.public_key(), *limits),
            Self::Ec(k) => PublicKey::Ec(k.public_key().clone()),
            Self::Ed(k) => PublicKey::Ed(k.public_key()?),
        })
    }

    /// `PrivateKeyInfo` of PKCS#8
    pub fn from_der(der: &[u8]) -> Result<Self> {
        let info: PrivateKeyInfoRef<'_> = decode(der)?;
        let key = info.private_key.as_bytes();
        let ed = |curve| {
            no_parameters(&info.algorithm)?;
            let seed: &OctetStringRef = decode(key)?;
            EdPrivateKey::from_seed(curve, seed.as_bytes())
                .map(Self::Ed)
                .map_err(malformed)
        };
        match info.algorithm.oid {
            RSA_ENCRYPTION => {
                null_parameters(&info.algorithm)?;
                RsaPrivateKey::from_der(key)
                    .map(Self::Rsa)
                    .map_err(malformed)
            }
            RSASSA_PSS => {
                let limits = pss_parameters(&info.algorithm)?;
                RsaPrivateKey::from_der(key)
                    .map(|k| Self::RsaPss(k, limits))
                    .map_err(malformed)
            }
            EC_PUBLIC_KEY => {
                Self::from_sec1(key, Some(curve_of_parameters(info.algorithm.parameters)?))
            }
            ED25519 => ed(EdCurve::Ed25519),
            ED448 => ed(EdCurve::Ed448),
            other => Err(unsupported(other)),
        }
    }

    /// `ECPrivateKey` of SEC 1. The curve may be in there, or be known already.
    fn from_sec1(der: &[u8], curve: Option<Curve>) -> Result<Self> {
        let info: Sec1PrivateKey<'_> = decode(der)?;
        let named = info.parameters.and_then(EcParameters::named_curve);
        let curve = match (curve, named) {
            (Some(c), Some(oid)) if c.oid() != oid => {
                return Err(malformed("there are two curves"));
            }
            (Some(c), _) => c,
            (None, Some(oid)) => {
                Curve::from_oid(oid).ok_or_else(|| unsupported(format_args!("the curve {oid}")))?
            }
            (None, None) => return Err(malformed("there is no curve")),
        };
        let key = EcPrivateKey::from_secret(curve, info.private_key).map_err(malformed)?;
        let Some(point) = info.public_key else {
            return Ok(Self::Ec(key));
        };
        let public = EcPublicKey::from_point(curve, point).map_err(malformed)?;
        // Whoever uses the public key would otherwise wonder why nothing fits.
        key.with_public_key(public)
            .map(Self::Ec)
            .ok_or_else(|| malformed("the public key does not belong to the private one"))
    }

    pub fn to_der(&self) -> Result<Erased> {
        let info = |algorithm: AlgorithmIdentifierRef<'_>, key: &[u8]| {
            let key = OctetStringRef::new(key).map_err(malformed)?;
            let der = PrivateKeyInfoRef::new(algorithm, key)
                .to_der()
                .map_err(malformed)?;
            Ok(Erased::from(der))
        };
        match self {
            Self::Rsa(k) => info(rsa_algorithm(), &k.to_der()?),
            Self::RsaPss(k, limits) => with_pss_algorithm(*limits, |a| info(a, &k.to_der()?)),
            Self::Ec(k) => {
                let public = k.public_key();
                let key = Sec1PrivateKey {
                    private_key: k.secret(),
                    parameters: None,
                    public_key: Some(public.point()),
                };
                let key = Erased::from(key.to_der().map_err(malformed)?);
                info(ec_algorithm(&public.curve().oid()), &key)
            }
            Self::Ed(k) => {
                let seed = OctetStringRef::new(k.seed()).map_err(malformed)?;
                let seed = Erased::from(seed.to_der().map_err(malformed)?);
                info(ed_algorithm(k.curve()), &seed)
            }
        }
    }

    /// The first private key in a file, `None` if there is none. `passphrase` is called if it is encrypted, and says what it is.
    pub fn from_pem(
        text: &[u8],
        passphrase: impl FnOnce() -> Result<Erased>,
    ) -> Result<Option<Self>> {
        let Some(block) = pem::blocks(text).find(|b| b.label.ends_with(PRIVATE_KEY)) else {
            return Ok(None);
        };
        if block.headers {
            return Err(unsupported("encryption that is older than PKCS#8"));
        }
        let der = block.data.ok_or_else(|| malformed("it is not base64"))?;
        match block.label {
            PRIVATE_KEY => Self::from_der(&der),
            EC_PRIVATE_KEY => Self::from_sec1(&der, None),
            RSA_PRIVATE_KEY => RsaPrivateKey::from_der(&der)
                .map(Self::Rsa)
                .map_err(malformed),
            ENCRYPTED_PRIVATE_KEY => {
                let info: EncryptedPrivateKeyInfoRef<'_> = decode(&der)?;
                let key = info.decrypt(&*passphrase()?).map_err(malformed)?;
                Self::from_der(key.as_bytes())
            }
            other => Err(unsupported(other)),
        }
        .map(Some)
    }

    /// Not encrypted
    pub fn to_pem(&self) -> Result<Erased> {
        Ok(pem::encode(PRIVATE_KEY, &self.to_der()?))
    }

    /// Signs data as [`PublicKey::verify()`] wants it.
    pub fn sign(&self, digest: Option<Digest>, data: &[u8]) -> Result<Vec<u8>> {
        let d = digest.unwrap_or(match self {
            Self::RsaPss(_, Some(limits)) => limits.digest,
            _ => Digest::Sha256,
        });
        match self {
            Self::Rsa(k) => k.sign(d, &d.digest(&[data])),
            Self::RsaPss(k, limits) => {
                let salt = within(*limits, d, None)?.salt;
                // A short key may not have enough room for as much salt as there is digest.
                let room = (k.public_key().bits() - 1).div_ceil(8);
                let room = room.saturating_sub(d.size() + 2);
                let salt = if limits.is_none() {
                    salt.min(room)
                } else {
                    salt
                };
                k.sign_pss(d, &d.digest(&[data]), salt)
            }
            Self::Ec(k) => k.sign(&d.digest(&[data])),
            Self::Ed(_) if digest.is_some() => Err(Errno::ENOTRECOVERABLE),
            Self::Ed(k) => k.sign(data),
        }
    }

    /// Signs data as [`PublicKey::verify_pss()`] wants it.
    pub fn sign_pss(&self, pss: Pss, data: &[u8]) -> Result<Vec<u8>> {
        let (k, limits) = match self {
            Self::Rsa(k) => (k, None),
            Self::RsaPss(k, limits) => (k, *limits),
            _ => return Err(Errno::ENOTRECOVERABLE),
        };
        let Pss { digest, salt } = within(limits, pss.digest, Some(pss.salt))?;
        k.sign_pss(digest, &digest.digest(&[data]), salt)
    }
}
