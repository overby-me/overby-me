//! Certificates as GnuTLS and OpenSSL see them, which is more lenient than rustls-webpki: version 1, no
//! alternative names, trusting a certificate that is not a CA. The signatures are up to rustls' provider.

use std::collections::BTreeSet;
use std::net::IpAddr;

use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use sd_basic::hexdecoct::hexmem;

use crate::tls_libcrypto;

const MAX_DEPTH: usize = 16;
/// How many signatures one chain may cost, since who sends it also chooses what to look at.
const MAX_SIGNATURES: usize = 100;
/// How often one chain may have a name compared with a constraint, for the same reason. OpenSSL's NAME_CHECK_MAX
const MAX_NAME_CHECKS: usize = 1 << 20;

const SEQUENCE: u8 = 0x30;
const SET: u8 = 0x31;
const BOOLEAN: u8 = 0x01;
const INTEGER: u8 = 0x02;
const BIT_STRING: u8 = 0x03;
const OCTET_STRING: u8 = 0x04;
const OID: u8 = 0x06;
const UTF8_STRING: u8 = 0x0c;
const NUMERIC_STRING: u8 = 0x12;
const PRINTABLE_STRING: u8 = 0x13;
const TELETEX_STRING: u8 = 0x14;
const IA5_STRING: u8 = 0x16;
const UTC_TIME: u8 = 0x17;
const GENERALIZED_TIME: u8 = 0x18;
const UNIVERSAL_STRING: u8 = 0x1c;
const BMP_STRING: u8 = 0x1e;

const OID_COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];
const OID_EMAIL_ADDRESS: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 1, 9, 1];
const EC_PUBLIC_KEY: &[u8] = &[6, 7, 0x2a, 0x86, 0x48, 0xce, 0x3d, 2, 1];
pub const OID_SERVER_AUTH: &[u8] = &[0x2b, 6, 1, 5, 5, 7, 3, 1];
/// What it was called when servers needed a permission for strong ciphers, by Microsoft and Netscape.
const OIDS_SERVER_GATED: [&[u8]; 2] = [
    &[0x2b, 6, 1, 4, 1, 0x82, 0x37, 10, 3, 3],
    &[0x60, 0x86, 0x48, 1, 0x86, 0xf8, 0x42, 4, 1],
];

const KEY_USAGE_DIGITAL_SIGNATURE: u8 = 0x80;
/// Any of them is good for one of the ways to begin a connection: that one, key encipherment and key agreement.
const KEY_USAGE_TLS: u8 = 0x80 | 0x20 | 0x08;
const KEY_USAGE_CERT_SIGN: u8 = 0x04;

/// Whose idea of a good certificate counts: the one that the program uses in C.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Library {
    /// Of libmicrohttpd: the servers.
    GnuTls,
    /// Of libcurl: the clients.
    OpenSsl,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyKind {
    Rsa,
    /// Only for signatures with this padding.
    RsaPss,
    P224,
    P256,
    P384,
    P521,
    Ed25519,
    Ed448,
    Other,
}

/// What is wrong with a chain, in the order of what matters most.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum VerifyError {
    Malformed,
    UnknownIssuer,
    SelfSigned,
    SelfSignedInChain,
    NotACa,
    PathLength,
    KeyUsage,
    /// Not among the permitted names.
    NameConstraints,
    ExcludedName,
    MalformedConstraint,
    Purpose,
    UnknownCriticalExtension,
    UnsupportedAlgorithm,
    /// The key of a CA is too short.
    WeakCaKey,
    /// That of the first certificate.
    WeakKey,
    BadSignature,
    NotYetValid,
    Expired,
}

impl VerifyError {
    /// `gnutls_certificate_verification_status_print()`
    pub fn gnutls_status(self) -> &'static str {
        match self {
            Self::Malformed | Self::UnknownIssuer | Self::SelfSigned | Self::SelfSignedInChain => {
                "The certificate issuer is unknown. "
            }
            Self::NotACa => "The certificate issuer is not a CA. ",
            Self::PathLength
            | Self::KeyUsage
            | Self::NameConstraints
            | Self::ExcludedName
            | Self::MalformedConstraint => {
                "The certificate chain violates the signer's constraints. "
            }
            Self::Purpose => "The certificate chain does not match the intended purpose. ",
            Self::UnknownCriticalExtension => {
                "The certificate contains an unknown critical extension. "
            }
            Self::UnsupportedAlgorithm | Self::WeakCaKey | Self::WeakKey => {
                "The certificate chain uses insecure algorithm. "
            }
            Self::BadSignature => "The signature in the certificate is invalid. ",
            Self::NotYetValid => "The certificate chain uses not yet valid certificate. ",
            Self::Expired => "The certificate chain uses expired certificate. ",
        }
    }

    /// `X509_verify_cert_error_string()`, and the number of the error
    pub fn openssl_status(self) -> (&'static str, u32) {
        match self {
            Self::Malformed => ("unspecified certificate verification error", 1),
            Self::UnknownIssuer => ("unable to get local issuer certificate", 20),
            Self::SelfSigned => ("self-signed certificate", 18),
            Self::SelfSignedInChain => ("self-signed certificate in certificate chain", 19),
            Self::NotACa => ("invalid CA certificate", 79),
            Self::PathLength => ("path length constraint exceeded", 25),
            Self::KeyUsage => ("key usage does not include certificate signing", 32),
            Self::NameConstraints => ("permitted subtree violation", 47),
            Self::ExcludedName => ("excluded subtree violation", 48),
            Self::MalformedConstraint => ("unsupported or invalid name syntax", 53),
            Self::Purpose => ("unsuitable certificate purpose", 26),
            Self::UnknownCriticalExtension => ("unhandled critical extension", 34),
            Self::UnsupportedAlgorithm => ("CA signature digest algorithm too weak", 68),
            Self::WeakCaKey => ("CA certificate key too weak", 67),
            Self::WeakKey => ("EE certificate key too weak", 66),
            Self::BadSignature => ("certificate signature failure", 7),
            Self::NotYetValid => ("certificate is not yet valid", 9),
            Self::Expired => ("certificate has expired", 10),
        }
    }
}

/// A sequence of DER values.
#[derive(Clone, Copy)]
struct Der<'a>(&'a [u8]);

struct Value<'a> {
    tag: u8,
    content: &'a [u8],
    /// Including tag and length
    whole: &'a [u8],
}

