//! Signatures of PKCS#7 (RFC 2315) without the data that they are of: for the root hash of dm-verity and for Secure Boot

use der::asn1::{AnyRef, ObjectIdentifier, OctetStringRef};
use der::{Decode, Encode, Tag};
use sd_basic::{Errno, Result};
use spki::AlgorithmIdentifierRef;

use crate::digest::Digest;
use crate::key::{PrivateKey, PublicKey};
use crate::x509::{Certificate, Elements, check_algorithm, malformed};

const DATA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.7.1");
const SIGNED_DATA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.7.2");
const CONTENT_TYPE: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.3");
const MESSAGE_DIGEST: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.4");
const RSA_ENCRYPTION: &str = "1.2.840.113549.1.1.1";
const ECDSA_WITH_SHA256: &str = "1.2.840.10045.4.3.2";

pub(crate) fn digest_oid(digest: Digest) -> Option<ObjectIdentifier> {
    ObjectIdentifier::new(match digest {
        Digest::Sha1 => "1.3.14.3.2.26",
        Digest::Sha256 => "2.16.840.1.101.3.4.2.1",
        Digest::Sha384 => "2.16.840.1.101.3.4.2.2",
        Digest::Sha512 => "2.16.840.1.101.3.4.2.3",
        Digest::Sha224 => "2.16.840.1.101.3.4.2.4",
        Digest::Sha512_224 => "2.16.840.1.101.3.4.2.5",
        Digest::Sha512_256 => "2.16.840.1.101.3.4.2.6",
        Digest::Sha3_224 => "2.16.840.1.101.3.4.2.7",
        Digest::Sha3_256 => "2.16.840.1.101.3.4.2.8",
        Digest::Sha3_384 => "2.16.840.1.101.3.4.2.9",
        Digest::Sha3_512 => "2.16.840.1.101.3.4.2.10",
        // Whoever signs with it today wants to deceive somebody.
        Digest::Md5 | Digest::Sm3 => return None,
    })
    .ok()
}

pub(crate) fn tlv(tag: Tag, content: &[u8]) -> Result<Vec<u8>> {
    AnyRef::new(tag, content)
        .and_then(|a| a.to_der())
        .map_err(malformed)
}

pub(crate) fn context(number: u32, content: &[u8]) -> Result<Vec<u8>> {
    let number = der::TagNumber(number);
    tlv(
        Tag::ContextSpecific {
            constructed: true,
            number,
        },
        content,
    )
}

/// Signs data with SHA-256, without attributes, but with the certificate. `ENOTRECOVERABLE` if key and certificate do not belong
/// together, `EOPNOTSUPP` for a kind of key that PKCS#7 has no name for.
pub fn sign_detached(certificate: &Certificate, key: &PrivateKey, data: &[u8]) -> Result<Vec<u8>> {
    if certificate.public_key()? != key.public_key()? {
        log_debug!("The certificate is one for another key.");
        return Err(Errno::ENOTRECOVERABLE);
    }
    let null = |oid: &str| tlv(Tag::Sequence, &[&oid_der(oid)?[..], &[5, 0]].concat());
    let digest_algorithm = null("2.16.840.1.101.3.4.2.1")?;
    let signature_algorithm = match key {
        PrivateKey::Rsa(_) => null(RSA_ENCRYPTION)?,
        PrivateKey::Ec(_) => tlv(Tag::Sequence, &oid_der(ECDSA_WITH_SHA256)?)?,
        PrivateKey::RsaPss(..) | PrivateKey::Ed(_) => return Err(Errno::EOPNOTSUPP),
    };
    let signature = tlv(Tag::OctetString, &key.sign(Some(Digest::Sha256), data)?)?;
    let issuer_and_serial = tlv(
        Tag::Sequence,
        &[certificate.issuer(), certificate.serial()].concat(),
    )?;
    let version = [2, 1, 1];
    let signer = tlv(
        Tag::Sequence,
        &[
            &version[..],
            &issuer_and_serial,
            &digest_algorithm,
            &signature_algorithm,
            &signature,
        ]
        .concat(),
    )?;
    let signed_data = tlv(
        Tag::Sequence,
        &[
            &version[..],
            &tlv(Tag::Set, &digest_algorithm)?,
            &tlv(Tag::Sequence, &DATA.to_der().map_err(malformed)?)?,
            &context(0, certificate.der())?,
            &tlv(Tag::Set, &signer)?,
        ]
        .concat(),
    )?;
    tlv(
        Tag::Sequence,
        &[
            SIGNED_DATA.to_der().map_err(malformed)?,
            context(0, &signed_data)?,
        ]
        .concat(),
    )
}

