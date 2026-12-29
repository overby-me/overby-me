//! Tables of finite state entropy and how to write them, from `fse_compress.c` and `bitstream.h` of libzstd 1.6.0
//! (Copyright (c) Meta Platforms, Inc. and affiliates, BSD-3-Clause, see `LICENSE` in this directory).

const MIN_TABLE_LOG: u32 = 5;
const MAX_TABLE_LOG: u32 = 12;
/// Of the sequences, the largest that is used.
const TABLE_SIZE: usize = 1 << 9;
pub const SYMBOLS: usize = 53;

/// The first bit is the lowest one of the first byte.
pub struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    bits: u64,
    count: u32,
}

impl<'a> BitWriter<'a> {
    pub fn new(out: &'a mut Vec<u8>) -> Self {
        Self {
            out,
            bits: 0,
            count: 0,
        }
    }

    /// `value` may have no bits beyond the lowest `n`. There is room for 56 between two calls of `flush`.
    #[inline(always)]
    pub fn add(&mut self, value: u64, n: u32) {
        self.bits |= value << self.count;
        self.count += n;
    }

    #[inline(always)]
    pub fn add_low(&mut self, value: u32, n: u32) {
        self.add(u64::from(value) & ((1 << n) - 1), n);
    }

    #[inline(always)]
    pub fn flush(&mut self) {
        let end = self.out.len() + self.count as usize / 8;
        self.out.extend_from_slice(&self.bits.to_le_bytes());
        self.out.truncate(end);
        self.bits >>= self.count & !7;
        self.count &= 7;
    }

    /// Marks the end with a bit.
    pub fn finish(mut self) {
        self.add(1, 1);
        self.flush();
        if self.count > 0 {
            self.out.push(self.bits as u8);
        }
    }
}

#[derive(Clone, Copy)]
struct Transform {
    /// Added to the state it has the number of bits to write in its upper half.
    bits: u32,
    /// Where the next states of the symbol are.
    start: i32,
}

pub struct Table {
    log: u32,
    states: [u16; TABLE_SIZE],
    symbols: [Transform; SYMBOLS],
}

impl Table {
    /// For a single symbol, which takes no bits.
    pub const fn single() -> Self {
        Self {
            log: 0,
            states: [0; TABLE_SIZE],
            symbols: [Transform { bits: 0, start: 0 }; SYMBOLS],
        }
    }

    /// `norm` has how many of the 2^`log` states each symbol gets. -1 is one state for those that are rare.
    pub const fn new(norm: &[i16], log: u32) -> Self {
        let size = 1 << log;
        let mask = size - 1;
        let mut table = Self::single();
        table.log = log;

        // Where the states of each symbol begin, and which symbol each state is for
        let mut starts = [0u16; SYMBOLS + 1];
        let mut spread = [0u8; TABLE_SIZE];
        let mut high = size;
        let mut s = 0;
        while s < norm.len() {
            starts[s + 1] = starts[s] + norm[s].unsigned_abs();
            if norm[s] == -1 {
                high -= 1;
                spread[high] = s as u8;
            }
            s += 1;
        }
        let step = (size >> 1) + (size >> 3) + 3;
        let mut at = 0;
        s = 0;
        while s < norm.len() {
            let mut n = 0;
            while n < norm[s] {
                spread[at] = s as u8;
                at = (at + step) & mask;
                while at >= high {
                    at = (at + step) & mask;
                }
                n += 1;
            }
            s += 1;
        }

        let mut state = 0;
        while state < size {
            let s = spread[state] as usize;
            table.states[starts[s] as usize] = (size + state) as u16;
            starts[s] += 1;
            state += 1;
        }

        let mut total = 0;
        s = 0;
        while s < norm.len() {
            let n = norm[s].unsigned_abs() as u32;
            let max_bits = if n <= 1 { log } else { log - (n - 1).ilog2() };
            table.symbols[s] = if n == 0 {
                Transform { bits: 0, start: 0 }
            } else {
                Transform {
                    bits: (max_bits << 16) - (n << max_bits),
                    start: total - n as i32,
                }
            };
            total += n as i32;
            s += 1;
        }
        table
    }

