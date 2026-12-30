//! Sets of bytes and of characters.

use std::collections::HashSet;
use std::sync::Arc;

/// One more than the last character
const END: u32 = 0x11_0000;
/// The first character that is not in the bitmap
const WIDE: u32 = 0x100;

/// Bytes, or the first 256 characters
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Bytes([u64; 4]);

impl Bytes {
    pub const EMPTY: Self = Self([0; 4]);
    pub const FULL: Self = Self([u64::MAX; 4]);

    pub fn of(f: impl Fn(u8) -> bool) -> Self {
        let mut s = Self::EMPTY;
        (0..=255).filter(|c| f(*c)).for_each(|c| s.insert(c));
        s
    }

    pub fn insert(&mut self, c: u8) {
        self.0[usize::from(c >> 6)] |= 1 << (c & 63);
    }

    pub fn contains(&self, c: u8) -> bool {
        self.0[usize::from(c >> 6)] & 1 << (c & 63) != 0
    }

    pub fn union(&mut self, other: &Self) {
        self.0.iter_mut().zip(other.0).for_each(|(a, b)| *a |= b);
    }

    fn iter(&self) -> impl Iterator<Item = u8> {
        (0..=255).filter(|c| self.contains(*c))
    }
}

/// The characters from 256 on. Where the pattern is about bytes nobody asks for them.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Wide {
    None,
    All,
    /// Where ranges begin and end in turn, in ascending order. The last one may have no end.
    Some(Arc<[u32]>),
}

/// Characters
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Set {
    first: Bytes,
    wide: Wide,
}

/// The place in a list of begins and ends tells whether a character is in one of the ranges.
fn is_within(bounds: &[u32], c: u32) -> bool {
    bounds.partition_point(|b| *b <= c) % 2 == 1
}

impl Wide {
    fn new(bounds: Vec<u32>) -> Self {
        match bounds[..] {
            [] => Self::None,
            [WIDE] => Self::All,
            _ => Self::Some(bounds.into()),
        }
    }

    fn bounds(&self) -> &[u32] {
        match self {
            Self::None => &[],
            Self::All => &[WIDE],
            Self::Some(bounds) => bounds,
        }
    }

    fn contains(&self, c: u32) -> bool {
        match self {
            Self::None => false,
            Self::All => true,
            Self::Some(bounds) => is_within(bounds, c),
        }
    }

    fn combined(&self, other: &Self, f: impl Fn(bool, bool) -> bool) -> Self {
        let (mut a, mut b) = (self.bounds(), other.bounds());
        let (mut in_a, mut in_b) = (false, false);
        let mut bounds = Vec::with_capacity(a.len() + b.len());
        let mut is_in = false;
        let mut at = WIDE;
        loop {
            if a.first() == Some(&at) {
                (in_a, a) = (!in_a, &a[1..]);
            }
            if b.first() == Some(&at) {
                (in_b, b) = (!in_b, &b[1..]);
            }
            if f(in_a, in_b) != is_in {
                is_in = !is_in;
                bounds.push(at);
            }
            at = match (a.first(), b.first()) {
                (Some(a), Some(b)) => *a.min(b),
                (Some(next), None) | (None, Some(next)) => *next,
                (None, None) => return Self::new(bounds),
            };
        }
    }
}

impl Set {
    pub const EMPTY: Self = Self {
        first: Bytes::EMPTY,
        wide: Wide::None,
    };
    pub const FULL: Self = Self {
        first: Bytes::FULL,
        wide: Wide::All,
    };

    /// Of the first 256 characters
    pub fn of(f: impl Fn(u8) -> bool) -> Self {
        Self {
            first: Bytes::of(f),
            wide: Wide::None,
        }
    }

    /// Where ranges begin and end in turn, in ascending order. The last one may have no end.
    pub fn of_bounds(bounds: &[u32]) -> Self {
        let n = bounds.partition_point(|b| *b < WIDE);
        let mut wide = bounds[n..].to_vec();
        if n % 2 == 1 {
            // A range goes on beyond the bitmap.
            if wide.first() == Some(&WIDE) {
                wide.remove(0);
            } else {
                wide.insert(0, WIDE);
            }
        }
        if wide.last() == Some(&END) {
            wide.pop();
        }
        Self {
            first: Bytes::of(|c| is_within(bounds, u32::from(c))),
            wide: Wide::new(wide),
        }
    }

