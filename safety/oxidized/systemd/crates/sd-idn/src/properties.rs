//! What Unicode's data say about a character, as far as IDNA asks for it.

use crate::tables::{CLASSES, MAPPED, MAPPED_TEXT, RANGES};

/// UTS #46, 5: the status in IdnaMappingTable.txt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Disallowed,
    Valid,
    /// NV8 or XV8: IDNA 2008 excludes the character.
    ValidOnlyInUts46,
    Mapped,
    /// To something with a sign in ASCII that names do not have. This was a status of its own before Unicode 16.
    MappedToSign,
    /// NFC_Quick_Check=No: no normalization leaves the character.
    MappedAndDecomposed,
    Ignored,
    /// Mapped or ignored in the transitional mode.
    Deviation,
}

/// Bidi_Class, as far as RFC 5893 makes a difference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bidi {
    Other,
    L,
    R,
    Al,
    An,
    En,
    /// ES, CS, ET, ON and BN
    Neutral,
    Nsm,
}

/// Joining_Type
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Joining {
    None,
    Left,
    Right,
    Dual,
    Transparent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Properties {
    pub status: Status,
    pub bidi: Bidi,
    pub joining: Joining,
    /// General_Category M
    pub is_mark: bool,
    pub combining_class: u8,
}

pub fn properties(c: char) -> &'static Properties {
    let c = u32::from(c);
    let i = RANGES.partition_point(|range| range >> 8 <= c);
    // The first range starts with 0.
    &CLASSES[(RANGES[i - 1] & 0xff) as usize]
}

/// For a character that is mapped, or deviates.
pub fn push_mapped(out: &mut Vec<char>, c: char) {
    let c = u32::from(c);
    let i = MAPPED.partition_point(|(start, _)| *start <= c);
    let Some((start, to)) = i.checked_sub(1).map(|i| MAPPED[i]) else {
        return;
    };
    if let Some(to) = char::from_u32(to + (c - start)) {
        out.push(to);
    } else {
        // Above the largest character: a length, and where the text starts.
        let (len, at) = ((to >> 24 & 0x7f) as usize, (to & 0xff_ffff) as usize);
        let text = MAPPED_TEXT.get(at..at + len).unwrap_or_default();
        out.extend(str::from_utf8(text).unwrap_or_default().chars());
    }
}
