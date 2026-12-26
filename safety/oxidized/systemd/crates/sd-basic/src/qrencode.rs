//! QR codes as `QRcode_encodeString(string, 0, QR_ECLEVEL_L, QR_MODE_8, 1)` of libqrencode makes them: bytes, with
//! the lowest level of error correction, in the smallest version that has room. See ISO/IEC 18004.

/// A square of modules, row by row, `true` for dark ones
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QrCode {
    pub width: usize,
    pub data: Vec<bool>,
}

/// Of each version, for error correction level L
const ECC_PER_BLOCK: [usize; 40] = [
    7, 10, 15, 20, 26, 18, 20, 24, 30, 18, 20, 24, 26, 30, 22, 24, 28, 30, 28, 28, 28, 28, 30, 30,
    26, 28, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30,
];
const BLOCKS: [usize; 40] = [
    1, 1, 1, 1, 1, 2, 2, 2, 2, 4, 4, 4, 4, 4, 6, 6, 6, 6, 7, 8, 8, 9, 9, 10, 12, 12, 12, 13, 14,
    15, 16, 17, 18, 19, 19, 20, 21, 22, 24, 25,
];
const FORMAT_LEVEL_L: u32 = 1;

/// How many bytes there are in a version, data and error correction together
fn raw_codewords(version: usize) -> usize {
    let mut modules = (16 * version + 128) * version + 64;
    if version >= 2 {
        let n = version / 7 + 2;
        modules -= (25 * n - 10) * n - 55;
        if version >= 7 {
            modules -= 36;
        }
    }
    modules / 8
}

fn data_codewords(version: usize) -> usize {
    raw_codewords(version) - ECC_PER_BLOCK[version - 1] * BLOCKS[version - 1]
}

/// The mode, the length, the bytes, a terminator, and padding
fn encode_data(s: &[u8], version: usize) -> Option<Vec<u8>> {
    let capacity = data_codewords(version);
    let length_bits = if version < 10 { 8 } else { 16 };
    if (4 + length_bits + 8 * s.len()).div_ceil(8) > capacity {
        return None;
    }
    // Mode 4 is what moves everything by half a byte.
    let mut nibbles = vec![4u8];
    if length_bits == 16 {
        nibbles.extend([(s.len() >> 12) as u8 & 15, (s.len() >> 8) as u8 & 15]);
    }
    nibbles.extend([(s.len() >> 4) as u8 & 15, s.len() as u8 & 15]);
    nibbles.extend(s.iter().flat_map(|c| [c >> 4, c & 15]));
    nibbles.push(0);
    let mut data: Vec<u8> = nibbles
        .chunks(2)
        .map(|n| n[0] << 4 | n.get(1).copied().unwrap_or(0))
        .collect();
    data.truncate(capacity);
    for pad in [0xec, 0x11].into_iter().cycle().take(capacity - data.len()) {
        data.push(pad);
    }
    Some(data)
}

/// In GF(2^8) modulo x^8 + x^4 + x^3 + x^2 + 1
fn multiply(x: u8, y: u8) -> u8 {
    (0..8).rev().fold(0u8, |z, i| {
        (z << 1) ^ ((z >> 7) * 0x1d) ^ ((y >> i & 1) * x)
    })
}

fn generator(degree: usize) -> Vec<u8> {
    let mut result = vec![0; degree];
    result[degree - 1] = 1;
    let mut root = 1;
    for _ in 0..degree {
        for i in 0..degree {
            result[i] = multiply(result[i], root) ^ result.get(i + 1).copied().unwrap_or(0);
        }
        root = multiply(root, 2);
    }
    result
}

fn remainder(data: &[u8], divisor: &[u8]) -> Vec<u8> {
    let mut result = vec![0; divisor.len()];
    for b in data {
        let factor = b ^ result.remove(0);
        result.push(0);
        result
            .iter_mut()
            .zip(divisor)
            .for_each(|(r, d)| *r ^= multiply(*d, factor));
    }
    result
}

/// Splits the data into blocks, adds the error correction to each, and interleaves them.
fn add_ecc(data: &[u8], version: usize) -> Vec<u8> {
    let (n, ecc) = (BLOCKS[version - 1], ECC_PER_BLOCK[version - 1]);
    let short = data.len() / n;
    let n_short = n - data.len() % n;
    let divisor = generator(ecc);

    let mut rest = data;
    let blocks: Vec<(&[u8], Vec<u8>)> = (0..n)
        .map(|i| {
            let (block, r) = rest.split_at(short + usize::from(i >= n_short));
            rest = r;
            (block, remainder(block, &divisor))
        })
        .collect();
    let mut result = Vec::with_capacity(raw_codewords(version));
    for i in 0..=short {
        result.extend(blocks.iter().filter_map(|(d, _)| d.get(i)));
    }
    for i in 0..ecc {
        result.extend(blocks.iter().map(|(_, e)| e[i]));
    }
    result
}