fn oid_der(oid: &str) -> Result<Vec<u8>> {
    ObjectIdentifier::new(oid)
        .map_err(malformed)?
        .to_der()
        .map_err(malformed)
}

struct Signer<'a> {
    issuer: &'a [u8],
    serial: &'a [u8],
    digest: Digest,
    /// What was signed in place of the data, if there are any
    attributes: Option<AnyRef<'a>>,
    signature: &'a [u8],
}

impl<'a> Signer<'a> {
    /// `EOPNOTSUPP` if the digest algorithm is not known.
    fn parse(info: AnyRef<'a>) -> Result<Self> {
        let mut info = Elements::of(info, Tag::Sequence)?;
        info.integer()?;
        let mut who = Elements::of(info.next()?, Tag::Sequence)?;
        let (issuer, serial) = (who.next_whole(Tag::Sequence)?, who.integer()?);
        who.finish()?;
        let digest = digest_of(&info.next()?)?;
        let attributes = info.optional(0, true)?;
        // The type of the key says it again.
        check_algorithm(info.next()?)?;
        let signature = info.next::<&OctetStringRef>()?.as_bytes();
        info.optional(1, true)?;
        info.finish()?;
        Ok(Self {
            issuer,
            serial,
            digest,
            attributes,
            signature,
        })
    }

    fn verify(&self, key: &PublicKey, data: &[u8]) -> Result<bool> {
        // PKCS#7 has no signatures that are made without a digest, and no parameters for PSS.
        if matches!(key, PublicKey::Ed(_) | PublicKey::RsaPss(..)) {
            return Ok(false);
        }
        let Some(attributes) = self.attributes else {
            return key.verify(Some(self.digest), self.signature, data);
        };
        if !self.attributes_are_of(attributes, data)? {
            return Ok(false);
        }
        // They are signed as the set that they are, and not as the element that the context has made of them.
        let signed = tlv(Tag::Set, attributes.value())?;
        key.verify(Some(self.digest), self.signature, &signed)
    }

    /// Whether the attributes have the digest of the data, and say that it is data. Each of them only once, or else it would be
    /// open which one counts.
    fn attributes_are_of(&self, attributes: AnyRef<'a>, data: &[u8]) -> Result<bool> {
        let (mut digests, mut types) = (Vec::new(), Vec::new());
        let content = tlv(Tag::Set, attributes.value())?;
        let mut all = Elements::of(AnyRef::from_der(&content).map_err(malformed)?, Tag::Set)?;
        while !all.is_finished() {
            let mut attribute = Elements::of(all.next()?, Tag::Sequence)?;
            let oid = attribute.oid()?;
            let mut values = Elements::of(attribute.next()?, Tag::Set)?;
            attribute.finish()?;
            match oid {
                MESSAGE_DIGEST => {
                    digests.push(values.next::<&OctetStringRef>()?.as_bytes().to_vec())
                }
                CONTENT_TYPE => types.push(values.oid()?),
                _ => continue,
            }
            values.finish()?;
        }
        Ok(digests == [self.digest.digest(&[data])] && types == [DATA])
    }
}

