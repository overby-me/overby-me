//! `pkcs7_new()` of `src/shared/crypto-util.c`: PKCS#7 signatures whose parts can be made and signed one by one. Upstream
//! fills in the structures of libcrypto, here the DER is written directly, with the same result.

use sd_basic::hexdecoct::base64mem_full;
use sd_basic::log::LOG_DEBUG;
use sd_basic::{Errno, Result, log_debug};

use crate::crypto_util::{Pkey, X509, x509_to_der};

/// DER, as far as signatures need it.
pub mod der {
    pub const INTEGER: u8 = 0x02;
    pub const BIT_STRING: u8 = 0x03;
    pub const OCTET_STRING: u8 = 0x04;
    pub const OID: u8 = 0x06;
    pub const UTC_TIME: u8 = 0x17;
    pub const GENERALIZED_TIME: u8 = 0x18;
    pub const SEQUENCE: u8 = 0x30;
    pub const SET: u8 = 0x31;
    pub const NULL: &[u8] = &[0x05, 0];

    pub fn tlv(tag: u8, content: impl AsRef<[u8]>) -> Vec<u8> {
        let content = content.as_ref();
        let mut v = vec![tag];
        if content.len() < 0x80 {
            v.push(content.len() as u8);
        } else {
            let length = content.len().to_be_bytes();
            let length = &length[length.iter().take_while(|b| **b == 0).count()..];
            v.push(0x80 | length.len() as u8);
            v.extend_from_slice(length);
        }
        v.extend_from_slice(content);
        v
    }

    /// The tag of an element that the context gives a meaning.
    pub const fn context(n: u8) -> u8 {
        0xa0 | n
    }

    /// Of the dotted form, which has two numbers at least.
    pub fn oid(dotted: &str) -> Vec<u8> {
        let mut numbers = dotted
            .split('.')
            .map(|n| n.parse::<u64>().unwrap_or_default());
        let first = numbers.next().unwrap_or_default() * 40 + numbers.next().unwrap_or_default();
        let mut content = Vec::new();
        for n in std::iter::once(first).chain(numbers) {
            let digits = (u64::BITS - n.leading_zeros()).div_ceil(7).max(1);
            for i in (0..digits).rev() {
                let more = if i > 0 { 0x80 } else { 0 };
                content.push(more | (n >> (7 * i)) as u8 & 0x7f);
            }
        }
        tlv(OID, content)
    }

    /// Takes one element off the input: its tag, its content, and all of it.
    pub fn read<'a>(input: &mut &'a [u8]) -> Option<(u8, &'a [u8], &'a [u8])> {
        let all = *input;
        let (tag, first) = (*all.first()?, usize::from(*all.get(1)?));
        let (length, header) = if first < 0x80 {
            (first, 2)
        } else {
            let n = first & 0x7f;
            if n == 0 || n > 4 {
                return None;
            }
            let bytes = all.get(2..2 + n)?;
            (bytes.iter().fold(0, |l, b| l << 8 | usize::from(*b)), 2 + n)
        };
        let end = header.checked_add(length)?;
        let element = all.get(..end)?;
        *input = &all[end..];
        Some((tag, &element[header..], element))
    }
}

use der::{context, oid, tlv};

const OID_PKCS7_DATA: &str = "1.2.840.113549.1.7.1";
const OID_PKCS7_SIGNED: &str = "1.2.840.113549.1.7.2";
const OID_RSA_ENCRYPTION: &str = "1.2.840.113549.1.1.1";
const OID_RSASSA_PSS: &str = "1.2.840.113549.1.1.10";
const OID_EC_PUBLIC_KEY: &str = "1.2.840.10045.2.1";
const OID_ED25519: &str = "1.3.101.112";
const OID_ED448: &str = "1.3.101.113";

const EVP_PKEY_RSA: i32 = 6;
const EVP_PKEY_EC: i32 = 408;

struct DigestAlgorithm {
    name: &'static str,
    oid: &'static str,
    /// Of ECDSA with this digest
    ecdsa: Option<&'static str>,
}

const DIGEST_ALGORITHMS: &[DigestAlgorithm] = &[
    DigestAlgorithm {
        name: "SHA1",
        oid: "1.3.14.3.2.26",
        ecdsa: Some("1.2.840.10045.4.1"),
    },
    DigestAlgorithm {
        name: "SHA224",
        oid: "2.16.840.1.101.3.4.2.4",
        ecdsa: Some("1.2.840.10045.4.3.1"),
    },
    DigestAlgorithm {
        name: "SHA256",
        oid: "2.16.840.1.101.3.4.2.1",
        ecdsa: Some("1.2.840.10045.4.3.2"),
    },
    DigestAlgorithm {
        name: "SHA384",
        oid: "2.16.840.1.101.3.4.2.2",
        ecdsa: Some("1.2.840.10045.4.3.3"),
    },
    DigestAlgorithm {
        name: "SHA512",
        oid: "2.16.840.1.101.3.4.2.3",
        ecdsa: Some("1.2.840.10045.4.3.4"),
    },
    DigestAlgorithm {
        name: "SHA3-256",
        oid: "2.16.840.1.101.3.4.2.8",
        ecdsa: Some("2.16.840.1.101.3.4.3.10"),
    },
    DigestAlgorithm {
        name: "SHA3-384",
        oid: "2.16.840.1.101.3.4.2.9",
        ecdsa: Some("2.16.840.1.101.3.4.3.11"),
    },
    DigestAlgorithm {
        name: "SHA3-512",
        oid: "2.16.840.1.101.3.4.2.10",
        ecdsa: Some("2.16.840.1.101.3.4.3.12"),
    },
];