    /// The state before `symbol`, which is the last one: they are written backwards.
    pub fn start(&self, symbol: u8) -> State<'_> {
        let t = self.symbols[usize::from(symbol)];
        let bits = (t.bits + (1 << 15)) >> 16;
        let value = (bits << 16) - t.bits;
        State {
            table: self,
            value: self.next(value >> bits, t),
        }
    }

    #[inline(always)]
    fn next(&self, high: u32, t: Transform) -> u32 {
        u32::from(self.states[(high as i32 + t.start) as usize & (TABLE_SIZE - 1)])
    }
}

pub struct State<'a> {
    table: &'a Table,
    value: u32,
}

impl State<'_> {
    #[inline(always)]
    pub fn encode(&mut self, w: &mut BitWriter<'_>, symbol: u8) {
        let t = self.table.symbols[usize::from(symbol)];
        let bits = (self.value + t.bits) >> 16;
        w.add_low(self.value, bits);
        self.value = self.table.next(self.value >> bits, t);
    }

    /// Writes the state, which is what the decoder begins with.
    pub fn finish(self, w: &mut BitWriter<'_>) {
        w.add_low(self.value, self.table.log);
        w.flush();
    }
}

/// How many bits a table for `total` symbols should have, the largest of which is `max_symbol`.
pub fn optimal_table_log(max_log: u32, total: usize, max_symbol: usize, minus: u32) -> u32 {
    let min_bits = (total.ilog2() + 1).min(max_symbol.max(1).ilog2() + 2);
    max_log
        // Below zero there is no limit, as in libzstd.
        .min((total - 1).ilog2().wrapping_sub(minus))
        .max(min_bits)
        .clamp(MIN_TABLE_LOG, MAX_TABLE_LOG)
}

/// Turns the numbers of each symbol into those of its states. `None` if they do not fit, which means that it is not worth
/// it. There have to be two different symbols.
pub fn normalize(log: u32, count: &[u32], total: usize, use_low: bool) -> Option<Vec<i16>> {
    const REST_TO_BEAT: [u64; 8] = [
        0, 473_195, 504_333, 520_860, 550_000, 700_000, 750_000, 830_000,
    ];
    let low = if use_low { -1 } else { 1 };
    let scale = 62 - log;
    let step = (1u64 << 62) / total as u64;
    let threshold = (total >> log) as u32;
    let mut left = 1i32 << log;
    let mut largest = 0;
    let mut largest_p = 0;
    let mut norm = Vec::with_capacity(count.len());
    for (s, n) in count.iter().copied().enumerate() {
        norm.push(if n == 0 {
            0
        } else if n <= threshold {
            left -= 1;
            low
        } else {
            let exact = u64::from(n) * step;
            let mut p = (exact >> scale) as i16;
            if let Some(rest) = REST_TO_BEAT.get(p as usize)
                && exact - ((p as u64) << scale) > (rest << (scale - 20))
            {
                p += 1;
            }
            if p > largest_p {
                (largest, largest_p) = (s, p);
            }
            left -= i32::from(p);
            p
        });
    }
    if -left >= i32::from(norm[largest] >> 1) {
        return normalize_again(log, count, total, low);
    }
    norm[largest] += left as i16;
    Some(norm)
}