    pub fn of_range(from: u32, to: u32) -> Self {
        Self::of_bounds(&[from, to + 1])
    }

    pub fn of_chars(chars: &[u32]) -> Self {
        let mut chars = chars.to_vec();
        chars.sort_unstable();
        chars.dedup();
        let bounds: Vec<u32> = chars
            .chunk_by(|a, b| a + 1 == *b)
            .flat_map(|run| [run[0], run[run.len() - 1] + 1])
            .collect();
        Self::of_bounds(&bounds)
    }

    /// The first and the last character of each range, in any order
    pub fn of_ranges(mut ranges: Vec<(u32, u32)>) -> Self {
        ranges.sort_unstable();
        let mut bounds: Vec<u32> = Vec::new();
        for (from, to) in ranges {
            match bounds.last_mut() {
                Some(end) if *end >= from => *end = (*end).max(to + 1),
                _ => bounds.extend([from, to + 1]),
            }
        }
        Self::of_bounds(&bounds)
    }

    pub fn contains(&self, c: u32) -> bool {
        match u8::try_from(c) {
            Ok(c) => self.first.contains(c),
            Err(_) => self.wide.contains(c),
        }
    }

    pub fn contains_byte(&self, c: u8) -> bool {
        self.first.contains(c)
    }

    pub fn combined(&self, other: &Self, f: impl Fn(bool, bool) -> bool) -> Self {
        Self {
            first: Bytes::of(|c| f(self.first.contains(c), other.first.contains(c))),
            wide: self.wide.combined(&other.wide, f),
        }
    }

    pub fn union(&mut self, other: &Self) {
        self.first.union(&other.first);
        if other.wide != Wide::None {
            self.wide = self.wide.combined(&other.wide, |a, b| a || b);
        }
    }

    pub fn inverted(&self) -> Self {
        self.combined(&Self::EMPTY, |a, _| !a)
    }

    /// All characters, unless there are more than `max`.
    pub fn chars(&self, max: usize) -> Option<Vec<u32>> {
        let mut all: Vec<u32> = self.first.iter().map(u32::from).collect();
        for range in self.wide.bounds().chunks(2) {
            let end = range.get(1).copied().unwrap_or(END);
            if (end - range[0]) as usize > max {
                return None;
            }
            all.extend(range[0]..end);
        }
        (all.len() <= max).then_some(all)
    }

    /// The first bytes in UTF-8
    pub fn first_bytes(&self) -> Bytes {
        // Also for surrogates, where a range can begin or end although no text has them
        let lead = |c: u32| match c {
            0..0x80 => c as u8,
            0x80..0x800 => 0xc0 | (c >> 6) as u8,
            0x800..0x1_0000 => 0xe0 | (c >> 12) as u8,
            _ => 0xf0 | (c >> 18) as u8,
        };
        let mut all = Bytes::EMPTY;
        self.first
            .iter()
            .for_each(|c| all.insert(lead(u32::from(c))));
        for range in self.wide.bounds().chunks(2) {
            let last = range.get(1).copied().unwrap_or(END) - 1;
            for c in lead(range[0])..=lead(last) {
                all.insert(c);
            }
        }
        all
    }

    /// Without what does not matter for bytes
    pub fn narrow(self) -> Self {
        Self {
            wide: Wide::None,
            ..self
        }
    }

    /// Lets go of the memory if `known` has the same ranges, and otherwise adds them there. Returns by how much that has grown.
    pub fn share(&mut self, known: &mut HashSet<Arc<[u32]>>) -> usize {
        let Wide::Some(bounds) = &mut self.wide else {
            return 0;
        };
        if let Some(old) = known.get(bounds) {
            *bounds = Arc::clone(old);
            return 0;
        }
        known.insert(Arc::clone(bounds));
        bounds.len()
    }

    /// What it takes in addition to its own size, in bytes
    pub fn heap_size(&self) -> usize {
        size_of_val(self.wide.bounds())
    }

    pub fn first(&self) -> &Bytes {
        &self.first
    }
}