/// `parameters` is `NULL` for all algorithms here that have any.
fn algorithm_identifier(algorithm: &str, parameters: bool) -> Vec<u8> {
    let null = if parameters { der::NULL } else { &[] };
    tlv(der::SEQUENCE, [&oid(algorithm), null].concat())
}

/// `X509_get_signature_info()`: the type of the key that belongs to a signature algorithm.
fn key_type_of_signature(algorithm: &[u8]) -> Option<&'static str> {
    let below = |parent: &str, n: std::ops::RangeInclusive<u32>| {
        n.into_iter()
            .any(|n| oid(&format!("{parent}.{n}")) == algorithm)
    };
    [OID_RSASSA_PSS, OID_ED25519, OID_ED448]
        .into_iter()
        .find(|o| oid(o) == algorithm)
        .or_else(|| below("1.2.840.113549.1.1", 2..=16).then_some(OID_RSA_ENCRYPTION))
        .or_else(|| {
            let ecdsa = below("1.2.840.10045.4.3", 1..=4) || oid("1.2.840.10045.4.1") == algorithm;
            ecdsa.then_some(OID_EC_PUBLIC_KEY)
        })
}

struct CertificateInfo {
    issuer: Vec<u8>,
    serial: Vec<u8>,
    key_type: Option<&'static str>,
}

/// `EBADMSG` if that is no certificate, which cannot be as libcrypto has read it.
fn parse_certificate(mut certificate: &[u8]) -> Result<CertificateInfo> {
    let parse = || {
        let (_, mut fields, _) = der::read(&mut certificate)?;
        let (_, mut tbs, _) = der::read(&mut fields)?;
        let (_, mut algorithm, _) = der::read(&mut fields)?;
        let (_, _, algorithm) = der::read(&mut algorithm)?;
        let (mut tag, _, mut serial) = der::read(&mut tbs)?;
        // The version, which the first one does not have.
        if tag == context(0) {
            (tag, _, serial) = der::read(&mut tbs)?;
        }
        let _signature = der::read(&mut tbs)?;
        let (_, _, issuer) = der::read(&mut tbs)?;
        (tag == der::INTEGER).then(|| CertificateInfo {
            issuer: issuer.to_vec(),
            serial: serial.to_vec(),
            key_type: key_type_of_signature(algorithm),
        })
    };
    let mut parse = parse;
    parse().ok_or(Errno::EBADMSG)
}

/// A PKCS#7 `SignedData` with one signer.
pub struct Pkcs7 {
    certificate: Vec<u8>,
    issuer_and_serial: Vec<u8>,
    digest_algorithm: Vec<u8>,
    signature_algorithm: Vec<u8>,
    /// A `ContentInfo`, what is signed or its type at least
    pub content: Vec<u8>,
    /// If there are any they are signed, and not the content. Its digest has to be among them.
    pub attributes: Vec<Vec<u8>>,
    pub signature: Vec<u8>,
}

/// The `ContentInfo` for something of a type, which `None` leaves out: a detached signature.
pub fn content_info(content_type: &str, content: Option<&[u8]>) -> Vec<u8> {
    let content = content.map_or(Vec::new(), |c| tlv(context(0), c));
    tlv(der::SEQUENCE, [oid(content_type), content].concat())
}

/// The `ContentInfo` for any data.
pub fn data_content_info(data: Option<&[u8]>) -> Vec<u8> {
    let data = data.map(|d| tlv(der::OCTET_STRING, d));
    content_info(OID_PKCS7_DATA, data.as_deref())
}

pub fn attribute(attribute_type: &str, value: &[u8]) -> Vec<u8> {
    tlv(
        der::SEQUENCE,
        [oid(attribute_type), tlv(der::SET, value)].concat(),
    )
}

