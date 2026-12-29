//! Certificates (RFC 5280), as far as systemd looks at them: whose they are, and which key they have. Nothing here says that a
//! certificate can be trusted. For TLS that is up to `sd_tls::x509`, and otherwise systemd is told which ones to trust.

use std::fmt::Write;

use der::asn1::{AnyRef, BitStringRef, ObjectIdentifier};
use der::{Decode, Reader, SliceReader, Tag, TagNumber};
use sd_basic::{Errno, Result};

use crate::key::PublicKey;
use crate::pem;

/// How OpenSSL calls the attributes that names usually have. Others are printed as numbers.
const ATTRIBUTES: &[(&str, &str)] = &[
    ("2.5.4.3", "CN"),
    ("2.5.4.4", "SN"),
    ("2.5.4.5", "serialNumber"),
    ("2.5.4.6", "C"),
    ("2.5.4.7", "L"),
    ("2.5.4.8", "ST"),
    ("2.5.4.9", "street"),
    ("2.5.4.10", "O"),
    ("2.5.4.11", "OU"),
    ("2.5.4.12", "title"),
    ("2.5.4.13", "description"),
    ("2.5.4.15", "businessCategory"),
    ("2.5.4.16", "postalAddress"),
    ("2.5.4.17", "postalCode"),
    ("2.5.4.18", "postOfficeBox"),
    ("2.5.4.20", "telephoneNumber"),
    ("2.5.4.41", "name"),
    ("2.5.4.42", "GN"),
    ("2.5.4.43", "initials"),
    ("2.5.4.44", "generationQualifier"),
    ("2.5.4.45", "x500UniqueIdentifier"),
    ("2.5.4.46", "dnQualifier"),
    ("2.5.4.65", "pseudonym"),
    ("2.5.4.72", "role"),
    ("2.5.4.97", "organizationIdentifier"),
    ("1.2.840.113549.1.9.1", "emailAddress"),
    ("1.2.840.113549.1.9.2", "unstructuredName"),
    ("1.2.840.113549.1.9.8", "unstructuredAddress"),
    ("0.9.2342.19200300.100.1.1", "UID"),
    ("0.9.2342.19200300.100.1.3", "mail"),
    ("0.9.2342.19200300.100.1.25", "DC"),
    ("1.3.6.1.4.1.311.60.2.1.1", "jurisdictionL"),
    ("1.3.6.1.4.1.311.60.2.1.2", "jurisdictionST"),
    ("1.3.6.1.4.1.311.60.2.1.3", "jurisdictionC"),
];

pub(crate) fn malformed(what: impl std::fmt::Display) -> Errno {
    log_debug!("Failed to parse a certificate or signature: {what}");
    Errno::EBADMSG
}

/// The elements of one that consists of others.
pub(crate) struct Elements<'a>(SliceReader<'a>);

impl<'a> Elements<'a> {
    /// Of an element with this tag
    pub(crate) fn of(element: AnyRef<'a>, tag: Tag) -> Result<Self> {
        if der::Tagged::tag(&element) != tag {
            return Err(malformed(format_args!("not a {tag}")));
        }
        SliceReader::new(element.value())
            .map(Self)
            .map_err(malformed)
    }

    /// Of the first element of the data, whatever comes after it, and that element with its header
    pub(crate) fn of_first(data: &'a [u8]) -> Result<(Self, &'a [u8])> {
        let mut reader = SliceReader::new(data).map_err(malformed)?;
        let all = reader.tlv_bytes().map_err(malformed)?;
        let element = AnyRef::from_der(all).map_err(malformed)?;
        Ok((Self::of(element, Tag::Sequence)?, all))
    }

    pub(crate) fn next<T: Decode<'a>>(&mut self) -> Result<T>
    where
        T::Error: std::fmt::Display,
    {
        T::decode(&mut self.0).map_err(malformed)
    }

    /// The next one, with its header
    pub(crate) fn next_whole(&mut self, tag: Tag) -> Result<&'a [u8]> {
        Tag::peek(&self.0)
            .map_err(malformed)?
            .assert_eq(tag)
            .map_err(malformed)?;
        self.0.tlv_bytes().map_err(malformed)
    }

    pub(crate) fn oid(&mut self) -> Result<ObjectIdentifier> {
        let oid: AnyRef<'_> = self.next()?;
        check_oid(oid.value())?;
        oid.decode_as().map_err(malformed)
    }

    /// The next one, with its header
    pub(crate) fn integer(&mut self) -> Result<&'a [u8]> {
        let whole = self.next_whole(Tag::Integer)?;
        check_integer(AnyRef::from_der(whole).map_err(malformed)?.value())?;
        Ok(whole)
    }

    /// The next one if the context gives it this number
    pub(crate) fn optional(
        &mut self,
        number: u32,
        constructed: bool,
    ) -> Result<Option<AnyRef<'a>>> {
        let tag = Tag::ContextSpecific {
            constructed,
            number: TagNumber(number),
        };
        if self.0.is_finished() || Tag::peek(&self.0).map_err(malformed)? != tag {
            return Ok(None);
        }
        self.next().map(Some)
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.0.is_finished()
    }

    /// There must be nothing more.
    pub(crate) fn finish(self) -> Result {
        self.0.finish().map_err(malformed)
    }
}