pub(crate) fn digest_of(algorithm: &AlgorithmIdentifierRef<'_>) -> Result<Digest> {
    if algorithm.parameters.is_some_and(|p| !p.is_null()) {
        return Err(malformed("a digest algorithm has no parameters"));
    }
    Digest::ALL
        .into_iter()
        .find(|d| digest_oid(*d) == Some(algorithm.oid))
        .ok_or_else(|| {
            log_debug!("Unknown digest algorithm {}", algorithm.oid);
            Errno::EOPNOTSUPP
        })
}

/// Whether this is a signature of the data, and all who signed it are among the certificates. Neither what else the certificates say
/// is checked, nor who issued them, and those in the signature are ignored. `EINVAL` if it is not a signature in DER.
pub fn verify_detached(
    signature: &[u8],
    data: &[u8],
    certificates: &[Certificate],
) -> Result<bool> {
    let refuse = |why: &str| {
        log_debug!("Userspace PKCS#7 validation failed: {why}");
        Ok(false)
    };
    let signed_data = parse_signed_data(signature).map_err(|_logged| Errno::EINVAL)?;
    let Some(signed_data) = signed_data else {
        return refuse("not a detached signature of data");
    };
    if signed_data.signers.is_empty() {
        return refuse("nobody has signed it");
    }
    for signer in signed_data.signers {
        let signer = match Signer::parse(signer) {
            Ok(s) => s,
            Err(Errno::EOPNOTSUPP) => return refuse("unknown digest algorithm"),
            Err(_logged) => return Err(Errno::EINVAL),
        };
        if !signed_data.digests.contains(&signer.digest) {
            return refuse("a digest algorithm that is not announced");
        }
        let Some(certificate) = certificates
            .iter()
            .find(|c| c.issuer() == signer.issuer && c.serial() == signer.serial)
        else {
            return refuse("a signer whose certificate we do not have");
        };
        let Ok(key) = certificate.public_key() else {
            return refuse("a certificate whose key we cannot use");
        };
        if !signer.verify(&key, data).unwrap_or(false) {
            return refuse("wrong signature");
        }
    }
    Ok(true)
}

struct SignedData<'a> {
    /// Those that we know
    digests: Vec<Digest>,
    signers: Vec<AnyRef<'a>>,
}

/// `None` if it is something else than a signature of data that is not in there.
fn parse_signed_data(der: &[u8]) -> Result<Option<SignedData<'_>>> {
    let (mut info, _) = Elements::of_first(der)?;
    if info.oid()? != SIGNED_DATA {
        return Ok(None);
    }
    let content = info
        .optional(0, true)?
        .ok_or_else(|| malformed("there is nothing in it"))?;
    info.finish()?;
    let (mut data, all) = Elements::of_first(content.value())?;
    if all.len() != content.value().len() {
        return Err(malformed("there is something after it"));
    }
    data.integer()?;
    let (mut digests, mut algorithms) = (Vec::new(), Elements::of(data.next()?, Tag::Set)?);
    while !algorithms.is_finished() {
        match digest_of(&algorithms.next()?) {
            Err(Errno::EOPNOTSUPP) => {}
            d => digests.push(d?),
        }
    }
    let mut inner = Elements::of(data.next()?, Tag::Sequence)?;
    let is_data = inner.oid()? == DATA;
    // With other data in there it would be open which one the signature is of.
    let detached = inner.is_finished();
    // We do not use them, but they have to be some.
    if let Some(certificates) = data.optional(0, true)? {
        let mut rest = certificates.value();
        while !rest.is_empty() {
            let certificate = Certificate::from_der(rest)?;
            rest = &rest[certificate.der().len()..];
        }
    }
    if data.optional(1, true)?.is_some() {
        return Err(malformed("nobody here would look at a revocation list"));
    }
    let (mut signers, mut infos) = (Vec::new(), Elements::of(data.next()?, Tag::Set)?);
    while !infos.is_finished() {
        signers.push(infos.next()?);
    }
    data.finish()?;
    Ok((is_data && detached).then_some(SignedData { digests, signers }))
}
