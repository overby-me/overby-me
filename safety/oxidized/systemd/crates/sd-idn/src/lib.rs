//! Domain names with characters outside of ASCII: IDNA 2008 (RFC 5890 to 5893) after the mapping of UTS #46, with the
//! data of Unicode in `tables.rs`. It does what libidn2 does for systemd: [`to_ascii()`] is `idn2_lookup_u8()` with
//! `IDN2_NFC_INPUT` and either of its two modes, [`to_unicode()`] is `idn2_to_unicode_8z8z()`.
//!
//! libidn2 is GPL-2.0-or-later or LGPL-3.0-or-later, so its sources were not read. The rules come from the
//! specifications. Where these leave a choice, or where it does something else, the compiled library 2.3.8 was asked, and
//! a comment says so. Its texts for errors were recorded as well.
//!
//! What the library can do beyond that is missing: registration, names in the encoding of the locale, and flags.

mod normalize;
mod properties;
mod punycode;
mod tables;

use std::fmt;

use normalize::nfc;
use properties::{Bidi, Joining, Status, properties, push_mapped};

/// RFC 1034, 3.1
const LABEL_MAX: usize = 63;
/// RFC 1034, 3.1: 255 with the length of the first label and the empty one at the end. A dot at the end is not counted.
const NAME_MAX: usize = 253;
/// UTS #46, 4: "xn--"
const PREFIX: &str = "xn--";

/// How to deal with characters that IDNA 2003 and 2008 treat differently, UTS #46, 4.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// They stay, and only the characters of IDNA 2008 are allowed.
    Nontransitional,
    /// They are mapped, and all that UTS #46 allows is allowed. The library checks neither joiners nor directions then.
    Transitional,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Punycode with characters that it does not have, or that ends too early.
    BadPunycode,
    /// Punycode with a number or a character that is too large.
    PunycodeOverflow,
    /// A label with characters outside of ASCII is too long.
    PunycodeTooBig,
    NameTooBig,
    LabelTooBig,
    /// An encoded label is not in the normalization form C.
    NotNormalized,
    /// Hyphens at the third and fourth place.
    TwoHyphens,
    /// A hyphen at the start or at the end of a label.
    HyphenAtEnd,
    LeadingCombining,
    Disallowed,
    /// A joiner that has no effect where it is.
    Joiner,
    Bidi,
    /// An encoded label has a character that would have been mapped.
    NotMapped,
    /// A character that deviates came out of the mapping in the transitional mode.
    Deviates,
    /// The label would not be the same after encoding it again, or has a character of ASCII next to others that is no
    /// letter, digit, hyphen or underscore.
    RoundTrip,
}

impl Error {
    /// The number that libidn2 has for it.
    pub fn number(self) -> i32 {
        match self {
            Self::BadPunycode => -202,
            Self::PunycodeTooBig => -203,
            Self::PunycodeOverflow => -204,
            Self::NameTooBig => -205,
            Self::LabelTooBig => -206,
            Self::NotNormalized => -300,
            Self::TwoHyphens => -301,
            Self::HyphenAtEnd => -302,
            Self::LeadingCombining => -303,
            Self::Disallowed => -304,
            Self::Joiner => -305,
            Self::Bidi => -310,
            Self::Deviates => -312,
            Self::NotMapped => -313,
            Self::RoundTrip => -314,
        }
    }
}

impl fmt::Display for Error {
    /// As recorded from the library.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BadPunycode => "string contains invalid punycode data",
            Self::PunycodeTooBig => "punycode encoded data will be too large",
            Self::PunycodeOverflow => "punycode conversion resulted in overflow",
            Self::NameTooBig => "domain name longer than 255 characters",
            Self::LabelTooBig => "domain label longer than 63 characters",
            Self::NotNormalized => "string is not in Unicode NFC format",
            Self::TwoHyphens => "string contains forbidden two hyphens pattern",
            Self::HyphenAtEnd => "string start/ends with forbidden hyphen",
            Self::LeadingCombining => "string contains a forbidden leading combining character",
            Self::Disallowed => "string contains a disallowed character",
            Self::Joiner => "string contains a forbidden context-j character",
            Self::Bidi => "string has forbidden bi-directional properties",
            Self::Deviates => "domain label has character forbidden in transitional mode (TR46)",
            Self::NotMapped => {
                "domain label has character forbidden in non-transitional mode (TR46)"
            }
            Self::RoundTrip => "A-label roundtrip failed",
        })
    }
}

impl std::error::Error for Error {}

type Result<T = ()> = std::result::Result<T, Error>;

fn is_ascii(text: &[char]) -> bool {
    text.iter().all(char::is_ascii)
}

/// A part of the name between two dots.
struct Label<'a> {
    /// As it was given, but mapped.
    text: &'a [char],
    /// What it stands for, if it begins with the prefix.
    decoded: Option<Vec<char>>,
}

impl Label<'_> {
    fn unicode(&self) -> &[char] {
        self.decoded.as_deref().unwrap_or(self.text)
    }
}