/// The crates do not notice numbers in an object identifier that begin with zeros, or an end in the middle of one.
fn check_oid(oid: &[u8]) -> Result {
    let ends = oid.last().is_some_and(|b| b & 0x80 == 0);
    let padded =
        oid.first() == Some(&0x80) || oid.windows(2).any(|w| w[0] & 0x80 == 0 && w[1] == 0x80);
    if ends && !padded {
        Ok(())
    } else {
        Err(malformed("an object identifier that is none"))
    }
}

fn check_integer(integer: &[u8]) -> Result {
    match integer {
        [] | [0, ..0x80, ..] | [0xff, 0x80..=0xff, ..] => {
            Err(malformed("a number that is not as short as it can be"))
        }
        _ => Ok(()),
    }
}

/// An `AlgorithmIdentifier`, whatever the algorithm
pub(crate) fn check_algorithm(algorithm: AnyRef<'_>) -> Result {
    let mut algorithm = Elements::of(algorithm, Tag::Sequence)?;
    algorithm.oid()?;
    if !algorithm.is_finished() {
        let parameters: AnyRef<'_> = algorithm.next()?;
        match der::Tagged::tag(&parameters) {
            Tag::Null if parameters.value().is_empty() => {}
            Tag::Integer => check_integer(parameters.value())?,
            Tag::ObjectIdentifier => check_oid(parameters.value())?,
            Tag::Sequence | Tag::OctetString => {}
            _ => return Err(malformed("parameters that no algorithm has")),
        }
    }
    algorithm.finish()
}

/// Whether it could be one, also in another time zone, and in any year. The type of the crate begins in 1970, but
/// there are certificates that are valid from the year 0 to the year 9999, which says that they always are.
fn check_time(time: AnyRef<'_>) -> Result {
    let year = match der::Tagged::tag(&time) {
        Tag::UtcTime => 2,
        Tag::GeneralizedTime => 4,
        _ => return Err(malformed("this is no time")),
    };
    let text = time.value();
    let end = text
        .iter()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, zone) = text.split_at(end);
    let within = |fields: &[u8], limits: &[std::ops::RangeInclusive<u8>]| {
        fields
            .chunks(2)
            .zip(limits)
            .all(|(f, limit)| matches!(f, [a, b] if limit.contains(&((a - b'0') * 10 + b - b'0'))))
    };
    let zone = match zone {
        b"Z" => true,
        [b'+' | b'-', offset @ ..] => {
            offset.len() == 4
                && offset.iter().all(u8::is_ascii_digit)
                && within(offset, &[0..=23, 0..=59])
        }
        _ => false,
    };
    let fields = digits.get(year..).filter(|f| f.len() == 10);
    if zone && fields.is_some_and(|f| within(f, &[1..=12, 1..=31, 0..=23, 0..=59, 0..=59])) {
        Ok(())
    } else {
        Err(malformed("this is no time"))
    }
}

/// The strings that OpenSSL allows for in names
fn check_string(string: AnyRef<'_>) -> Result {
    let right = match der::Tagged::tag(&string) {
        Tag::Utf8String => std::str::from_utf8(string.value()).is_ok(),
        Tag::BmpString => string.value().len().is_multiple_of(2),
        Tag::NumericString | Tag::PrintableString | Tag::TeletexString | Tag::Ia5String => true,
        _ => false,
    };
    if right {
        Ok(())
    } else {
        Err(malformed("a name that is no string"))
    }
}

struct Attribute<'a> {
    oid: ObjectIdentifier,
    value: AnyRef<'a>,
    /// Whether it says the same thing as the one before it, in another way
    joined: bool,
}

/// Who somebody is, `C=DE, O=...` for example
fn parse_name<'a>(name: &'a [u8]) -> Result<Vec<Attribute<'a>>> {
    let (mut rdns, _) = Elements::of_first(name)?;
    let mut attributes = Vec::new();
    while !rdns.is_finished() {
        let mut rdn = Elements::of(rdns.next()?, Tag::Set)?;
        let mut joined = false;
        while !rdn.is_finished() {
            let mut attribute = Elements::of(rdn.next()?, Tag::Sequence)?;
            let (oid, value) = (attribute.oid()?, attribute.next()?);
            check_string(value)?;
            attribute.finish()?;
            attributes.push(Attribute { oid, value, joined });
            joined = true;
        }
    }
    Ok(attributes)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Certificate {
    der: Vec<u8>,
    /// Number, issuer and subject are elements with their headers.
    serial: Vec<u8>,
    issuer: Vec<u8>,
    subject: Vec<u8>,
    key: Vec<u8>,
}