/// For when the most frequent symbol cannot make up for the rounding of all others.
fn normalize_again(log: u32, count: &[u32], total: usize, low: i16) -> Option<Vec<i16>> {
    const LATER: i16 = -2;
    let mut total = total as u64;
    let threshold = (total >> log) as u32;
    let mut low_one = ((total * 3) >> (log + 1)) as u32;
    let mut distributed = 0;
    let mut norm: Vec<i16> = count
        .iter()
        .map(|n| {
            if *n == 0 {
                return 0;
            }
            if *n > low_one && *n > threshold {
                return LATER;
            }
            distributed += 1;
            total -= u64::from(*n);
            if *n <= threshold { low } else { 1 }
        })
        .collect();
    let mut left = (1u64 << log) - distributed;
    if left == 0 {
        return Some(norm);
    }
    if total / left > u64::from(low_one) {
        low_one = (total * 3 / (left * 2)) as u32;
        for (p, n) in norm.iter_mut().zip(count) {
            if *p == LATER && *n <= low_one {
                *p = 1;
                distributed += 1;
                total -= u64::from(*n);
            }
        }
        left = (1 << log) - distributed;
    }
    if distributed == count.len() as u64 {
        let max = count.iter().max()?;
        let most = count.iter().position(|n| n == max)?;
        norm[most] += left as i16;
        return Some(norm);
    }
    if total == 0 {
        while left > 0 {
            for p in norm.iter_mut().filter(|p| **p > 0).take(left as usize) {
                *p += 1;
                left -= 1;
            }
        }
        return Some(norm);
    }
    let step_log = 62 - log;
    let mid = (1u64 << (step_log - 1)) - 1;
    let step = ((left << step_log) + mid) / total;
    let mut sum = mid;
    for (p, n) in norm.iter_mut().zip(count) {
        if *p == LATER {
            let end = sum + u64::from(*n) * step;
            let weight = (end >> step_log) - (sum >> step_log);
            if weight < 1 {
                return None;
            }
            *p = weight as i16;
            sum = end;
        }
    }
    Some(norm)
}

/// Writes the description of a table.
pub fn write_norm(out: &mut Vec<u8>, norm: &[i16], log: u32) -> Option<()> {
    let mut bits = u64::from(log - MIN_TABLE_LOG);
    let mut count = 4;
    let mut remaining = (1i32 << log) + 1;
    let mut threshold = 1i32 << log;
    let mut width = log + 1;
    let mut s = 0;
    let mut after_zero = false;
    while s < norm.len() && remaining > 1 {
        if after_zero {
            let zeros = norm[s..].iter().take_while(|n| **n == 0).count();
            s += zeros;
            if s == norm.len() {
                break;
            }
            for _ in 0..zeros / 3 {
                bits |= 3 << count;
                count += 2;
                flush_16(out, &mut bits, &mut count);
            }
            bits |= (zeros as u64 % 3) << count;
            count += 2;
        }
        let n = i32::from(norm[s]);
        s += 1;
        let max = 2 * threshold - 1 - remaining;
        remaining -= n.abs();
        let mut value = n + 1;
        if value >= threshold {
            value += max;
        }
        bits |= (value as u64) << count;
        count += width - u32::from(value < max);
        after_zero = n == 0;
        if remaining < 1 {
            return None;
        }
        while remaining < threshold {
            width -= 1;
            threshold >>= 1;
        }
        flush_16(out, &mut bits, &mut count);
    }
    if remaining != 1 {
        return None;
    }
    out.extend_from_slice(&bits.to_le_bytes()[..count.div_ceil(8) as usize]);
    Some(())
}

fn flush_16(out: &mut Vec<u8>, bits: &mut u64, count: &mut u32) {
    if *count > 16 {
        out.extend_from_slice(&(*bits as u16).to_le_bytes());
        *bits >>= 16;
        *count -= 16;
    }
}

/// Of the weights of a Huffman table. There are two states that take turns.
pub fn compress_weights(out: &mut Vec<u8>, table: &Table, weights: &[u8]) {
    let mut w = BitWriter::new(out);
    let mut symbols = weights.iter().rev().copied();
    let (Some(last), Some(next)) = (symbols.next(), symbols.next()) else {
        return;
    };
    let mut states = [table.start(last), table.start(next)];
    for (i, s) in symbols.enumerate() {
        states[i % 2].encode(&mut w, s);
        w.flush();
    }
    // The first one the decoder needs is written last.
    let [a, b] = states;
    let (first, second) = if weights.len() % 2 == 0 {
        (a, b)
    } else {
        (b, a)
    };
    first.finish(&mut w);
    second.finish(&mut w);
    w.finish();
}