struct Matrix {
    width: usize,
    dark: Vec<bool>,
    /// Whether a module has a fixed purpose, rather than data
    function: Vec<bool>,
}

impl Matrix {
    fn set(&mut self, x: usize, y: usize, dark: bool) {
        self.dark[y * self.width + x] = dark;
        self.function[y * self.width + x] = true;
    }

    fn finder(&mut self, cx: isize, cy: isize) {
        let w = self.width as isize;
        for dy in -4..=4isize {
            for dx in -4..=4isize {
                let (x, y) = (cx + dx, cy + dy);
                if (0..w).contains(&x) && (0..w).contains(&y) {
                    self.set(
                        x as usize,
                        y as usize,
                        !matches!(dx.abs().max(dy.abs()), 2 | 4),
                    );
                }
            }
        }
    }

    fn function_patterns(&mut self, version: usize) {
        let w = self.width;
        for i in 0..w {
            self.set(6, i, i % 2 == 0);
            self.set(i, 6, i % 2 == 0);
        }
        self.finder(3, 3);
        self.finder(w as isize - 4, 3);
        self.finder(3, w as isize - 4);

        let align = alignment_positions(version);
        let last = align.len().saturating_sub(1);
        for (i, cx) in align.iter().enumerate() {
            for (j, cy) in align.iter().enumerate() {
                if matches!((i, j), (0, 0)) || (i, j) == (0, last) || (i, j) == (last, 0) {
                    continue;
                }
                for dy in 0..5usize {
                    for dx in 0..5usize {
                        self.set(
                            cx + dx - 2,
                            cy + dy - 2,
                            dx.abs_diff(2).max(dy.abs_diff(2)) != 1,
                        );
                    }
                }
            }
        }

        self.format_bits(0);
        if version >= 7 {
            let v = version as u32;
            let bits = v << 12 | (0..12).fold(v, |r, _| (r << 1) ^ ((r >> 11) * 0x1f25));
            for i in 0..18 {
                let (dark, a, b) = (bits >> i & 1 != 0, w - 11 + i % 3, i / 3);
                self.set(a, b, dark);
                self.set(b, a, dark);
            }
        }
    }

    fn format_bits(&mut self, mask: u32) {
        let data = FORMAT_LEVEL_L << 3 | mask;
        let bits = (data << 10 | (0..10).fold(data, |r, _| (r << 1) ^ ((r >> 9) * 0x537))) ^ 0x5412;
        let bit = |i: usize| bits >> i & 1 != 0;
        let w = self.width;

        for i in 0..6 {
            self.set(8, i, bit(i));
        }
        self.set(8, 7, bit(6));
        self.set(8, 8, bit(7));
        self.set(7, 8, bit(8));
        for i in 9..15 {
            self.set(14 - i, 8, bit(i));
        }
        for i in 0..8 {
            self.set(w - 1 - i, 8, bit(i));
        }
        for i in 8..15 {
            self.set(8, w + i - 15, bit(i));
        }
        self.set(8, w - 8, true);
    }

    /// In zigzag columns of two, from the lower right corner
    fn data(&mut self, codewords: &[u8]) {
        let w = self.width;
        let mut bits = codewords
            .iter()
            .flat_map(|c| (0..8).rev().map(move |i| c >> i & 1 != 0));
        let mut right = w as isize - 1;
        while right >= 1 {
            if right == 6 {
                right = 5;
            }
            let upward = (right + 1) & 2 == 0;
            for vertical in 0..w {
                let y = if upward { w - 1 - vertical } else { vertical };
                for x in [right as usize, right as usize - 1] {
                    if !self.function[y * w + x]
                        && let Some(b) = bits.next()
                    {
                        self.dark[y * w + x] = b;
                    }
                }
            }
            right -= 2;
        }
    }

    fn apply_mask(&mut self, mask: u32) {
        let w = self.width;
        for y in 0..w {
            for x in 0..w {
                let invert = match mask {
                    0 => (x + y) % 2,
                    1 => y % 2,
                    2 => x % 3,
                    3 => (x + y) % 3,
                    4 => (x / 3 + y / 2) % 2,
                    5 => x * y % 2 + x * y % 3,
                    6 => (x * y % 2 + x * y % 3) % 2,
                    _ => ((x + y) % 2 + x * y % 3) % 2,
                } == 0;
                self.dark[y * w + x] ^= invert && !self.function[y * w + x];
            }
        }
    }

