//! The packed dictionaries of cracklib.
//!
//! PATH.pwd has the sorted words in blocks of 16. The first word of a block is there in full, the others as a byte with
//! the number of characters that they share with the word before, and the rest. Each ends with a NUL. PATH.pwi has a
//! header of 12 bytes (the magic, the number of words, the size of the blocks) and the offsets of all blocks, in the
//! order of bytes of the computer that made it. A third file only speeds up the search.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;

use sd_basic::errno::errno_of;
use sd_basic::{Errno, Result};
use sd_compress::decompress_blob_gzip;

const MAGIC: u32 = 0x7077_5631;
const BLOCK_WORDS: u16 = 16;

/// The largest one in use has 15 MB.
const MAX_SIZE: usize = 1 << 30;

pub struct Dictionary {
    words: Vec<u8>,
    /// Where the blocks start in `words`.
    blocks: Vec<u32>,
    count: usize,
}

fn read(path: &[u8], ending: &str) -> Result<Vec<u8>> {
    let path = OsString::from_vec([path, ending.as_bytes()].concat());
    std::fs::read(path).map_err(|e| errno_of(&e))
}

impl Dictionary {
    pub fn open(path: &[u8]) -> Result<Self> {
        let words = match read(path, ".pwd") {
            Err(Errno::ENOENT) => decompress_blob_gzip(&read(path, ".pwd.gz")?, MAX_SIZE)?,
            words => words?,
        };
        Self::new(words, &read(path, ".pwi")?)
    }

    fn new(words: Vec<u8>, index: &[u8]) -> Result<Self> {
        let (numbers, _) = index.as_chunks::<4>();
        let &[magic, count, size, ref blocks @ ..] = numbers else {
            return Err(Errno::EBADMSG);
        };
        let big_endian = match MAGIC {
            m if m == u32::from_le_bytes(magic) => false,
            m if m == u32::from_be_bytes(magic) => true,
            _ => return Err(Errno::EBADMSG),
        };
        let number = |b| {
            if big_endian {
                u32::from_be_bytes(b)
            } else {
                u32::from_le_bytes(b)
            }
        };
        // Only the first two bytes are used.
        let size = if big_endian {
            u16::from_be_bytes([size[0], size[1]])
        } else {
            u16::from_le_bytes([size[0], size[1]])
        };
        let count = number(count) as usize;
        if size != BLOCK_WORDS || count == 0 {
            return Err(Errno::EBADMSG);
        }
        Ok(Self {
            words,
            blocks: blocks.iter().map(|b| number(*b)).collect(),
            count,
        })
    }

    /// The words of a block, up to the first damage.
    fn block(&self, i: usize) -> impl Iterator<Item = Vec<u8>> {
        let start = self.blocks.get(i).map_or(usize::MAX, |b| *b as usize);
        let rest = self.words.get(start..).unwrap_or_default();
        let left = self.count.saturating_sub(i * usize::from(BLOCK_WORDS));
        let mut strings = rest.split(|b| *b == 0);
        let mut last: Option<Vec<u8>> = None;
        std::iter::from_fn(move || {
            let string = strings.next()?;
            let word = match &last {
                None => string.to_vec(),
                Some(last) => {
                    // A NUL as the number has been taken for the end of a string.
                    let (shared, new) = match string.split_first() {
                        Some((shared, new)) => (usize::from(*shared), new),
                        None => (0, strings.next()?),
                    };
                    [last.get(..shared)?, new].concat()
                }
            };
            last = Some(word.clone());
            Some(word)
        })
        .take(left.min(BLOCK_WORDS.into()))
    }

    /// `GetPW()`, which only cracklib's tests call. They count from 0.
    #[doc(hidden)]
    pub fn word(&self, number: usize) -> Option<Vec<u8>> {
        let size = usize::from(BLOCK_WORDS);
        self.block(number / size).nth(number % size)
    }

    pub fn contains(&self, word: &[u8]) -> bool {
        let (mut from, mut to) = (0, self.blocks.len());
        // The last block that does not start behind the word.
        while from < to {
            let middle = from.midpoint(to);
            let Some(first) = self.block(middle).next() else {
                return false;
            };
            if first.as_slice() <= word {
                from = middle + 1;
            } else {
                to = middle;
            }
        }
        from > 0 && self.block(from - 1).any(|w| w == word)
    }
}

#[cfg(test)]
#[path = "tests/dictionary.rs"]
pub mod tests;