impl<'a> Der<'a> {
    fn value(&mut self) -> Option<Value<'a>> {
        let data = self.0;
        let (tag, first) = (*data.first()?, *data.get(1)? as usize);
        // Nothing in a certificate has a tag of more than one byte.
        if tag & 0x1f == 0x1f {
            return None;
        }
        let (header, len) = match first {
            ..=0x7f => (2, first),
            0x81..=0x84 => {
                let digits = data.get(2..2 + (first & 0x7f))?;
                (
                    2 + digits.len(),
                    digits.iter().fold(0usize, |n, d| n << 8 | *d as usize),
                )
            }
            _ => return None,
        };
        let end = header.checked_add(len)?;
        let content = data.get(header..end)?;
        self.0 = &data[end..];
        Some(Value {
            tag,
            content,
            whole: &data[..end],
        })
    }

    fn expect(&mut self, tag: u8) -> Option<Value<'a>> {
        self.value().filter(|v| v.tag == tag)
    }

    fn optional(&mut self, tag: u8) -> Option<Value<'a>> {
        if self.0.first() == Some(&tag) {
            self.value()
        } else {
            None
        }
    }
}

/// `None` as an item stands for a syntax error, after which there is nothing more.
impl<'a> Iterator for Der<'a> {
    type Item = Option<Value<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.0.is_empty() {
            return None;
        }
        let v = self.value();
        if v.is_none() {
            self.0 = &[];
        }
        Some(v)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Attribute {
    oid: Vec<u8>,
    tag: u8,
    value: Vec<u8>,
    whole: Vec<u8>,
}

/// Relative distinguished names, most of which have one attribute.
type Name = Vec<Vec<Attribute>>;

fn parse_name(name: &[u8]) -> Option<Name> {
    Der(name)
        .map(|rdn| {
            let rdn = rdn.filter(|v| v.tag == SET)?;
            Der(rdn.content)
                .map(|a| {
                    let mut a = Der(a.filter(|v| v.tag == SEQUENCE)?.content);
                    let (oid, value) = (a.expect(OID)?, a.value()?);
                    Some(Attribute {
                        oid: oid.content.to_vec(),
                        tag: value.tag,
                        value: value.content.to_vec(),
                        whole: value.whole.to_vec(),
                    })
                })
                .collect()
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum GeneralName {
    Email(Vec<u8>),
    Dns(Vec<u8>),
    Ip(Vec<u8>),
    Directory(Name),
    /// Of a kind that we do not look at, given by its tag.
    Other(u8),
}

fn parse_general_name(v: &Value<'_>) -> Option<GeneralName> {
    Some(match v.tag {
        0x81 => GeneralName::Email(v.content.to_vec()),
        0x82 => GeneralName::Dns(v.content.to_vec()),
        0x87 => GeneralName::Ip(v.content.to_vec()),
        0xa4 => GeneralName::Directory(parse_name(Der(v.content).expect(SEQUENCE)?.content)?),
        0xa0 | 0xa3 | 0xa5 | 0x86 | 0x88 => GeneralName::Other(v.tag),
        _ => return None,
    })
}

#[derive(Clone, Debug, Default)]
struct NameConstraints {
    permitted: Vec<GeneralName>,
    excluded: Vec<GeneralName>,
}

#[derive(Clone, Debug)]
pub struct Certificate {
    der: Vec<u8>,
    tbs: Vec<u8>,
    version: u8,
    /// The contents of the algorithm identifiers, as `pki_types::AlgorithmIdentifier` has them.
    signature_algorithm: Vec<u8>,
    signature: Vec<u8>,
    serial: Vec<u8>,
    key_algorithm: Vec<u8>,
    key: Vec<u8>,
    key_info: Vec<u8>,
    issuer: Vec<u8>,
    subject: Vec<u8>,
    subject_name: Name,
    not_before: i64,
    not_after: i64,
    basic_constraints: Option<(bool, Option<u64>)>,
    key_usage: Option<u8>,
    purposes: Option<Vec<Vec<u8>>>,
    alternative_names: Vec<GeneralName>,
    name_constraints: Option<NameConstraints>,
    /// Tell apart CAs of the same name.
    subject_key_id: Option<Vec<u8>>,
    authority_key_id: Option<Vec<u8>>,
    /// Name and serial number that the certificate of the issuer has itself
    authority_issuer: Option<Vec<u8>>,
    authority_serial: Option<Vec<u8>>,
    unknown_critical_extension: bool,
}

/// Seconds since the epoch
fn parse_time(v: &Value<'_>) -> Option<i64> {
    let digits = v.content.strip_suffix(b"Z")?;
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let number = |a: usize, b: usize| {
        digits
            .get(a..b)
            .map(|d| d.iter().fold(0i64, |n, c| n * 10 + i64::from(c - b'0')))
    };
    let (year, rest) = match (v.tag, digits.len()) {
        (UTC_TIME, 12) => {
            let y = number(0, 2)?;
            (if y < 50 { 2000 + y } else { 1900 + y }, 2)
        }
        (GENERALIZED_TIME, 14) => (number(0, 4)?, 4),
        _ => return None,
    };
    let mut fields = (0..5).map(|i| number(rest + 2 * i, rest + 2 * i + 2));
    let mut field = |min, max| fields.next()?.filter(|n| (min..=max).contains(n));
    let (month, day) = (field(1, 12)?, field(1, 31)?);
    let (hour, minute, second) = (field(0, 23)?, field(0, 59)?, field(0, 60)?);

    // Days of the proleptic Gregorian calendar, with years that begin in March.
    let y = if month <= 2 { year - 1 } else { year };
    let (era, day_of_year) = (
        y.div_euclid(400),
        (153 * ((month + 9) % 12) + 2) / 5 + day - 1,
    );
    let year_of_era = y.rem_euclid(400);
    let days = era * 146097 + year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year
        - 719468;
    Some(days * 86400 + hour * 3600 + minute * 60 + second)
}

fn parse_bit_string(v: &Value<'_>) -> Option<Vec<u8>> {
    // Keys and signatures always are whole bytes.
    v.content.strip_prefix(&[0]).map(<[u8]>::to_vec)
}

/// Whether nobody trusts the digest of this algorithm for signatures anymore.
fn has_weak_digest(algorithm: &[u8]) -> bool {
    const PKCS1: &[u8] = &[6, 9, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 1, 1];
    const ECDSA_SHA1: &[u8] = &[6, 7, 0x2a, 0x86, 0x48, 0xce, 0x3d, 4, 1];
    const SHA1: &[u8] = &[6, 5, 0x2b, 0x0e, 3, 2, 0x1a];
    match algorithm.strip_prefix(PKCS1) {
        // MD2, MD5 and SHA-1
        Some([2 | 4 | 5, ..]) => true,
        // PSS has the digest among its parameters, the default being SHA-1.
        Some([10, rest @ ..]) => {
            !Der(rest)
                .expect(SEQUENCE)
                .is_some_and(|p| p.content.starts_with(&[0xa0]))
                || rest.windows(SHA1.len()).any(|w| w == SHA1)
        }
        _ => algorithm.starts_with(ECDSA_SHA1),
    }
}

impl Certificate {
    pub fn from_der(der: &[u8]) -> Option<Self> {
        let mut certificate = Der(Der(der).expect(SEQUENCE)?.content);
        let tbs = certificate.expect(SEQUENCE)?;
        let signature_algorithm = certificate.expect(SEQUENCE)?.content.to_vec();
        let signature = parse_bit_string(&certificate.expect(BIT_STRING)?)?;

        let mut t = Der(tbs.content);
        let version = match t.optional(0xa0) {
            Some(v) => *Der(v.content).expect(INTEGER)?.content.first()?,
            None => 0,
        };
        let serial = t.expect(INTEGER)?.content.to_vec();
        if t.expect(SEQUENCE)?.content != signature_algorithm {
            return None;
        }
        let issuer = t.expect(SEQUENCE)?.content.to_vec();
        let mut validity = Der(t.expect(SEQUENCE)?.content);
        let not_before = parse_time(&validity.value()?)?;
        let not_after = parse_time(&validity.value()?)?;
        let subject = t.expect(SEQUENCE)?.content.to_vec();
        let key_info = t.expect(SEQUENCE)?;
        let mut k = Der(key_info.content);
        let key_algorithm = k.expect(SEQUENCE)?.content.to_vec();
        let key = parse_bit_string(&k.expect(BIT_STRING)?)?;
        // The unique identifiers, which nobody uses.
        t.optional(0x81);
        t.optional(0x82);

        let mut c = Self {
            der: der.to_vec(),
            tbs: tbs.whole.to_vec(),
            version,
            signature_algorithm,
            signature,
            serial,
            key_algorithm,
            key,
            key_info: key_info.whole.to_vec(),
            issuer,
            subject_name: parse_name(&subject)?,
            subject,
            not_before,
            not_after,
            basic_constraints: None,
            key_usage: None,
            purposes: None,
            alternative_names: Vec::new(),
            name_constraints: None,
            subject_key_id: None,
            authority_key_id: None,
            authority_issuer: None,
            authority_serial: None,
            unknown_critical_extension: false,
        };
        if let Some(extensions) = t.optional(0xa3) {
            let mut seen = BTreeSet::new();
            for e in Der(Der(extensions.content).expect(SEQUENCE)?.content) {
                let e = Der(e.filter(|v| v.tag == SEQUENCE)?.content);
                // OpenSSL reads one that has an extension twice, but then nobody knows which one counts.
                if !seen.insert(Der(e.0).expect(OID)?.content) {
                    return None;
                }
                c.parse_extension(e)?;
            }
        }
        // Only a CA has somebody to constrain.
        let is_ca = matches!(c.basic_constraints, Some((true, _)));
        (is_ca || c.name_constraints.is_none()).then_some(c)
    }

    pub fn der(&self) -> &[u8] {
        &self.der
    }

    pub fn key_kind(&self) -> KeyKind {
        match self.key_algorithm.as_slice() {
            [6, 9, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 1, 1, 1, ..] => KeyKind::Rsa,
            [6, 9, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 1, 1, 10, ..] => KeyKind::RsaPss,
            [6, 7, 0x2a, 0x86, 0x48, 0xce, 0x3d, 2, 1, curve @ ..] => match curve {
                [6, 8, 0x2a, 0x86, 0x48, 0xce, 0x3d, 3, 1, 7] => KeyKind::P256,
                [6, 5, 0x2b, 0x81, 4, 0, 0x21] => KeyKind::P224,
                [6, 5, 0x2b, 0x81, 4, 0, 0x22] => KeyKind::P384,
                [6, 5, 0x2b, 0x81, 4, 0, 0x23] => KeyKind::P521,
                _ => KeyKind::Other,
            },
            [6, 3, 0x2b, 0x65, 0x70] => KeyKind::Ed25519,
            [6, 3, 0x2b, 0x65, 0x71] => KeyKind::Ed448,
            _ => KeyKind::Other,
        }
    }

    /// The length of the modulus
    fn rsa_bits(&self) -> usize {
        let n = Der(&self.key)
            .expect(SEQUENCE)
            .and_then(|k| Der(k.content).expect(INTEGER));
        let n = n.map(|n| n.content).unwrap_or_default();
        let zeros = n.iter().take_while(|b| **b == 0).count();
        let first = n.get(zeros).map_or(0, |b| b.leading_zeros() as usize);
        (n.len() - zeros) * 8 - first
    }

    /// Whether it has an RSA key that is shorter than what ring takes.
    pub fn has_short_rsa_key(&self) -> bool {
        self.key_kind() == KeyKind::Rsa && self.rsa_bits() < 2048
    }

    /// Whether the curve is given by its numbers, and not by its name.
    fn has_nameless_curve(&self) -> bool {
        self.key_algorithm
            .strip_prefix(EC_PUBLIC_KEY)
            .is_some_and(|curve| curve.first() != Some(&OID))
    }

    /// Whether the key is long enough.
    pub fn is_strong(&self, library: Library) -> bool {
        match (self.key_kind(), library) {
            (KeyKind::Rsa | KeyKind::RsaPss, Library::GnuTls) => self.rsa_bits() >= 1024,
            (KeyKind::Rsa | KeyKind::RsaPss, Library::OpenSsl) => self.rsa_bits() >= 2048,
            // Whoever describes the curve himself could have chosen one on which he knows more than others.
            (KeyKind::Other, _) if self.has_nameless_curve() => false,
            // GnuTLS does not know any other curve. OpenSSL does, and an elliptic curve has to have as many bits as P-224.
            (KeyKind::Other, Library::GnuTls) => false,
            (KeyKind::Other, Library::OpenSsl) => tls_libcrypto::key_bits(self) >= 224,
            _ => true,
        }
    }

    /// Whether `issuer` has signed it.
    fn verify_signed_by(
        &self,
        issuer: &Self,
        algorithms: &WebPkiSupportedAlgorithms,
        library: Library,
    ) -> Result<(), VerifyError> {
        if has_weak_digest(&self.signature_algorithm) {
            return Err(VerifyError::UnsupportedAlgorithm);
        }
        if !issuer.is_strong(library) {
            return Err(VerifyError::WeakCaKey);
        }
        let candidates: Vec<_> = algorithms
            .all
            .iter()
            .copied()
            .filter(|a| a.signature_alg_id().as_ref() == self.signature_algorithm)
            .filter(|a| a.public_key_alg_id().as_ref() == issuer.key_algorithm)
            .collect();
        let good = if candidates.is_empty() || issuer.has_short_rsa_key() {
            tls_libcrypto::verify_certificate(self, issuer)
                .ok_or(VerifyError::UnsupportedAlgorithm)?
        } else {
            issuer.verify_signature(&candidates, &self.tbs, &self.signature)
        };
        if good {
            Ok(())
        } else {
            Err(VerifyError::BadSignature)
        }
    }

    fn parse_extension(&mut self, mut e: Der<'_>) -> Option<()> {
        let oid = e.expect(OID)?.content;
        let critical = e.optional(BOOLEAN).is_some_and(|v| v.content != [0]);
        let mut value = Der(e.expect(OCTET_STRING)?.content);
        match oid {
            [0x55, 0x1d, 0x13] => {
                let mut v = Der(value.expect(SEQUENCE)?.content);
                let ca = v.optional(BOOLEAN).is_some_and(|v| v.content != [0]);
                let path_length = v
                    .optional(INTEGER)
                    .map(|v| v.content.iter().fold(0u64, |n, d| n << 8 | u64::from(*d)));
                self.basic_constraints = Some((ca, path_length));
            }
            [0x55, 0x1d, 0x0f] => {
                let bits = value.expect(BIT_STRING)?.content;
                self.key_usage = Some(bits.get(1).copied().unwrap_or(0));
            }
            [0x55, 0x1d, 0x25] => {
                self.purposes = Some(
                    Der(value.expect(SEQUENCE)?.content)
                        .map(|v| Some(v.filter(|v| v.tag == OID)?.content.to_vec()))
                        .collect::<Option<_>>()?,
                );
            }
            [0x55, 0x1d, 0x11] => {
                self.alternative_names = Der(value.expect(SEQUENCE)?.content)
                    .map(|v| parse_general_name(&v?))
                    .collect::<Option<_>>()?;
            }
            [0x55, 0x1d, 0x1e] => {
                let mut v = Der(value.expect(SEQUENCE)?.content);
                // One of the lists has to be there, and an empty one would leave open what it means.
                let mut subtrees = |tag| match v.optional(tag) {
                    Some(v) => Der(v.content)
                        .map(|s| parse_general_name(&Der(s?.content).value()?))
                        .collect::<Option<Vec<_>>>()
                        .filter(|l| !l.is_empty()),
                    None => Some(Vec::new()),
                };
                let (permitted, excluded) = (subtrees(0xa0)?, subtrees(0xa1)?);
                if permitted.is_empty() && excluded.is_empty() {
                    return None;
                }
                self.name_constraints = Some(NameConstraints {
                    permitted,
                    excluded,
                });
            }
            // Neither of these may be critical. OpenSSL does not know them then.
            [0x55, 0x1d, 0x0e] if !critical => {
                self.subject_key_id = Some(value.expect(OCTET_STRING)?.content.to_vec())
            }
            [0x55, 0x1d, 0x23] if !critical => {
                let mut v = Der(value.expect(SEQUENCE)?.content);
                self.authority_key_id = v.optional(0x80).map(|v| v.content.to_vec());
                let names = v.optional(0xa1);
                let name = names.and_then(|names| {
                    let mut names = Der(names.content).flatten();
                    names.find_map(|n| match n.tag {
                        0xa4 => Some(Der(n.content).expect(SEQUENCE)?.content.to_vec()),
                        _ => None,
                    })
                });
                self.authority_issuer = name;
                self.authority_serial = v.optional(0x82).map(|v| v.content.to_vec());
            }
            // Certificate policies do not change what we do, thus we may say that we know them.
            [0x55, 0x1d, 0x20] => {}
            _ => self.unknown_critical_extension |= critical,
        }
        Some(())
    }

    /// Whether this can be the issuer of `c`.
    fn matches_issuer_of(&self, c: &Self, library: Library) -> bool {
        let same = |a: &Option<Vec<u8>>, b: &Option<Vec<u8>>| match (a, b) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        self.subject == c.issuer
            && same(&self.subject_key_id, &c.authority_key_id)
            // GnuTLS does not mind a CA that has got a new number.
            && (library == Library::GnuTls
                || same(&Some(self.issuer.clone()), &c.authority_issuer)
                    && same(&Some(self.serial.clone()), &c.authority_serial))
    }

    /// Whether it is the end of a chain by its own account. As in OpenSSL the signature is not looked at, only whether the key could
    /// have made it.
    fn signs_itself(&self, library: Library) -> bool {
        const RSA: &[u8] = &[6, 9, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 1, 1];
        const ECDSA: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 4];
        const DSA: &[u8] = &[6, 7, 0x2a, 0x86, 0x48, 0xce, 0x38, 4, 1];
        let (key, signature) = (&self.key_algorithm, &self.signature_algorithm);
        let fits = match self.key_kind() {
            KeyKind::Rsa => signature.starts_with(RSA),
            _ if key.starts_with(EC_PUBLIC_KEY) => signature.get(2..8) == Some(ECDSA),
            _ if key.starts_with(DSA) => true,
            // These are for one kind of signature, whose name they have.
            _ => {
                let oid = |a: &[u8]| Der(a).expect(OID).map(|v| v.content.to_vec());
                oid(key) == oid(signature)
            }
        };
        fits && self.matches_issuer_of(self, library)
    }

    fn self_issued(&self) -> bool {
        self.subject == self.issuer
    }

    /// `gnutls_x509_crt_get_dn()`. `None` if there is no name, or none that can be written down.
    pub fn distinguished_name(&self) -> Option<String> {
        let rdns: Vec<String> = self
            .subject_name
            .iter()
            .map(|rdn| {
                rdn.iter()
                    .map(attribute_to_string)
                    .collect::<Option<Vec<_>>>()
                    .map(|a| a.join("+"))
            })
            .collect::<Option<_>>()?;
        (!rdns.is_empty()).then(|| rdns.join(","))
    }

    /// The last one, which is the most specific one.
    pub fn common_name(&self) -> Option<String> {
        let a = self
            .subject_name
            .iter()
            .flatten()
            .rev()
            .find(|a| a.oid == OID_COMMON_NAME)?;
        attribute_value_to_utf8(a)
    }

    /// What curl's `ossl_verifyhost()` says about the server that `host` should be.
    pub fn verify_host(&self, host: &str) -> Result<(), String> {
        let address: Option<IpAddr> = host.parse().ok();
        let what = match address {
            None => "hostname",
            Some(IpAddr::V4(_)) => "IPv4 address",
            Some(IpAddr::V6(_)) => "IPv6 address",
        };
        let mut named = false;
        for name in &self.alternative_names {
            let matches = match (name, address) {
                (GeneralName::Dns(pattern), None) => hostcheck(pattern, host),
                (GeneralName::Ip(ip), Some(IpAddr::V4(a))) => a.octets()[..] == ip[..],
                (GeneralName::Ip(ip), Some(IpAddr::V6(a))) => a.octets()[..] == ip[..],
                _ => false,
            };
            if matches {
                return Ok(());
            }
            named |= matches!(name, GeneralName::Dns(_) | GeneralName::Ip(_));
        }
        if named {
            return Err(format!(
                "SSL: no alternative certificate subject name matches target {what} '{host}'"
            ));
        }
        let Some(cn) = self.common_name() else {
            return Err("SSL: unable to obtain common name from peer certificate".into());
        };
        if cn.contains('\0') {
            return Err("SSL: illegal cert name field".into());
        }
        if !hostcheck(cn.as_bytes(), host) {
            return Err(format!(
                "SSL: certificate subject name '{cn}' does not match target hostname '{host}'"
            ));
        }
        Ok(())
    }

    /// `X509_check_host()` with `X509_CHECK_FLAG_NO_PARTIAL_WILDCARDS`, as OpenSSL 4 has it: the common name does not count.
    /// Before, it did if there was no other name.
    pub fn check_host(&self, host: &str) -> bool {
        self.alternative_names
            .iter()
            .any(|n| matches!(n, GeneralName::Dns(name) if hostcheck_openssl(name, host)))
    }

    /// `X509_check_ip()`
    pub fn check_ip(&self, address: IpAddr) -> bool {
        self.alternative_names.iter().any(|n| match (n, address) {
            (GeneralName::Ip(ip), IpAddr::V4(a)) => a.octets()[..] == ip[..],
            (GeneralName::Ip(ip), IpAddr::V6(a)) => a.octets()[..] == ip[..],
            _ => false,
        })
    }

    /// The algorithms that `message` can have been signed with, given the key.
    pub fn verify_signature(
        &self,
        algorithms: &[&'static dyn rustls::pki_types::SignatureVerificationAlgorithm],
        message: &[u8],
        signature: &[u8],
    ) -> bool {
        algorithms
            .iter()
            .filter(|a| a.public_key_alg_id().as_ref() == self.key_algorithm)
            .any(|a| a.verify_signature(&self.key, message, signature).is_ok())
    }

    /// Whether its signature is not worth anything, that of somebody who signs for himself aside.
    pub fn has_weak_signature(&self) -> bool {
        !self.self_issued() && has_weak_digest(&self.signature_algorithm)
    }

    /// Whether the key is there for handshakes, and not only for certificates.
    pub fn allows_digital_signature(&self) -> bool {
        self.key_usage
            .is_none_or(|u| u & KEY_USAGE_DIGITAL_SIGNATURE != 0)
    }

    pub fn key_info(&self) -> &[u8] {
        &self.key_info
    }

    fn verify_alone(&self, now: i64) -> Result<(), VerifyError> {
        if self.unknown_critical_extension {
            Err(VerifyError::UnknownCriticalExtension)
        } else if now < self.not_before {
            Err(VerifyError::NotYetValid)
        } else if now > self.not_after {
            Err(VerifyError::Expired)
        } else {
            Ok(())
        }
    }

    /// Whether the key of a server is for connections. Nobody asks this of clients.
    fn allows_tls(&self, purpose: Option<&[u8]>) -> bool {
        purpose.is_none() || self.key_usage.is_none_or(|u| u & KEY_USAGE_TLS != 0)
    }

    /// Whether it says nothing about purposes, or allows for this one.
    fn allows_purpose(&self, purpose: Option<&[u8]>) -> bool {
        let (Some(purpose), Some(purposes)) = (purpose, &self.purposes) else {
            return true;
        };
        // Any purpose at all is none in particular for OpenSSL.
        purposes.iter().any(|p| {
            p == purpose || purpose == OID_SERVER_AUTH && OIDS_SERVER_GATED.contains(&&p[..])
        })
    }

    /// As the issuer of a certificate with `below` CAs between the two and the end. In GnuTLS' view a
    /// trusted certificate that signs itself is a CA unless it says that it is none. `last` is for one that is trusted and has no issuer
    /// in the chain.
    fn verify_ca(&self, last: bool, library: Library, below: usize) -> Result<(), VerifyError> {
        // Whoever has no name either would be the issuer of all that do not say who theirs is.
        if self.subject.is_empty() {
            return Err(VerifyError::NotACa);
        }
        match self.basic_constraints {
            Some((true, None)) => {}
            Some((true, Some(n))) if below as u64 <= n => {}
            Some((true, Some(_))) => return Err(VerifyError::PathLength),
            Some((false, _)) => return Err(VerifyError::NotACa),
            // Version 1 has no way to say so, thus whoever trusts it says it.
            None if last
                && self.self_issued()
                && (library == Library::GnuTls || self.version == 0) => {}
            // OpenSSL takes the word of the key usage for it.
            None if last
                && library == Library::OpenSsl
                && self.key_usage.is_some_and(|u| u & KEY_USAGE_CERT_SIGN != 0) => {}
            None => return Err(VerifyError::NotACa),
        }
        if self.version >= 2 && self.key_usage.is_some_and(|u| u & KEY_USAGE_CERT_SIGN == 0) {
            return Err(VerifyError::KeyUsage);
        }
        Ok(())
    }

    /// `is_end` is for the certificate that a server or client has itself.
    fn satisfies(
        &self,
        constraints: &NameConstraints,
        library: Library,
        is_end: bool,
    ) -> Result<(), VerifyError> {
        // GnuTLS does not even read them.
        let all = constraints.permitted.iter().chain(&constraints.excluded);
        if library == Library::GnuTls && !all.into_iter().all(is_subtree) {
            return Err(VerifyError::MalformedConstraint);
        }
        let mut names = self.alternative_names.clone();
        // What `verify_host()` would make do with. OpenSSL forgets that this can also be an address. GnuTLS looks at it if there is
        // no other name of a host.
        let is_address = |n: &GeneralName| matches!(n, GeneralName::Ip(_));
        let has_host = |n: &GeneralName| {
            matches!(n, GeneralName::Dns(_)) || library == Library::OpenSsl && is_address(n)
        };
        if (is_end || library == Library::GnuTls)
            && !names.iter().any(has_host)
            && let Some(cn) = self.common_name()
        {
            let is_name = |c: char| c.is_ascii_alphanumeric() || "-_.*".contains(c);
            match (cn.parse(), library) {
                (Ok(IpAddr::V4(a)), Library::OpenSsl) => {
                    names.push(GeneralName::Ip(a.octets().to_vec()));
                }
                (Ok(IpAddr::V6(a)), Library::OpenSsl) => {
                    names.push(GeneralName::Ip(a.octets().to_vec()));
                }
                (_, Library::OpenSsl) if cn.chars().all(is_name) => {
                    names.push(GeneralName::Dns(cn.into_bytes()));
                }
                (_, Library::GnuTls) if cn.contains('.') && !cn.contains(' ') => {
                    names.push(GeneralName::Dns(cn.into_bytes()));
                }
                _ => {}
            }
        }
        let addresses = self.subject_name.iter().flatten();
        names.extend(
            addresses
                .filter(|a| a.oid == OID_EMAIL_ADDRESS)
                .map(|a| GeneralName::Email(a.value.clone())),
        );
        if !self.subject_name.is_empty() {
            names.push(GeneralName::Directory(self.subject_name.clone()));
        }
        for n in &names {
            let within =
                |c, excluded| within(n, c, excluded).ok_or(VerifyError::MalformedConstraint);
            let mut permitted = true;
            for c in constraints.permitted.iter().filter(|c| same_kind(c, n)) {
                permitted = within(c, false)?;
                if permitted {
                    break;
                }
            }
            if !permitted {
                return Err(VerifyError::NameConstraints);
            }
            for c in constraints.excluded.iter().filter(|c| same_kind(c, n)) {
                if within(c, true)? {
                    return Err(VerifyError::ExcludedName);
                }
            }
        }
        Ok(())
    }
}

/// Whether a constraint makes sense. Of an address it has two, the second one being a mask.
fn is_subtree(c: &GeneralName) -> bool {
    !matches!(c, GeneralName::Ip(ip) if !matches!(ip.len(), 8 | 32))
}

fn same_kind(a: &GeneralName, b: &GeneralName) -> bool {
    match (a, b) {
        (GeneralName::Other(a), GeneralName::Other(b)) => a == b,
        _ => std::mem::discriminant(a) == std::mem::discriminant(b),
    }
}

/// Whether a name is in the subtree, `None` if we do not know. Then the constraint counts as not kept. If the subtree is
/// `excluded`, it is enough that the name could stand for one that is in there.
fn within(name: &GeneralName, subtree: &GeneralName, excluded: bool) -> Option<bool> {
    match (name, subtree) {
        (GeneralName::Dns(n), GeneralName::Dns(s)) => {
            let (n, s) = (n.to_ascii_lowercase(), s.to_ascii_lowercase());
            if n.first().is_none_or(|c| *c == b'.') {
                return None;
            }
            // RFC 5280 does not have constraints with a dot in front. For OpenSSL that is the domain without its own name.
            let (s, with_itself) = match s.strip_prefix(b".") {
                Some(s) => (s, excluded),
                None => (&s[..], true),
            };
            if excluded && let Some(domain) = n.strip_prefix(b"*.") {
                let parent = s.iter().position(|c| *c == b'.').map(|i| &s[i + 1..]);
                if parent == Some(domain) {
                    return Some(true);
                }
            }
            Some(
                s.is_empty()
                    || n.strip_suffix(s)
                        .is_some_and(|rest| rest.ends_with(b".") || with_itself && rest.is_empty()),
            )
        }
        (GeneralName::Email(n), GeneralName::Email(s)) => {
            let mut parts = n.split(|c| *c == b'@');
            let (user, host) = (parts.next()?, parts.next()?);
            if user.is_empty() || host.is_empty() || parts.next().is_some() {
                return None;
            }
            Some(match s.iter().rposition(|c| *c == b'@') {
                // One mailbox
                Some(i) => user == &s[..i] && host.eq_ignore_ascii_case(&s[i + 1..]),
                // The hosts of a domain
                None if s.starts_with(b".") => {
                    host.len() > s.len() && host[host.len() - s.len()..].eq_ignore_ascii_case(s)
                }
                None => host.eq_ignore_ascii_case(s),
            })
        }
        (GeneralName::Ip(n), GeneralName::Ip(s))
            if matches!(n.len(), 4 | 16) && is_subtree(subtree) =>
        {
            let (address, mask) = s.split_at(s.len() / 2);
            Some(
                n.len() == address.len()
                    && n.iter()
                        .zip(address)
                        .zip(mask)
                        .all(|((n, a), m)| n & m == a & m),
            )
        }
        (GeneralName::Directory(n), GeneralName::Directory(s)) => Some(n.starts_with(s)),
        _ => None,
    }
}

/// curl's `Curl_cert_hostcheck()`: a wildcard stands for the whole first label only.
fn hostcheck(pattern: &[u8], host: &str) -> bool {
    let pattern = pattern.strip_suffix(b".").unwrap_or(pattern);
    let host = host.strip_suffix('.').unwrap_or(host).as_bytes();
    let Some(suffix) = pattern.strip_prefix(b"*.") else {
        return !pattern.is_empty() && pattern.eq_ignore_ascii_case(host);
    };
    if !suffix.contains(&b'.')
        || std::str::from_utf8(host).is_ok_and(|h| h.parse::<IpAddr>().is_ok())
    {
        return false;
    }
    host.iter()
        .position(|c| *c == b'.')
        .is_some_and(|i| i > 0 && host[i + 1..].eq_ignore_ascii_case(suffix))
}

/// The same as OpenSSL has it: a wildcard stands for the whole first label only, and at least two others have to follow. A dot at the
/// end is part of a name here.
fn hostcheck_openssl(pattern: &[u8], host: &str) -> bool {
    let host = host.as_bytes();
    let Some(suffix) = pattern.strip_prefix(b"*") else {
        return !pattern.is_empty() && pattern.eq_ignore_ascii_case(host);
    };
    let labels = suffix.strip_prefix(b".").unwrap_or_default();
    let valid = labels.split(|c| *c == b'.').count() >= 2
        && labels.split(|c| *c == b'.').all(|l| {
            !l.is_empty()
                && l[0] != b'-'
                && l[l.len() - 1] != b'-'
                && l.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'-')
        });
    valid
        && host.iter().position(|c| *c == b'.').is_some_and(|i| {
            i > 0
                && host[i..].eq_ignore_ascii_case(suffix)
                && host[..i]
                    .iter()
                    .all(|c| c.is_ascii_alphanumeric() || *c == b'-')
        })
}

fn oid_to_string(oid: &[u8]) -> String {
    let mut numbers = Vec::new();
    let mut n = 0u128;
    for b in oid {
        n = n << 7 | u128::from(b & 0x7f);
        if b & 0x80 == 0 {
            if numbers.is_empty() {
                let first = (n / 40).min(2);
                numbers.push(first.to_string());
                n -= first * 40;
            }
            numbers.push(n.to_string());
            n = 0;
        }
    }
    numbers.join(".")
}

/// GnuTLS' table: how an attribute is called, and which type of string it has, 0 for any.
fn attribute_name(oid: &str) -> Option<(&'static str, u8)> {
    Some(match oid {
        "1.3.6.1.5.5.7.9.2" => ("placeOfBirth", 0),
        "1.3.6.1.5.5.7.9.3" => ("gender", PRINTABLE_STRING),
        "1.3.6.1.5.5.7.9.4" => ("countryOfCitizenship", PRINTABLE_STRING),
        "1.3.6.1.5.5.7.9.5" => ("countryOfResidence", PRINTABLE_STRING),
        "2.5.4.6" => ("C", PRINTABLE_STRING),
        "2.5.4.9" => ("street", 0),
        "2.5.4.12" => ("title", 0),
        "2.5.4.10" => ("O", 0),
        "2.5.4.11" => ("OU", 0),
        "2.5.4.3" => ("CN", 0),
        "2.5.4.7" => ("L", 0),
        "2.5.4.8" => ("ST", 0),
        "2.5.4.13" => ("description", 0),
        "2.5.4.5" => ("serialNumber", PRINTABLE_STRING),
        "2.5.4.20" => ("telephoneNumber", PRINTABLE_STRING),
        "2.5.4.4" => ("surName", 0),
        "2.5.4.43" => ("initials", 0),
        "2.5.4.44" => ("generationQualifier", 0),
        "2.5.4.42" => ("givenName", 0),
        "2.5.4.65" => ("pseudonym", 0),
        "2.5.4.46" => ("dnQualifier", PRINTABLE_STRING),
        "2.5.4.17" => ("postalCode", 0),
        "2.5.4.41" => ("name", 0),
        "2.5.4.15" => ("businessCategory", 0),
        "0.9.2342.19200300.100.1.25" => ("DC", IA5_STRING),
        "0.9.2342.19200300.100.1.1" => ("UID", 0),
        "1.2.840.113556.1.4.656" => ("userPrincipalName", 0),
        "1.3.6.1.4.1.311.60.2.1.1" => ("jurisdictionOfIncorporationLocalityName", 0),
        "1.3.6.1.4.1.311.60.2.1.2" => ("jurisdictionOfIncorporationStateOrProvinceName", 0),
        "1.3.6.1.4.1.311.60.2.1.3" => ("jurisdictionOfIncorporationCountryName", PRINTABLE_STRING),
        "1.2.840.113549.1.9.1" => ("EMAIL", IA5_STRING),
        "1.3.6.1.5.5.7.8.5" => ("XmppAddr", UTF8_STRING),
        "1.2.643.100.1" => ("OGRN", NUMERIC_STRING),
        "1.2.643.100.3" => ("SNILS", NUMERIC_STRING),
        "1.2.643.100.5" => ("OGRNIP", NUMERIC_STRING),
        "1.2.643.3.131.1.1" => ("INN", NUMERIC_STRING),
        _ => return None,
    })
}

fn bmp_to_utf8(value: &[u8]) -> Option<String> {
    let units: Vec<u16> = value
        .chunks(2)
        .map(|c| Some(u16::from_be_bytes(c.try_into().ok()?)))
        .collect::<Option<_>>()?;
    String::from_utf16(&units).ok()
}

fn attribute_value_to_utf8(a: &Attribute) -> Option<String> {
    Some(match a.tag {
        BMP_STRING => bmp_to_utf8(&a.value)?,
        UNIVERSAL_STRING => {
            let c = a
                .value
                .chunks(4)
                .map(|c| char::from_u32(u32::from_be_bytes(c.try_into().ok()?)));
            c.collect::<Option<_>>()?
        }
        TELETEX_STRING => a.value.iter().map(|c| char::from(*c)).collect(),
        _ => String::from_utf8_lossy(&a.value).into_owned(),
    })
}

/// `KEY=value`, escaped as in RFC 4514
fn attribute_to_string(a: &Attribute) -> Option<String> {
    let oid = oid_to_string(&a.oid);
    let hex = |data: &[u8]| Some(format!("#{}", hexmem(data)));
    let (name, tag) = attribute_name(&oid).unzip();
    let name = name.unwrap_or(&oid);
    let value = match (tag, a.tag) {
        (Some(0), _) if a.value.is_empty() => return None,
        (Some(0), BMP_STRING) => bmp_to_utf8(&a.value).or_else(|| hex(&a.value))?,
        (Some(0), UNIVERSAL_STRING) => hex(&a.value)?,
        (Some(0), TELETEX_STRING) if !a.value.iter().all(|c| (0x20..0x7f).contains(c)) => {
            hex(&a.value)?
        }
        (Some(0), TELETEX_STRING | PRINTABLE_STRING | UTF8_STRING | IA5_STRING) => {
            String::from_utf8_lossy(&a.value).into_owned()
        }
        (Some(wanted), is) if wanted == is => String::from_utf8_lossy(&a.value).into_owned(),
        // What does not have the type it should have is shown as it is.
        _ => return Some(format!("{name}={}", hex(&a.whole)?)),
    };
    if value.contains('\0') {
        return Some(format!("{name}={}", hex(&a.whole)?));
    }

    let mut out = format!("{name}=");
    let last = value.len().wrapping_sub(1);
    for (i, c) in value.char_indices() {
        if matches!(c, ',' | '+' | '"' | '\\' | '<' | '>' | ';')
            || i == 0 && matches!(c, '#' | ' ')
            || i == last && c == ' '
        {
            out.push('\\');
        }
        out.push(c);
    }
    Some(out)
}

/// What is trusted, usually one certificate authority.
#[derive(Clone, Debug)]
pub struct TrustStore(Vec<Certificate>);

impl TrustStore {
    /// Those of the certificates in PEM format that can be read. `None` if there is none.
    pub fn from_pem(pem: &[u8]) -> Option<Self> {
        let certificates: Vec<_> = CertificateDer::pem_slice_iter(pem)
            .map_while(Result::ok)
            .filter_map(|c| Certificate::from_der(&c))
            .collect();
        (!certificates.is_empty()).then_some(Self(certificates))
    }

    /// Those of the certificates in PEM format that can be read, in addition.
    pub fn add_pem(&mut self, pem: &[u8]) {
        for c in Self::from_pem(pem).into_iter().flat_map(|t| t.0) {
            if !self.contains(&c) {
                self.0.push(c);
            }
        }
    }

    /// Trusts nobody.
    pub fn empty() -> Self {
        Self(Vec::new())
    }

    /// The names, for a server to tell which certificates it would like to see.
    pub fn subjects(&self) -> impl Iterator<Item = &[u8]> {
        self.0.iter().map(|c| &c.subject[..])
    }

    /// Whether the first certificate of the chain leads to one of ours. The others can be in any order.
    /// `purpose` is an extended key usage that it and its issuers have to allow for if they list any. Clients give
    /// one, so the rules are those of OpenSSL. Servers, which are GnuTLS, do not.
    pub fn verify(
        &self,
        chain: &[Certificate],
        purpose: Option<&[u8]>,
        now: i64,
        algorithms: &WebPkiSupportedAlgorithms,
    ) -> Result<(), VerifyError> {
        self.verify_with(chain, purpose, now, algorithms, true)
    }

    /// The same by the default rules of OpenSSL: the chain has to end at a certificate of ours that signs itself. Another one of ours,
    /// which curl and GnuTLS are content with, only helps on the way there.
    pub fn verify_to_root(
        &self,
        chain: &[Certificate],
        purpose: &[u8],
        now: i64,
        algorithms: &WebPkiSupportedAlgorithms,
    ) -> Result<(), VerifyError> {
        self.verify_with(chain, Some(purpose), now, algorithms, false)
    }

    fn verify_with(
        &self,
        chain: &[Certificate],
        purpose: Option<&[u8]>,
        now: i64,
        algorithms: &WebPkiSupportedAlgorithms,
        partial_chain: bool,
    ) -> Result<(), VerifyError> {
        let end = chain.first().ok_or(VerifyError::Malformed)?;
        if !end.allows_purpose(purpose) || !end.allows_tls(purpose) {
            return Err(VerifyError::Purpose);
        }
        let library = if purpose.is_some() {
            Library::OpenSsl
        } else {
            Library::GnuTls
        };
        let mut search = Search {
            store: self,
            chain,
            library,
            purpose,
            now,
            algorithms,
            partial_chain,
            budget: MAX_SIGNATURES,
            name_checks: MAX_NAME_CHECKS,
        };
        let r = search.build(&mut vec![end]);
        // OpenSSL looks at the keys once it has a chain, and before it looks at signatures and times.
        let has_chain = r.is_ok() || r.is_err_and(|e| e >= VerifyError::UnsupportedAlgorithm);
        if has_chain && !end.is_strong(library) {
            return Err(VerifyError::WeakKey);
        }
        r
    }

    /// Whether we trust the certificate itself. Another one of the same name with the same key will not do: anybody
    /// can make one, without the constraints of ours.
    fn contains(&self, c: &Certificate) -> bool {
        self.0.iter().any(|t| t.der == c.der)
    }
}

struct Search<'a> {
    store: &'a TrustStore,
    chain: &'a [Certificate],
    library: Library,
    purpose: Option<&'a [u8]>,
    now: i64,
    algorithms: &'a WebPkiSupportedAlgorithms,
    /// Whether any certificate of the store is the end, and not only one that signs itself
    partial_chain: bool,
    budget: usize,
    name_checks: usize,
}

impl<'a> Search<'a> {
    fn is_end(&self, c: &Certificate) -> bool {
        self.partial_chain || c.signs_itself(self.library)
    }

    /// `path` leads from the end to where we are.
    fn build(&mut self, path: &mut Vec<&'a Certificate>) -> Result<(), VerifyError> {
        let c = path[path.len() - 1];
        c.verify_alone(self.now)?;
        if self.is_end(c) && self.store.contains(c) {
            return Ok(());
        }
        if path.len() > MAX_DEPTH {
            return Err(VerifyError::UnknownIssuer);
        }

        // What came closest to being right makes the best error message.
        let mut error = match c.self_issued() {
            false => VerifyError::UnknownIssuer,
            true if path.len() == 1 => VerifyError::SelfSigned,
            true => VerifyError::SelfSignedInChain,
        };
        let store = self.store;
        let trusted = store.0.iter().map(|i| (i, true));
        let sent = self.chain.iter().skip(1).map(|i| (i, false));
        for (issuer, trusted) in trusted.chain(sent) {
            if !issuer.matches_issuer_of(c, self.library)
                || path.iter().any(|p| p.der == issuer.der)
            {
                continue;
            }
            let r = self.verify_issuer(path, c, issuer, trusted).and_then(|()| {
                if trusted && self.is_end(issuer) {
                    return issuer.verify_alone(self.now);
                }
                path.push(issuer);
                let r = self.build(path);
                path.pop();
                r
            });
            match r {
                Ok(()) => return Ok(()),
                Err(e) => error = error.max(e),
            }
        }
        Err(error)
    }

    fn verify_issuer(
        &mut self,
        path: &[&Certificate],
        c: &Certificate,
        issuer: &Certificate,
        trusted: bool,
    ) -> Result<(), VerifyError> {
        // Those that renew their own certificate do not make the path longer.
        issuer.verify_ca(
            trusted && self.is_end(issuer),
            self.library,
            path.iter().skip(1).filter(|p| !p.self_issued()).count(),
        )?;
        if !issuer.allows_purpose(self.purpose) {
            return Err(VerifyError::Purpose);
        }
        if let Some(constraints) = &issuer.name_constraints {
            let names = |p: &&Certificate| {
                p.alternative_names.len() + p.subject_name.iter().flatten().count() + 1
            };
            let names: usize = path.iter().map(names).sum();
            let n = names * (constraints.permitted.len() + constraints.excluded.len());
            self.name_checks = self
                .name_checks
                .checked_sub(n)
                .ok_or(VerifyError::UnknownIssuer)?;
            for (i, p) in path.iter().enumerate() {
                // Whoever renews his own certificate does not need a new name for that.
                if i == 0 || !p.self_issued() {
                    p.satisfies(constraints, self.library, i == 0)?;
                }
            }
        }
        self.budget = self
            .budget
            .checked_sub(1)
            .ok_or(VerifyError::UnknownIssuer)?;
        c.verify_signed_by(issuer, self.algorithms, self.library)
    }
}

#[cfg(test)]
#[path = "tests/x509.rs"]
mod tests;
