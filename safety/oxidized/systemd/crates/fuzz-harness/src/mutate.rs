//! Makes input from other input. It knows bytes, numbers, words and lines, which goes for binary formats and for text.

use std::collections::BTreeSet;

/// splitmix64. One for each round, so that a round gives the same input whatever happened in the others.
pub struct Random(u64);

impl Random {
    pub const fn new(seed: u64, round: u64) -> Self {
        Self(seed.wrapping_mul(0xD6E8_FEB8_6659_FD93) ^ round.wrapping_mul(0xA076_1D64_78BD_642F))
    }

    const fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Less than `n`, and 0 if that is 0.
    const fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }

    /// Small lengths more often than large ones.
    fn length(&mut self, max: usize) -> usize {
        let most = match self.below(20) {
            0 => max,
            1 | 2 => 1024,
            3..=7 => 64,
            8..=13 => 16,
            _ => 4,
        };
        self.below(most.min(max) + 1)
    }

    fn pick<'a, T>(&mut self, from: &'a [T]) -> Option<&'a T> {
        from.get(self.below(from.len()))
    }
}

const NUMBERS: &[u64] = &[
    0,
    1,
    2,
    3,
    4,
    7,
    8,
    16,
    64,
    100,
    127,
    128,
    255,
    256,
    1000,
    4095,
    4096,
    0x7fff,
    0x8000,
    0xffff,
    0x1_0000,
    0x7fff_ffff,
    0x8000_0000,
    0xffff_fffe,
    0xffff_ffff,
    0x1_0000_0000,
    0x7fff_ffff_ffff_ffff,
    0x8000_0000_0000_0000,
    u64::MAX - 1,
    u64::MAX,
];

const TEXT: &[&str] = &[
    "-1",
    "18446744073709551616",
    "99999999999999999999999999999999",
    "-9223372036854775809",
    "0x",
    "0xffffffffffffffff",
    "1e308",
    "1.7976931348623157e+309",
    "0.0000000000000000000000001",
    ".",
    "..",
    "/",
    "//",
    "../..",
    "%",
    "%%",
    "%n",
    "*",
    "?",
    "[",
    "[]",
    "{",
    "}",
    "\"",
    "'",
    "\\",
    "\\\n",
    "\\x",
    "\\u",
    "$",
    "${",
    "=",
    ":",
    ",",
    ";",
    "#",
    "@",
    "~",
    "!",
    "-",
    "+",
    "|",
    "&",
    "\n",
    "\r\n",
    "\t",
    " ",
    "\0",
    "\u{feff}",
    "\u{e4}",
    "\u{20ac}",
    "\u{1f427}",
    "infinity",
    "yes",
    "no",
    "true",
    "null",
];

pub struct Mutator {
    words: Vec<Vec<u8>>,
    max_len: usize,
}

const fn in_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') || b >= 0x80
}

fn is_text(data: &[u8]) -> bool {
    let odd = data
        .iter()
        .filter(|b| b.is_ascii_control() && !b.is_ascii_whitespace())
        .count();
    odd * 20 <= data.len()
}

/// The start of a line, somewhere, and of the one after it.
fn line(data: &[u8], random: &mut Random) -> (usize, usize) {
    let at = random.below(data.len());
    let start = data[..at]
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |i| i + 1);
    let end = data[at..]
        .iter()
        .position(|b| *b == b'\n')
        .map_or(data.len(), |i| at + i + 1);
    (start, end)
}

fn some_range(data: &[u8], random: &mut Random) -> (usize, usize) {
    let start = random.below(data.len());
    let len = random.length(data.len() - start);
    (start, start + len)
}

impl Mutator {
    pub fn new(seeds: &[Vec<u8>], words: Vec<Vec<u8>>, max_len: usize) -> Self {
        let mut found: BTreeSet<Vec<u8>> = words.into_iter().collect();
        for seed in seeds.iter().filter(|s| is_text(s)) {
            for word in seed.split(|b| !in_word(*b)) {
                if (2..=64).contains(&word.len()) && found.len() < 20_000 {
                    found.insert(word.to_vec());
                }
            }
        }
        Self {
            words: found.into_iter().collect(),
            max_len,
        }
    }

    /// The seeds, what was found from them, and of that the latest, a third each.
    pub fn mutate(&mut self, inputs: &[Vec<u8>], n_seeds: usize, random: &mut Random) -> Vec<u8> {
        const LATEST: usize = 64;
        let from = match random.below(3) {
            0 if n_seeds > 0 => &inputs[..n_seeds],
            1 => &inputs[inputs.len().saturating_sub(LATEST)..],
            _ => inputs,
        };
        // The shorter of two: small input is quick, and as good.
        let (a, b) = (random.pick(from), random.pick(from));
        let mut data = a
            .into_iter()
            .chain(b)
            .min_by_key(|d| d.len())
            .cloned()
            .unwrap_or_default();
        let most = [1, 2, 4, 16][random.below(4)];
        for _ in 0..=random.below(most) {
            if is_text(&data) && random.below(3) != 0 {
                self.change_text(&mut data, inputs, random);
            } else {
                self.change_bytes(&mut data, inputs, random);
            }
        }
        data.truncate(self.max_len);
        data
    }