impl Certificate {
    /// What comes after it is ignored. `EBADMSG` if it is none.
    pub fn from_der(der: &[u8]) -> Result<Self> {
        let (mut certificate, all) = Elements::of_first(der)?;
        let mut tbs = Elements::of(certificate.next()?, Tag::Sequence)?;
        check_algorithm(certificate.next()?)?;
        let signature: BitStringRef<'_> = certificate.next()?;
        if signature.as_bytes().is_none() {
            return Err(malformed("the signature is not in whole bytes"));
        }
        certificate.finish()?;

        if let Some(version) = tbs.optional(0, true)? {
            let mut version = Elements(SliceReader::new(version.value()).map_err(malformed)?);
            version.integer()?;
            version.finish()?;
        }
        let serial = tbs.integer()?;
        check_algorithm(tbs.next()?)?;
        let issuer = tbs.next_whole(Tag::Sequence)?;
        parse_name(issuer)?;
        // Nobody here asks how long it is valid, but these have to be times.
        let mut validity = Elements::of(tbs.next()?, Tag::Sequence)?;
        for _ in 0..2 {
            let time: AnyRef<'_> = validity.next()?;
            check_time(time)?;
        }
        validity.finish()?;
        let subject = tbs.next_whole(Tag::Sequence)?;
        parse_name(subject)?;
        let key = tbs.next_whole(Tag::Sequence)?;
        let info = AnyRef::from_der(key).map_err(malformed)?;
        let mut info = Elements::of(info, Tag::Sequence)?;
        check_algorithm(info.next()?)?;
        info.next::<BitStringRef<'_>>()?;
        info.finish()?;
        for number in [1, 2] {
            tbs.optional(number, false)?;
        }
        if let Some(extensions) = tbs.optional(3, true)? {
            let mut outer = Elements(SliceReader::new(extensions.value()).map_err(malformed)?);
            let mut extensions = Elements::of(outer.next()?, Tag::Sequence)?;
            outer.finish()?;
            while !extensions.is_finished() {
                let mut extension = Elements::of(extensions.next()?, Tag::Sequence)?;
                extension.oid()?;
                let mut value: AnyRef<'_> = extension.next()?;
                if der::Tagged::tag(&value) == Tag::Boolean {
                    value = extension.next()?;
                }
                if der::Tagged::tag(&value) != Tag::OctetString {
                    return Err(malformed("an extension without a value"));
                }
                extension.finish()?;
            }
        }
        tbs.finish()?;

        Ok(Self {
            der: all.to_vec(),
            serial: serial.to_vec(),
            issuer: issuer.to_vec(),
            subject: subject.to_vec(),
            key: key.to_vec(),
        })
    }

    /// The first certificate in a file. `EBADMSG` if there is none, or that one is damaged.
    pub fn from_pem(text: &[u8]) -> Result<Self> {
        const LABELS: [&str; 3] = ["CERTIFICATE", "X509 CERTIFICATE", "TRUSTED CERTIFICATE"];
        let block = pem::blocks(text)
            .find(|b| LABELS.contains(&b.label))
            .ok_or_else(|| malformed("there is no certificate"))?;
        Self::from_der(&block.data.ok_or_else(|| malformed("it is not base64"))?)
    }

    pub fn der(&self) -> &[u8] {
        &self.der
    }

    /// `INTEGER` in DER
    pub fn serial(&self) -> &[u8] {
        &self.serial
    }

    /// `Name` in DER
    pub fn issuer(&self) -> &[u8] {
        &self.issuer
    }

    /// `EOPNOTSUPP` for a kind of key that is not supported.
    pub fn public_key(&self) -> Result<PublicKey> {
        PublicKey::from_der(&self.key)
    }

    /// `X509_NAME_oneline()`: `/C=DE/O=...`, with whatever is not ASCII as `\xNN`, as OpenSSL 4 does it
    pub fn subject_oneline(&self) -> Result<String> {
        let mut text = String::new();
        for a in parse_name(&self.subject)? {
            let oid = a.oid.to_string();
            let name = ATTRIBUTES.iter().find(|(o, _)| *o == oid);
            text.push(if a.joined { '+' } else { '/' });
            text.push_str(name.map_or(&oid, |(_, name)| name));
            text.push('=');
            for b in a.value.value() {
                match b {
                    // What separates the attributes from each other
                    b'/' | b'+' => text.extend(['\\', char::from(*b)]),
                    b' '..=b'~' => text.push(char::from(*b)),
                    // Writing to a string cannot fail.
                    _ => drop(write!(text, "\\x{b:02X}")),
                }
            }
        }
        Ok(text)
    }
}