    /// How hard it is to read: long runs, blocks of one color, what looks like a finder, and too much of one color
    fn penalty(&self) -> usize {
        let w = self.width;
        let at = |x: usize, y: usize| self.dark[y * w + x];
        let mut result = 0;
        for i in 0..w {
            for line in [
                (0..w).map(|j| at(j, i)).collect::<Vec<_>>(),
                (0..w).map(|j| at(i, j)).collect(),
            ] {
                for run in line
                    .chunk_by(|a, b| a == b)
                    .map(<[bool]>::len)
                    .filter(|n| *n >= 5)
                {
                    result += run - 2;
                }
                const FINDER: [bool; 7] = [true, false, true, true, true, false, true];
                let light = |r: std::ops::Range<isize>| {
                    r.into_iter().all(|k| {
                        usize::try_from(k)
                            .ok()
                            .and_then(|k| line.get(k))
                            .is_none_or(|d| !d)
                    })
                };
                for (k, _) in line.windows(7).enumerate().filter(|(_, l)| *l == FINDER) {
                    let k = k as isize;
                    result +=
                        40 * (usize::from(light(k - 4..k)) | usize::from(light(k + 7..k + 11)));
                }
            }
        }
        for y in 1..w {
            for x in 1..w {
                if at(x, y) == at(x - 1, y)
                    && at(x, y) == at(x, y - 1)
                    && at(x, y) == at(x - 1, y - 1)
                {
                    result += 3;
                }
            }
        }
        let dark = self.dark.iter().filter(|d| **d).count();
        result + (dark * 100 / (w * w)).abs_diff(50) / 5 * 10
    }
}

fn alignment_positions(version: usize) -> Vec<usize> {
    if version == 1 {
        return Vec::new();
    }
    let n = version / 7 + 2;
    let step = if version == 32 {
        26
    } else {
        (version * 4 + n * 2 + 1) / (n * 2 - 2) * 2
    };
    let end = version * 4 + 10;
    let mut positions: Vec<usize> = (0..n - 1).rev().map(|i| end - i * step).collect();
    positions.insert(0, 6);
    positions
}

/// `None` if there is no version with that much room.
pub fn qrcode_encode_bytes(s: &[u8]) -> Option<QrCode> {
    let (version, data) = (1..=40).find_map(|v| Some((v, encode_data(s, v)?)))?;
    let width = version * 4 + 17;
    let mut m = Matrix {
        width,
        dark: vec![false; width * width],
        function: vec![false; width * width],
    };
    m.function_patterns(version);
    m.data(&add_ecc(&data, version));

    // Applying a mask twice removes it.
    let mut penalty = |mask| {
        m.format_bits(mask);
        m.apply_mask(mask);
        let p = m.penalty();
        m.apply_mask(mask);
        p
    };
    let mask = (0..8).min_by_key(|mask| penalty(*mask))?;
    m.format_bits(mask);
    m.apply_mask(mask);
    Some(QrCode {
        width,
        data: m.dark,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_have_room() {
        assert_eq!(
            (data_codewords(1), data_codewords(10), data_codewords(40)),
            (19, 274, 2956)
        );
        assert_eq!(qrcode_encode_bytes(&[b'x'; 17]).unwrap().width, 21);
        assert_eq!(qrcode_encode_bytes(&[b'x'; 18]).unwrap().width, 25);
        assert_eq!(qrcode_encode_bytes(&[b'x'; 2953]).unwrap().width, 177);
        assert!(qrcode_encode_bytes(&[b'x'; 2954]).is_none());
        assert_eq!(alignment_positions(7), [6, 22, 38]);
        assert_eq!(alignment_positions(32), [6, 34, 60, 86, 112, 138]);
    }

    /// The example of the standard for the error correction
    #[test]
    fn remainder_of_the_standard() {
        let data = [
            0x10, 0x20, 0x0c, 0x56, 0x61, 0x80, 0xec, 0x11, 0xec, 0x11, 0xec, 0x11, 0xec, 0x11,
            0xec, 0x11,
        ];
        assert_eq!(
            remainder(&data, &generator(10)),
            [0xa5, 0x24, 0xd4, 0xc1, 0xed, 0x36, 0xc7, 0x87, 0x2c, 0x55]
        );
    }
}