/// UTS #46, 4.2: the name as it is in the DNS. Empty labels are no error, as in the library.
///
/// Of several mistakes the library reports a certain one, which matters: systemd tries the transitional mode after
/// [`Error::Disallowed`] only, and has other errors for names that are too long. Hence the order of the checks.
pub fn to_ascii(name: &str, mode: Mode) -> Result<String> {
    let name = map(name, mode)?;
    // As observed. It is no name for the DNS anyway.
    if name.len() > NAME_MAX + 1 {
        return Err(Error::NameTooBig);
    }
    let name = nfc(name);
    let labels: Vec<_> = name
        .split(|c| *c == '.')
        .map(|text| {
            let decoded = strip_prefix(text).map(decode_for_ascii).transpose()?;
            Ok(Label { text, decoded })
        })
        .collect::<Result<_>>()?;
    // The mistake in the last label counts here, and the first one below.
    for label in labels.iter().rev() {
        check_form(label, mode)?;
    }
    let mut out = String::new();
    for (i, label) in labels.iter().enumerate() {
        if i > 0 {
            out.push('.');
        }
        push_ascii(&mut out, label, mode)?;
    }
    if out.strip_suffix('.').unwrap_or(&out).len() > NAME_MAX {
        return Err(Error::NameTooBig);
    }
    Ok(out)
}

/// UTS #46, 4, steps 1 and 3.
fn map(name: &str, mode: Mode) -> Result<Vec<char>> {
    let mut out = Vec::new();
    for c in name.chars() {
        match properties(c).status {
            Status::Valid | Status::ValidOnlyInUts46 => out.push(c),
            Status::Deviation if mode == Mode::Nontransitional => out.push(c),
            Status::Deviation
            | Status::Mapped
            | Status::MappedToSign
            | Status::MappedAndDecomposed => push_mapped(&mut out, c),
            Status::Ignored => {}
            Status::Disallowed => return Err(Error::Disallowed),
        }
    }
    Ok(out)
}

/// UTS #46, 4, step 4, but the checks that [`push_ascii()`] makes.
fn check_form(label: &Label<'_>, mode: Mode) -> Result {
    let text = label.unicode();
    let status = |c: &char| properties(*c).status;
    if let Some(decoded) = &label.decoded
        && (decoded
            .iter()
            .any(|c| status(c) == Status::MappedAndDecomposed)
            || nfc(decoded.clone()) != *decoded)
    {
        return Err(Error::NotNormalized);
    }
    check_hyphens(text)?;
    if text.first().is_some_and(|c| properties(*c).is_mark) {
        return Err(Error::LeadingCombining);
    }
    if label.decoded.is_none() {
        // Out of "ẞ", for which UTS #46 has another mapping in this mode. The library does not.
        if mode == Mode::Transitional && text.iter().any(|c| status(c) == Status::Deviation) {
            return Err(Error::Deviates);
        }
    } else if text.iter().any(|c| {
        // Not those that are mapped to a sign, which the library lets through.
        matches!(
            status(c),
            Status::Mapped | Status::Ignored | Status::Disallowed
        )
    }) {
        return Err(Error::NotMapped);
    }
    Ok(())
}

/// UTS #46, 4.2, steps 2 to 4, for one label.
fn push_ascii(out: &mut String, label: &Label<'_>, mode: Mode) -> Result {
    if label.decoded.is_none() && is_ascii(label.text) {
        if label.text.len() > LABEL_MAX {
            return Err(Error::LabelTooBig);
        }
        out.extend(label.text);
        return Ok(());
    }
    let text = label.unicode();
    if mode == Mode::Nontransitional {
        check_idna2008(text)?;
    }
    let start = out.len();
    out.push_str(PREFIX);
    punycode::encode(out, text, LABEL_MAX - PREFIX.len())?;
    // RFC 5891, 5.4
    let is_same = label.decoded.is_none() || out[start..].chars().eq(label.text.iter().copied());
    if !is_same || !text.iter().all(is_ldh_or_other) {
        return Err(Error::RoundTrip);
    }
    Ok(())
}

/// What may be in a label that has other characters than ASCII. The library allows "_" next to LDH, RFC 5890, 2.3.1.
fn is_ldh_or_other(c: &char) -> bool {
    !c.is_ascii() || c.is_ascii_alphanumeric() || matches!(c, '-' | '_')
}

/// Labels that say that they are encoded. The library takes the prefix in capital letters as well, which RFC 5890,
/// 2.3.2.1 wants.
fn strip_prefix(label: &[char]) -> Option<&[char]> {
    let (prefix, rest) = label.split_at_checked(PREFIX.len())?;
    prefix
        .iter()
        .zip(PREFIX.chars())
        .all(|(a, b)| a.eq_ignore_ascii_case(&b))
        .then_some(rest)
}

/// UTS #46, 4.1, 2 and 3: the same as RFC 5891, 4.2.3.1.
fn check_hyphens(label: &[char]) -> Result {
    if label.get(2..4) == Some(&['-', '-']) {
        return Err(Error::TwoHyphens);
    }
    if label.first() == Some(&'-') || label.last() == Some(&'-') {
        return Err(Error::HyphenAtEnd);
    }
    Ok(())
}

