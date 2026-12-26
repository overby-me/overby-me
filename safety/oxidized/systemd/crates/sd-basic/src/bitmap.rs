//! Sets of small numbers, such as exit codes and signals.

use crate::{Errno, Result};

const BITMAPS_MAX_ENTRY: u32 = 0xffff;

#[derive(Clone, Debug, Default)]
pub struct Bitmap {
    bitmaps: Vec<u64>,
}

impl Bitmap {
    pub const fn new() -> Self {
        Self {
            bitmaps: Vec::new(),
        }
    }

    /// `ERANGE` for numbers over 65535.
    pub fn set(&mut self, n: u32) -> Result {
        if n > BITMAPS_MAX_ENTRY {
            return Err(Errno::ERANGE);
        }
        let offset = n as usize / 64;
        if offset >= self.bitmaps.len() {
            self.bitmaps.resize(offset + 1, 0);
        }
        self.bitmaps[offset] |= 1 << (n % 64);
        Ok(())
    }

    pub fn unset(&mut self, n: u32) {
        if let Some(word) = self.bitmaps.get_mut(n as usize / 64) {
            *word &= !(1 << (n % 64));
        }
    }

    pub fn is_set(&self, n: u32) -> bool {
        self.bitmaps
            .get(n as usize / 64)
            .is_some_and(|word| word >> (n % 64) & 1 != 0)
    }

    pub fn is_clear(&self) -> bool {
        self.bitmaps.iter().all(|word| *word == 0)
    }

    pub fn clear(&mut self) {
        self.bitmaps.clear();
    }

    /// The members in ascending order.
    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.bitmaps.len() as u32 * 64).filter(|n| self.is_set(*n))
    }
}

impl PartialEq for Bitmap {
    fn eq(&self, other: &Self) -> bool {
        let (short, long) = if self.bitmaps.len() < other.bitmaps.len() {
            (&self.bitmaps, &other.bitmaps)
        } else {
            (&other.bitmaps, &self.bitmaps)
        };
        let (common, rest) = long.split_at(short.len());
        common == short.as_slice() && rest.iter().all(|word| *word == 0)
    }
}

impl Eq for Bitmap {}

#[cfg(test)]
#[path = "tests/bitmap.rs"]
mod tests;