impl Pkcs7 {
    /// Without the key the signature is made somewhere else. The digest is SHA256 by default.
    pub fn new(
        certificate: &X509,
        private_key: Option<&Pkey>,
        hash_algorithm: Option<&str>,
    ) -> Result<Self> {
        let certificate = x509_to_der(certificate, LOG_DEBUG)?;
        let info = parse_certificate(&certificate)?;
        let name = hash_algorithm.unwrap_or("SHA256");
        let Some(digest) = DIGEST_ALGORITHMS
            .iter()
            .find(|d| d.name.eq_ignore_ascii_case(name))
        else {
            log_debug!("Unsupported digest algorithm '{name}'");
            return Err(Errno::EOPNOTSUPP);
        };

        let signature_algorithm = match private_key.map(Pkey::base_id) {
            Some(EVP_PKEY_RSA) => Some((OID_RSA_ENCRYPTION, true)),
            Some(EVP_PKEY_EC) => digest.ecdsa.map(|o| (o, false)),
            Some(_) => None,
            None => info.key_type.map(|o| (o, true)),
        };
        let Some((algorithm, parameters)) = signature_algorithm else {
            log_debug!("Unsupported type of key");
            return Err(Errno::ENOTRECOVERABLE);
        };
        Ok(Self {
            certificate,
            issuer_and_serial: tlv(der::SEQUENCE, [info.issuer, info.serial].concat()),
            digest_algorithm: algorithm_identifier(digest.oid, true),
            signature_algorithm: algorithm_identifier(algorithm, parameters),
            content: data_content_info(None),
            attributes: Vec::new(),
            signature: Vec::new(),
        })
    }

    /// The attributes as they have to be signed. The order is that of a DER set.
    pub fn attributes_to_sign(&mut self) -> Vec<u8> {
        self.attributes.sort();
        tlv(der::SET, self.attributes.concat())
    }

    pub fn to_der(&self) -> Vec<u8> {
        let version = [der::INTEGER, 1, 1];
        let attributes = if self.attributes.is_empty() {
            Vec::new()
        } else {
            tlv(context(0), self.attributes.concat())
        };
        let signer_info = tlv(
            der::SEQUENCE,
            [
                &version[..],
                &self.issuer_and_serial,
                &self.digest_algorithm,
                &attributes,
                &self.signature_algorithm,
                &tlv(der::OCTET_STRING, &self.signature),
            ]
            .concat(),
        );
        let signed_data = tlv(
            der::SEQUENCE,
            [
                &version[..],
                &tlv(der::SET, &self.digest_algorithm),
                &self.content,
                &tlv(context(0), &self.certificate),
                &tlv(der::SET, signer_info),
            ]
            .concat(),
        );
        content_info(OID_PKCS7_SIGNED, Some(&signed_data))
    }
}

/// `PEM_write_X509()`
pub fn x509_to_pem(certificate: &X509) -> Result<String> {
    let text = base64mem_full(x509_to_der(certificate, LOG_DEBUG)?, Some(64));
    Ok(format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
        text.trim_end()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn der_elements() {
        assert_eq!(
            oid("1.2.840.113549.1.7.2"),
            b"\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x07\x02"
        );
        assert_eq!(
            oid("1.3.6.1.4.1.311.2.1.4"),
            b"\x06\x0a\x2b\x06\x01\x04\x01\x82\x37\x02\x01\x04"
        );
        assert_eq!(
            oid("2.16.840.1.101.3.4.2.1"),
            b"\x06\x09\x60\x86\x48\x01\x65\x03\x04\x02\x01"
        );

        for (length, header) in [
            (0, &b"\x04\x00"[..]),
            (127, b"\x04\x7f"),
            (128, b"\x04\x81\x80"),
            (256, b"\x04\x82\x01\x00"),
            (70000, b"\x04\x83\x01\x11\x70"),
        ] {
            let element = tlv(der::OCTET_STRING, vec![7; length]);
            assert_eq!(&element[..header.len()], header);
            let input = [&element[..], b"rest"].concat();
            let mut rest = &input[..];
            let (tag, content, all) = der::read(&mut rest).unwrap();
            assert_eq!(
                (tag, content.len(), all.len()),
                (der::OCTET_STRING, length, element.len())
            );
            assert_eq!(rest, b"rest");
            assert_eq!(der::read(&mut &element[..element.len() - 1]), None);
        }
        for bad in [
            &b""[..],
            b"\x04",
            b"\x04\x80",
            b"\x04\x85\0\0\0\0\0",
            b"\x04\x81",
        ] {
            assert_eq!(der::read(&mut &bad[..]), None);
        }
    }

    #[test]
    fn attributes_are_sorted() {
        let mut p = Pkcs7 {
            certificate: Vec::new(),
            issuer_and_serial: Vec::new(),
            digest_algorithm: Vec::new(),
            signature_algorithm: Vec::new(),
            content: Vec::new(),
            attributes: vec![vec![2, 1], vec![1, 2, 3], vec![1, 2]],
            signature: Vec::new(),
        };
        assert_eq!(p.attributes_to_sign(), [0x31, 7, 1, 2, 1, 2, 3, 2, 1]);
    }
}
