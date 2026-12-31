//! What tells whether unpacked data is what was packed.

use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    None,
    Crc32,
    Crc64,
    Sha256,
}

impl Check {
    /// From the header of a stream. None for the kinds that are not defined yet.
    pub fn from_id(id: u8) -> Option<Self> {
        [Self::None, Self::Crc32, Self::Crc64, Self::Sha256]
            .into_iter()
            .find(|check| check.id() == id)
    }

    pub fn id(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Crc32 => 1,
            Self::Crc64 => 4,
            Self::Sha256 => 10,
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "none" => Self::None,
            "crc32" => Self::Crc32,
            "crc64" => Self::Crc64,
            "sha256" => Self::Sha256,
            _ => return None,
        })
    }
}

/// In bytes, also of those that are not defined yet.
pub fn size_of_check(id: u8) -> usize {
    match id {
        0 => 0,
        1..=3 => 4,
        4..=6 => 8,
        7..=9 => 16,
        10..=12 => 32,
        _ => 64,
    }
}

const fn table(polynomial: u64) -> [[u64; 256]; 8] {
    let mut table = [[0; 256]; 8];
    let mut byte = 0;
    while byte < 256 {
        let mut value = byte as u64;
        let mut bit = 0;
        while bit < 8 {
            value = (value >> 1) ^ (polynomial * (value & 1));
            bit += 1;
        }
        table[0][byte] = value;
        byte += 1;
    }
    let mut row = 1;
    while row < 8 {
        let mut byte = 0;
        while byte < 256 {
            let before = table[row - 1][byte];
            table[row][byte] = (before >> 8) ^ table[0][(before & 0xff) as usize];
            byte += 1;
        }
        row += 1;
    }
    table
}

static CRC32: [[u64; 256]; 8] = table(0xEDB8_8320);
static CRC64: [[u64; 256]; 8] = table(0xC96C_5795_D787_0F42);

/// Eight bytes at a time. Before and after it all bits of the value are the other way round.
fn update(table: &[[u64; 256]; 8], mut value: u64, bytes: &[u8]) -> u64 {
    let (chunks, rest) = bytes.as_chunks::<8>();
    for chunk in chunks {
        let chunk = value ^ u64::from_le_bytes(*chunk);
        value = (0..8).fold(0, |sum, n| {
            sum ^ table[7 - n][(chunk >> (8 * n) & 0xff) as usize]
        });
    }
    rest.iter().fold(value, |value, byte| {
        (value >> 8) ^ table[0][((value ^ u64::from(*byte)) & 0xff) as usize]
    })
}

pub fn crc32(bytes: &[u8]) -> u32 {
    !update(&CRC32, u64::from(u32::MAX), bytes) as u32
}

pub enum Checker {
    None,
    Crc32(u64),
    Crc64(u64),
    Sha256(Box<Sha256>),
}

impl Checker {
    pub fn new(check: Check) -> Self {
        match check {
            Check::None => Self::None,
            Check::Crc32 => Self::Crc32(u64::from(u32::MAX)),
            Check::Crc64 => Self::Crc64(u64::MAX),
            Check::Sha256 => Self::Sha256(Box::default()),
        }
    }

    pub fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::None => {}
            Self::Crc32(value) => *value = update(&CRC32, *value, bytes),
            Self::Crc64(value) => *value = update(&CRC64, *value, bytes),
            Self::Sha256(hasher) => hasher.update(bytes),
        }
    }

    pub fn finish(self) -> Vec<u8> {
        match self {
            Self::None => Vec::new(),
            Self::Crc32(value) => (!value as u32).to_le_bytes().to_vec(),
            Self::Crc64(value) => (!value).to_le_bytes().to_vec(),
            Self::Sha256(hasher) => hasher.finalize().to_vec(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Check, Checker, crc32};

    /// The values for this text are in the catalogue of CRC algorithms.
    #[test]
    fn has_the_known_values() {
        const TEXT: &[u8] = b"123456789";
        assert_eq!(crc32(TEXT), 0xCBF4_3926);
        for cut in 0..TEXT.len() {
            let mut checker = Checker::new(Check::Crc64);
            checker.update(&TEXT[..cut]);
            checker.update(&TEXT[cut..]);
            assert_eq!(checker.finish(), 0x995D_C9BB_DF19_39FAu64.to_le_bytes());
        }
    }
}