    fn change_bytes(&self, data: &mut Vec<u8>, inputs: &[Vec<u8>], random: &mut Random) {
        let at = random.below(data.len() + 1);
        match random.below(10) {
            0 => {
                if let Some(b) = data.get_mut(at) {
                    *b ^= 1 << random.below(8);
                }
            }
            1 => {
                if let Some(b) = data.get_mut(at) {
                    *b = random.next() as u8;
                }
            }
            2 | 3 => {
                // A number of the file's, or close to one, in both orders of bytes.
                let width = [1, 2, 4, 8][random.below(4)];
                let Some(bytes) = data.get_mut(at..at + width) else {
                    return;
                };
                let mut old = [0; 8];
                old[..width].copy_from_slice(bytes);
                let small = random.below(17) as u64;
                let new = match random.below(4) {
                    0 => u64::from_le_bytes(old).wrapping_add(small).wrapping_sub(8),
                    1 => (inputs.first().map_or(0, Vec::len) as u64)
                        .wrapping_add(small)
                        .wrapping_sub(8),
                    _ => random.pick(NUMBERS).copied().unwrap_or(0),
                };
                if random.below(2) == 0 {
                    bytes.copy_from_slice(&new.to_le_bytes()[..width]);
                } else {
                    bytes.copy_from_slice(&new.to_be_bytes()[8 - width..]);
                }
            }
            4 => {
                let (start, end) = some_range(data, random);
                data.drain(start..end);
            }
            5 => {
                let (start, end) = some_range(data, random);
                let part = data[start..end].to_vec();
                data.splice(at..at, part);
            }
            6 => {
                let b = [0, 0xff, b' ', b'a', random.next() as u8][random.below(5)];
                let len = random.length(self.max_len / 4);
                data.splice(at..at, std::iter::repeat_n(b, len));
            }
            7 => data.truncate(at),
            8 => {
                let Some(other) = random.pick(inputs) else {
                    return;
                };
                let (start, end) = some_range(other, random);
                let part = &other[start..end];
                let replace = [0, part.len()][random.below(2)].min(data.len() - at);
                data.splice(at..at + replace, part.iter().copied());
            }
            _ => {
                let part: Vec<u8> = (0..random.length(64))
                    .map(|_| random.next() as u8)
                    .collect();
                data.splice(at..at, part);
            }
        }
    }

    fn change_text(&self, data: &mut Vec<u8>, inputs: &[Vec<u8>], random: &mut Random) {
        let at = random.below(data.len() + 1);
        // The word there, or nothing between two of them.
        let start = data[..at]
            .iter()
            .rposition(|b| !in_word(*b))
            .map_or(0, |i| i + 1);
        let end = data[at..]
            .iter()
            .position(|b| !in_word(*b))
            .map_or(data.len(), |i| at + i);
        match random.below(9) {
            0 | 1 => {
                let Some(word) = random.pick(&self.words) else {
                    return;
                };
                data.splice(start..end, word.iter().copied());
            }
            2 => {
                let word = random.pick(TEXT).copied().unwrap_or_default();
                let range = if random.below(2) == 0 {
                    at..at
                } else {
                    start..end
                };
                data.splice(range, word.bytes());
            }
            3 => {
                let number = random.pick(NUMBERS).copied().unwrap_or(0);
                let digits = data[at..]
                    .iter()
                    .position(u8::is_ascii_digit)
                    .map_or(at, |i| at + i);
                let len = data[digits..]
                    .iter()
                    .take_while(|b| b.is_ascii_digit())
                    .count();
                data.splice(digits..digits + len, number.to_string().bytes());
            }
            4 => {
                let (start, end) = line(data, random);
                data.drain(start..end);
            }
            5 => {
                let (start, end) = line(data, random);
                let part = data[start..end].to_vec();
                let (to, _) = line(data, random);
                data.splice(to..to, part);
            }
            6 => {
                let Some(other) = random.pick(inputs) else {
                    return;
                };
                let (start, end) = line(other, random);
                let (to, _) = line(data, random);
                data.splice(to..to, other[start..end].iter().copied());
            }
            7 => {
                // Deep nesting and long lists.
                let len = 1 + random.below(8).min(data.len() - at);
                let part = data[at..(at + len).min(data.len())].to_vec();
                let times = random.length(self.max_len / 4) / part.len().max(1);
                data.splice(at..at, part.repeat(times));
            }
            _ => {
                if let Some(b) = random.pick(b" \t\n=\"'\\:;,.-+/%*[]{}()<>|&#@!~0a") {
                    data.insert(at, *b);
                }
            }
        }
    }
}
