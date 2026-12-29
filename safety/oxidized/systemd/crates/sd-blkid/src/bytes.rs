//! Fields of structures on disks.

/// All of these panic outside of the slice. So `at` is a constant within what was read, or was checked.
pub(crate) trait Fields {
    fn bytes<const N: usize>(&self, at: usize) -> [u8; N];

    fn le16(&self, at: usize) -> u16 {
        u16::from_le_bytes(self.bytes(at))
    }
    fn le32(&self, at: usize) -> u32 {
        u32::from_le_bytes(self.bytes(at))
    }
    fn le64(&self, at: usize) -> u64 {
        u64::from_le_bytes(self.bytes(at))
    }
    fn be16(&self, at: usize) -> u16 {
        u16::from_be_bytes(self.bytes(at))
    }
    fn be32(&self, at: usize) -> u32 {
        u32::from_be_bytes(self.bytes(at))
    }
    fn be64(&self, at: usize) -> u64 {
        u64::from_be_bytes(self.bytes(at))
    }
}

impl Fields for [u8] {
    fn bytes<const N: usize>(&self, at: usize) -> [u8; N] {
        let mut field = [0; N];
        field.copy_from_slice(&self[at..at + N]);
        field
    }
}

/// `strnlen()`: up to the first NUL.
pub(crate) fn until_nul(s: &[u8]) -> &[u8] {
    s.split(|b| *b == 0).next().unwrap_or_default()
}

/// `isspace()` in the C locale, which unlike `is_ascii_whitespace()` has the vertical tab.
pub(crate) fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t'..=b'\r')
}

pub(crate) fn rtrim(mut s: &[u8]) -> &[u8] {
    while let [head @ .., last] = s
        && is_space(*last)
    {
        s = head;
    }
    s
}

pub(crate) fn ltrim(mut s: &[u8]) -> &[u8] {
    while let [first, tail @ ..] = s
        && is_space(*first)
    {
        s = tail;
    }
    s
}

pub(crate) fn is_empty_id(id: &[u8]) -> bool {
    id.iter().all(|b| *b == 0)
}

/// Of 16 bytes in the order in which they are.
pub(crate) fn unparse_uuid(id: &[u8; 16]) -> String {
    let mut s = String::with_capacity(36);
    for (i, b) in id.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            s.push('-');
        }
        for digit in [b >> 4, b & 0xf] {
            s.push(char::from_digit(digit.into(), 16).unwrap_or('0'));
        }
    }
    s
}

/// A GUID of Microsoft has its first three fields in little endian.
pub(crate) fn swap_guid(mut id: [u8; 16]) -> [u8; 16] {
    id[0..4].reverse();
    id[4..6].reverse();
    id[6..8].reverse();
    id
}