/// What is behind the prefix. The library also wants the characters of ASCII in there to be some that may be next to
/// others, and the result not to be too long.
fn decode(encoded: &[char]) -> Result<Vec<char>> {
    if !encoded.iter().all(|c| c.is_ascii() && is_ldh_or_other(c)) {
        return Err(Error::BadPunycode);
    }
    punycode::decode(encoded, LABEL_MAX)
}

/// The library takes "_" for the digit "a", and finds out when the label is not the same after encoding it again, if not before.
fn decode_for_ascii(encoded: &[char]) -> Result<Vec<char>> {
    let digits = encoded.iter().rposition(|c| *c == '-').map_or(0, |i| i + 1);
    let mut encoded = encoded.to_vec();
    for c in &mut encoded[digits..] {
        if *c == '_' {
            *c = 'a';
        }
    }
    decode(&encoded)
}

/// The rules of RFC 5892 for characters, joiners and directions. Those for other characters that need a context are not
/// checked, which RFC 5891, 5.4 leaves open for lookups.
fn check_idna2008(label: &[char]) -> Result {
    let is_disallowed =
        |c: &char| !c.is_ascii() && properties(*c).status == Status::ValidOnlyInUts46;
    if label.iter().any(is_disallowed) {
        return Err(Error::Disallowed);
    }
    if !(0..label.len()).all(|i| may_join(label, i)) {
        return Err(Error::Joiner);
    }
    if !has_valid_directions(label) {
        return Err(Error::Bidi);
    }
    Ok(())
}

/// RFC 5892, A.1 and A.2: whether U+200C or U+200D has an effect there. The other deviating characters may be anywhere.
fn may_join(label: &[char], i: usize) -> bool {
    /// Canonical_Combining_Class
    const VIRAMA: u8 = 9;
    let (before, after) = label.split_at(i);
    match after.split_first() {
        Some(('\u{200c}', after)) => {
            let joining = |c: &&char| properties(**c).joining;
            before
                .last()
                .is_some_and(|c| properties(*c).combining_class == VIRAMA)
                || before
                    .iter()
                    .rev()
                    .find(|c| joining(c) != Joining::Transparent)
                    .is_some_and(|c| matches!(joining(&c), Joining::Left | Joining::Dual))
                    && after
                        .iter()
                        .find(|c| joining(c) != Joining::Transparent)
                        .is_some_and(|c| matches!(joining(&c), Joining::Right | Joining::Dual))
        }
        Some(('\u{200d}', _)) => before
            .last()
            .is_some_and(|c| properties(*c).combining_class == VIRAMA),
        _ => true,
    }
}

/// RFC 5893, 2, but as the library does it. It looks at each label for itself, as if there were no others. It does not
/// know rule 4, that there are not both European and Arabic numbers. And of rule 3 it only wants that the last character
/// is one of those that may come last, whatever a mark that does so belongs to.
fn has_valid_directions(label: &[char]) -> bool {
    let bidi = |c: &char| properties(*c).bidi;
    let is_rtl = |b| matches!(b, Bidi::R | Bidi::Al | Bidi::An);
    if !label.iter().any(|c| is_rtl(bidi(c))) {
        return true;
    }
    let last = label.last().map(bidi);
    let has = |b| label.iter().any(|c| bidi(c) == b);
    match label.first().map(bidi) {
        Some(Bidi::R | Bidi::Al) => {
            !has(Bidi::L)
                && !has(Bidi::Other)
                && matches!(
                    last,
                    Some(Bidi::R | Bidi::Al | Bidi::En | Bidi::An | Bidi::Nsm)
                )
        }
        // Rule 5 allows no character from right to left, and there is one.
        _ => false,
    }
}

/// UTS #46, 4.3, but as the library does it: encoded labels are decoded, and nothing is mapped or checked but lengths.
pub fn to_unicode(name: &str) -> Result<String> {
    /// In characters, with all dots.
    const MAX: usize = 255;
    let mut out = Vec::new();
    for (i, label) in name.split('.').enumerate() {
        if i > 0 {
            out.push('.');
        }
        let mut label: Vec<_> = label.chars().collect();
        if let Some(encoded) = strip_prefix(&label) {
            label = decode(encoded)?;
        }
        if label.len() > LABEL_MAX {
            return Err(Error::LabelTooBig);
        }
        out.append(&mut label);
        if out.len() > MAX {
            return Err(Error::NameTooBig);
        }
    }
    Ok(out.into_iter().collect())
}

#[cfg(test)]
#[path = "tests/cases.rs"]
mod cases;

#[cfg(test)]
#[path = "tests/idna.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/library.rs"]
mod library_tests;

#[cfg(test)]
#[path = "tests/unicode.rs"]
mod unicode_tests;

#[cfg(test)]
#[path = "tests/fuzz.rs"]
mod fuzz_tests;
