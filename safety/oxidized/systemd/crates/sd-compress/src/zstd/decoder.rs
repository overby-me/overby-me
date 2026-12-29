//! Decodes the blocks of a frame, after RFC 8878. How the streams are read, four of literals at a time and a sequence with one or two
//! looks at the input, is that of libzstd's `huf_decompress.c`, `zstd_decompress_block.c` and `bitstream.h` (Copyright (c) Meta
//! Platforms, Inc. and affiliates, BSD-3-Clause, see `LICENSE` in this directory).

use std::ops::Range;

use crate::window::{Block, SLACK, Window};

/// The longest code of a literal
const HUFFMAN_LOG: u32 = 11;
/// The largest table of the three for sequences
const STATES: usize = 1 << 9;

#[inline(always)]
fn read_64(data: &[u8], at: usize) -> Option<u64> {
    let bytes = data.get(at..)?.first_chunk()?;
    Some(u64::from_le_bytes(*bytes))
}

/// Reads bits from the end of `data` to its beginning.
#[derive(Clone, Copy)]
struct Bits<'a> {
    data: &'a [u8],
    /// The eight bytes from `at` on
    container: u64,
    at: usize,
    /// How many of the upper bits of `container` are used up. More than 64 if there was not enough data.
    consumed: u32,
}

impl<'a> Bits<'a> {
    /// The last byte has a mark where the data ends.
    fn new(data: &'a [u8]) -> Option<Self> {
        let mark = data.last()?.leading_zeros() + 1;
        if mark > 8 {
            return None;
        }
        let missing = 8usize.saturating_sub(data.len());
        let at = data.len().saturating_sub(8);
        let container = data[at..]
            .iter()
            .rev()
            .fold(0, |c, b| c << 8 | u64::from(*b));
        Some(Self {
            data,
            container,
            at,
            consumed: mark + 8 * missing as u32,
        })
    }

    /// The next `n` bits, of which there may be at least 56 after `refill()`.
    #[inline(always)]
    fn peek(&self, n: u32) -> u64 {
        self.container.wrapping_shl(self.consumed) >> 1 >> (63 - (n & 63))
    }

    #[inline(always)]
    fn take(&mut self, n: u32) -> u64 {
        let bits = self.peek(n);
        self.consumed += n;
        bits
    }

    /// To be called before more than 56 bits have been taken.
    #[inline(always)]
    fn refill(&mut self) {
        if self.at < 8 {
            *self = self.refill_at_the_end();
        } else if let Some(container) = read_64(self.data, self.at - self.consumed as usize / 8) {
            self.at -= self.consumed as usize / 8;
            self.consumed &= 7;
            self.container = container;
        }
    }

    /// Not with a reference, which would keep the fields out of registers.
    #[inline(never)]
    fn refill_at_the_end(mut self) -> Self {
        let n = (self.consumed as usize / 8).min(self.at);
        if n > 0
            && self.consumed <= 64
            && let Some(container) = read_64(self.data, self.at - n)
        {
            self.at -= n;
            self.consumed -= 8 * n as u32;
            self.container = container;
        }
        self
    }

    /// More was taken than there was.
    fn is_overrun(&self) -> bool {
        self.consumed > 64
    }

    /// Exactly everything was taken.
    fn is_finished(&self) -> bool {
        self.at == 0 && self.consumed == 64
    }
}

/// Reads the distribution of symbols that a table is made of. Returns the number of states as a power of two, and how many bytes were
/// read. -1 stands for a symbol with a probability of less than one.
fn read_distribution(data: &[u8], norm: &mut [i16], max_log: u32) -> Option<(u32, usize, usize)> {
    let bits = |at: usize, n: u32| {
        let mut word = [0; 8];
        let rest = data.get(at / 8..)?;
        let k = rest.len().min(8);
        word[..k].copy_from_slice(&rest[..k]);
        Some((u64::from_le_bytes(word) >> (at % 8)) as u32 & ((1 << n) - 1))
    };
    let log = bits(0, 4)? + 5;
    if log > max_log {
        return None;
    }
    let mut at = 4;
    let mut remaining = (1i32 << log) + 1;
    let mut threshold = 1i32 << log;
    let mut n_bits = log + 1;
    let mut symbol = 0;
    let mut previous_is_zero = false;
    while remaining > 1 {
        if previous_is_zero {
            loop {
                let n = bits(at, 2)?;
                at += 2;
                symbol += n as usize;
                if n < 3 {
                    break;
                }
            }
        }
        // The values that need one bit less are the smaller ones.
        let max = 2 * threshold - 1 - remaining;
        let low = bits(at, n_bits - 1)? as i32;
        let count = if low < max {
            at += n_bits as usize - 1;
            low
        } else {
            let value = bits(at, n_bits)? as i32;
            at += n_bits as usize;
            if value >= threshold {
                value - max
            } else {
                value
            }
        };
        let count = count - 1;
        remaining -= count.abs();
        *norm.get_mut(symbol)? = count as i16;
        symbol += 1;
        previous_is_zero = count == 0;
        if remaining < 1 {
            return None;
        }
        while remaining < threshold {
            n_bits -= 1;
            threshold >>= 1;
        }
    }
    let size = at.div_ceil(8);
    (size <= data.len()).then_some((log, symbol, size))
}

/// Which symbol each state stands for, by a distribution of `1 << log` states.
fn spread(norm: &[i16], log: u32, mut set: impl FnMut(usize, u8)) {
    let size = 1usize << log;
    let mut high = size;
    for (symbol, n) in norm.iter().enumerate() {
        if *n == -1 {
            high -= 1;
            set(high, symbol as u8);
        }
    }
    let step = (size >> 1) + (size >> 3) + 3;
    let mut at = 0;
    for (symbol, n) in norm.iter().enumerate() {
        for _ in 0..*n {
            set(at, symbol as u8);
            at = (at + step) & (size - 1);
            while at >= high {
                at = (at + step) & (size - 1);
            }
        }
    }
}

/// Calls `f` with each state, its symbol, and what the next state is made of: a number of bits, and what has to be added to them.
fn states(norm: &[i16], log: u32, symbols: &[u8], mut f: impl FnMut(usize, u8, u32, u32)) {
    let mut next = [0u32; 256];
    for (next, n) in next.iter_mut().zip(norm) {
        *next = u32::from(n.unsigned_abs());
    }
    for (state, symbol) in symbols[..1 << log].iter().enumerate() {
        let n = &mut next[usize::from(*symbol)];
        let bits = log - n.ilog2();
        f(state, *symbol, bits, (*n << bits) - (1 << log));
        *n += 1;
    }
}

/// The codes of literals. An entry has the symbol in the upper byte, and the length of its code in the lower one, for all numbers that
/// begin with this code.
struct Huffman([u16; 1 << HUFFMAN_LOG]);

impl Huffman {
    /// Returns the size of the description.
    fn read(&mut self, data: &[u8]) -> Option<usize> {
        let mut weights = [0u8; 256];
        let head = usize::from(*data.first()?);
        let (n, size) = if head < 128 {
            let data = data.get(1..1 + head)?;
            (read_weights(data, &mut weights)?, 1 + head)
        } else {
            let n = head - 127;
            let size = 1 + n.div_ceil(2);
            for (weights, b) in weights.chunks_mut(2).zip(data.get(1..size)?) {
                weights.copy_from_slice(&[b >> 4, b & 15]);
            }
            weights[n..].fill(0);
            (n, size)
        };

        // The last weight is not written: it is the one that makes the sum a power of two.
        let mut count = [0u32; HUFFMAN_LOG as usize + 2];
        for w in &weights[..n] {
            *count.get_mut(usize::from(*w))? += 1;
        }
        let sum: u32 = (1..).zip(&count[1..]).map(|(w, n)| n << (w - 1)).sum();
        if sum == 0 {
            return None;
        }
        let log = sum.ilog2() + 1;
        let rest = (1u32 << log) - sum;
        if log > HUFFMAN_LOG || !rest.is_power_of_two() {
            return None;
        }
        let last = rest.ilog2() + 1;
        *weights.get_mut(n)? = last as u8;
        count[last as usize] += 1;
        // Two codes at least have the greatest length.
        if count[1] < 2 || count[1] % 2 != 0 {
            return None;
        }

        // The longest codes come first.
        let mut starts = [0usize; HUFFMAN_LOG as usize + 2];
        for w in 1..=log as usize {
            starts[w + 1] = starts[w] + ((count[w] as usize) << (w - 1) << (HUFFMAN_LOG - log));
        }
        for (symbol, w) in weights[..=n].iter().enumerate() {
            if *w == 0 {
                continue;
            }
            let w = u32::from(*w);
            let n = 1 << (w - 1) << (HUFFMAN_LOG - log);
            let start = &mut starts[w as usize];
            let entry = (symbol as u16) << 8 | (log + 1 - w) as u16;
            self.0.get_mut(*start..*start + n)?.fill(entry);
            *start += n;
        }
        Some(size)
    }

    #[inline(always)]
    fn next(&self, bits: &mut Bits<'_>) -> u8 {
        let entry = self.0[bits.peek(HUFFMAN_LOG) as usize & ((1 << HUFFMAN_LOG) - 1)];
        bits.consumed += u32::from(entry & 0xff);
        (entry >> 8) as u8
    }

    /// Whether the stream has exactly as many literals as there is room for.
    fn decode(&self, mut bits: Bits<'_>, out: &mut [u8]) -> Option<()> {
        let (parts, rest) = out.as_chunks_mut::<5>();
        for part in parts {
            bits.refill();
            for b in part {
                *b = self.next(&mut bits);
            }
        }
        bits.refill();
        for b in rest {
            *b = self.next(&mut bits);
        }
        bits.refill();
        bits.is_finished().then_some(())
    }

    /// Four streams of the same size, except for the last one, that begin with the sizes of the first three.
    fn decode_4(&self, data: &[u8], out: &mut [u8]) -> Option<()> {
        let (sizes, mut rest) = data.split_first_chunk::<6>()?;
        let mut streams = [&[][..]; 4];
        for (stream, size) in streams.iter_mut().zip(sizes.as_chunks::<2>().0) {
            (*stream, rest) = rest.split_at_checked(u16::from_le_bytes(*size).into())?;
        }
        streams[3] = rest;
        let part = out.len().div_ceil(4);
        let (out_0, rest) = out.split_at_mut_checked(part)?;
        let (out_1, rest) = rest.split_at_mut_checked(part)?;
        let (out_2, out_3) = rest.split_at_mut_checked(part)?;
        let [a, b, c, d] = streams;
        let mut bits = [Bits::new(a)?, Bits::new(b)?, Bits::new(c)?, Bits::new(d)?];

        let done = self.decode_4_fast(&mut bits, out_0, out_1, out_2, out_3);
        let [a, b, c, d] = bits;
        self.decode(a, out_0.get_mut(done..)?)?;
        self.decode(b, out_1.get_mut(done..)?)?;
        self.decode(c, out_2.get_mut(done..)?)?;
        self.decode(d, out_3.get_mut(done..)?)
    }

    /// As long as all streams have plenty of input. Returns how much of each output is done.
    fn decode_4_fast(
        &self,
        bits: &mut [Bits<'_>; 4],
        out_0: &mut [u8],
        out_1: &mut [u8],
        out_2: &mut [u8],
        out_3: &mut [u8],
    ) -> usize {
        // What was not consumed yet, with a 1 below it, whose place says how much was.
        let fresh = |b: &Bits<'_>, at: usize, consumed: u32| {
            read_64(b.data, at).map_or(0, |c| (c | 1) << (consumed & 7))
        };
        let mut n = 0;
        let mut at = [0; 4];
        let mut state = [0u64; 4];
        for (i, b) in bits.iter_mut().enumerate() {
            b.refill();
            if b.consumed >= 8 {
                return 0;
            }
            at[i] = b.at;
            state[i] = fresh(b, b.at, b.consumed);
        }
        let parts = out_0
            .as_chunks_mut::<5>()
            .0
            .iter_mut()
            .zip(out_1.as_chunks_mut::<5>().0)
            .zip(
                out_2
                    .as_chunks_mut::<5>()
                    .0
                    .iter_mut()
                    .zip(out_3.as_chunks_mut::<5>().0),
            );
        for ((part_0, part_1), (part_2, part_3)) in parts {
            if at[0].min(at[1]).min(at[2]).min(at[3]) < 8 {
                break;
            }
            for k in 0..5 {
                let mut next = |i: usize| {
                    let entry = self.0[(state[i] >> (64 - HUFFMAN_LOG)) as usize];
                    state[i] = state[i].wrapping_shl(u32::from(entry));
                    (entry >> 8) as u8
                };
                part_0[k] = next(0);
                part_1[k] = next(1);
                part_2[k] = next(2);
                part_3[k] = next(3);
            }
            for i in 0..4 {
                let consumed = state[i].trailing_zeros();
                at[i] -= consumed as usize / 8;
                state[i] = fresh(&bits[i], at[i], consumed);
            }
            n += 5;
        }
        for (i, b) in bits.iter_mut().enumerate() {
            if let Some(container) = read_64(b.data, at[i]) {
                b.at = at[i];
                b.container = container;
                b.consumed = state[i].trailing_zeros();
            }
        }
        n
    }
}

/// The weights of the literals, which are themselves encoded with a table and two states that take turns. Returns their number.
fn read_weights(data: &[u8], weights: &mut [u8; 256]) -> Option<usize> {
    const LOG: u32 = 6;
    let mut norm = [0i16; 256];
    let (log, n, size) = read_distribution(data, &mut norm, LOG)?;
    let mut symbols = [0u8; 1 << LOG];
    spread(&norm[..n], log, |state, symbol| symbols[state] = symbol);
    let mut table = [(0u8, 0u32, 0u32); 1 << LOG];
    states(&norm[..n], log, &symbols, |state, symbol, bits, base| {
        table[state] = (symbol, bits, base);
    });

    let mut bits = Bits::new(data.get(size..)?)?;
    let mut state = [bits.take(log) as usize, bits.take(log) as usize];
    bits.refill();
    if bits.is_overrun() {
        return None;
    }
    let mut n = 0;
    loop {
        for i in 0..2 {
            let (symbol, n_bits, base) = table[state[i]];
            // The last one is not written, so there are 255 at most.
            *weights[..255].get_mut(n)? = symbol;
            n += 1;
            state[i] = (base + bits.take(n_bits) as u32) as usize;
            if bits.is_overrun() {
                let (symbol, ..) = table[state[1 - i]];
                *weights[..255].get_mut(n)? = symbol;
                return Some(n + 1);
            }
            bits.refill();
        }
    }
}

/// What a state of the tables for sequences stands for: a number is `base` and `extra` more bits, and the next state `next` and
/// `bits` more bits.
#[derive(Clone, Copy, Default)]
struct State {
    base: u32,
    next: u16,
    bits: u8,
    extra: u8,
}

struct Table {
    states: [State; STATES],
    log: u32,
    /// Whether there was one, which the next block can use again.
    is_valid: bool,
}

/// For one of the three numbers of a sequence
struct Kind {
    default: &'static [i16],
    default_log: u32,
    max_log: u32,
    /// The number that each code stands for, and how many bits it has beyond that.
    values: &'static [(u32, u8)],
}

const LITERALS: Kind = Kind {
    default: &[
        4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1,
        1, 1, -1, -1, -1, -1,
    ],
    default_log: 6,
    max_log: 9,
    values: &values::<36>(
        16,
        &[
            1, 1, 1, 1, 2, 2, 3, 3, 4, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16,
        ],
        0,
    ),
};
const OFFSETS: Kind = Kind {
    default: &[
        1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1,
    ],
    default_log: 5,
    max_log: 8,
    values: &{
        let mut values = [(0, 0); 32];
        let mut i = 0;
        while i < 32 {
            values[i] = (1 << i, i as u8);
            i += 1;
        }
        values
    },
};
const MATCHES: Kind = Kind {
    default: &[
        1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
        1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1, -1,
    ],
    default_log: 6,
    max_log: 9,
    values: &values::<53>(
        32,
        &[
            1, 1, 1, 1, 2, 2, 3, 3, 4, 4, 5, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16,
        ],
        3,
    ),
};

/// The first `exact` codes stand for themselves, and those after them for ranges. `min` is what code 0 stands for.
const fn values<const N: usize>(exact: usize, bits: &[u8], min: u32) -> [(u32, u8); N] {
    let mut values = [(0, 0); N];
    let mut code = 0;
    let mut value = min;
    while code < N {
        let n = if code < exact { 0 } else { bits[code - exact] };
        values[code] = (value, n);
        value += 1 << n;
        code += 1;
    }
    values
}

impl Table {
    const fn new() -> Self {
        Self {
            states: [State {
                base: 0,
                next: 0,
                bits: 0,
                extra: 0,
            }; STATES],
            log: 0,
            is_valid: false,
        }
    }

    fn build(&mut self, kind: &Kind, norm: &[i16], log: u32) -> Option<()> {
        let mut symbols = [0u8; STATES];
        // The codes that nobody uses may also be ones that do not exist.
        let used = norm.iter().rposition(|n| *n != 0)? + 1;
        if used > kind.values.len() {
            return None;
        }
        spread(&norm[..used], log, |state, symbol| symbols[state] = symbol);
        states(&norm[..used], log, &symbols, |state, symbol, bits, next| {
            let (base, extra) = kind.values[usize::from(symbol)];
            self.states[state] = State {
                base,
                next: next as u16,
                bits: bits as u8,
                extra,
            };
        });
        self.log = log;
        self.is_valid = true;
        Some(())
    }

    /// Reads what the table of a block is made of. Returns how many bytes that takes.
    fn read(&mut self, kind: &Kind, mode: u8, data: &[u8]) -> Option<usize> {
        match mode {
            0 => {
                self.build(kind, kind.default, kind.default_log)?;
                Some(0)
            }
            1 => {
                let (base, extra) = *kind.values.get(usize::from(*data.first()?))?;
                self.states[0] = State {
                    base,
                    extra,
                    ..State::default()
                };
                self.log = 0;
                self.is_valid = true;
                Some(1)
            }
            2 => {
                let mut norm = [0i16; 256];
                let (log, n, size) = read_distribution(data, &mut norm, kind.max_log)?;
                self.build(kind, &norm[..n], log)?;
                Some(size)
            }
            _ => self.is_valid.then_some(0),
        }
    }

    #[inline(always)]
    fn state(&self, state: usize) -> State {
        self.states[state & (STATES - 1)]
    }
}

/// What blocks take over from those before them in the same frame.
pub struct Decoder {
    window: Window,
    literals: Vec<u8>,
    n_literals: usize,
    huffman: Huffman,
    has_huffman: bool,
    tables: [Table; 3],
    last_offsets: [u32; 3],
}

impl Decoder {
    pub fn new() -> Box<Self> {
        Box::new(Self {
            window: Window::new(),
            literals: Vec::new(),
            n_literals: 0,
            huffman: Huffman([0; 1 << HUFFMAN_LOG]),
            has_huffman: false,
            tables: [const { Table::new() }; 3],
            last_offsets: [1, 4, 8],
        })
    }

    /// For a new frame
    pub fn reset(&mut self, window: usize, block: usize, content: Option<u64>) {
        self.window.reset(window, block, content);
        self.has_huffman = false;
        self.tables.iter_mut().for_each(|t| t.is_valid = false);
        self.last_offsets = [1, 4, 8];
    }

    pub fn output(&self, block: Range<usize>) -> &[u8] {
        self.window.get(block)
    }

    pub fn raw(&mut self, data: &[u8]) -> Option<Range<usize>> {
        let mut block = self.window.block(data.len())?;
        block.append(data)?;
        let written = block.written();
        self.window.commit(written.clone());
        Some(written)
    }

    pub fn repeated(&mut self, byte: u8, n: usize) -> Option<Range<usize>> {
        let mut block = self.window.block(n)?;
        block.fill(byte, n)?;
        let written = block.written();
        self.window.commit(written.clone());
        Some(written)
    }

    /// `max` is the largest size that the contents can have. If the window has less room the contents have to fit there.
    pub fn compressed(&mut self, data: &[u8], max: usize) -> Option<Range<usize>> {
        let mut data = data.get(self.read_literals(data, max)?..)?;
        let (n, size) = match *data {
            [n @ ..128, ..] => (usize::from(n), 1),
            [a @ 128..=254, b, ..] => (usize::from(a - 128) << 8 | usize::from(b), 2),
            [255, a, b, ..] => (usize::from(u16::from_le_bytes([a, b])) + 0x7f00, 3),
            _ => return None,
        };
        data = &data[size..];
        if n > 0 {
            let (modes, mut rest) = data.split_first()?;
            if modes & 3 != 0 {
                return None;
            }
            for (i, kind) in [LITERALS, OFFSETS, MATCHES].iter().enumerate() {
                let size = self.tables[i].read(kind, modes >> (6 - 2 * i) & 3, rest)?;
                rest = rest.get(size..)?;
            }
            data = rest;
        } else if !data.is_empty() {
            return None;
        }

        let room = self.window.room(max);
        let mut block = self.window.block(room)?;
        let literals = &self.literals[..self.n_literals + SLACK];
        let mut used = 0;
        if n > 0 {
            let n_literals = self.n_literals;
            (block, used) = sequences(
                block,
                literals,
                n_literals,
                &self.tables,
                &mut self.last_offsets,
                data,
                n,
            )?;
        }
        block.append(&literals[used..self.n_literals])?;
        let written = block.written();
        self.window.commit(written.clone());
        Some(written)
    }

    /// Fills `literals`. Returns the size of the section.
    fn read_literals(&mut self, data: &[u8], max: usize) -> Option<usize> {
        let head = *data.first()?;
        let format = head >> 2 & 3;
        let number = |n: usize| {
            let bytes = data.get(..n)?;
            Some(bytes.iter().rev().fold(0u64, |a, b| a << 8 | u64::from(*b)))
        };
        let (header, n, compressed) = match (head & 3, format) {
            (0 | 1, 0 | 2) => (1, usize::from(head >> 3), None),
            (0 | 1, 1) => (2, number(2)? as usize >> 4, None),
            (0 | 1, _) => (3, number(3)? as usize >> 4, None),
            (_, 0 | 1) => {
                let h = number(3)? as usize;
                (3, h >> 4 & 0x3ff, Some(h >> 14))
            }
            (_, 2) => {
                let h = number(4)? as usize;
                (4, h >> 4 & 0x3fff, Some(h >> 18))
            }
            (_, _) => {
                let h = number(5)?;
                (5, (h >> 4 & 0x3_ffff) as usize, Some((h >> 22) as usize))
            }
        };
        if n > max {
            return None;
        }
        self.n_literals = n;
        if self.literals.len() < n + SLACK {
            self.literals.resize(n + SLACK, 0);
        }
        let out = &mut self.literals[..n];
        let data = &data[header..];
        let Some(size) = compressed else {
            if head & 3 == 0 {
                out.copy_from_slice(data.get(..n)?);
                return Some(header + n);
            }
            out.fill(*data.first()?);
            return Some(header + 1);
        };

        let mut data = data.get(..size)?;
        if head & 3 == 2 {
            self.has_huffman = false;
            data = data.get(self.huffman.read(data)?..)?;
            self.has_huffman = true;
        } else if !self.has_huffman {
            return None;
        }
        if format == 0 {
            self.huffman.decode(Bits::new(data)?, out)?;
        } else {
            // With less there would be nothing to divide.
            if n < 6 {
                return None;
            }
            self.huffman.decode_4(data, out)?;
        }
        Some(header + size)
    }
}

/// Carries out `n` sequences: copy some literals, then a match. Returns how many literals that took.
#[inline(never)]
fn sequences<'a>(
    block: Block<'a>,
    literals: &[u8],
    n_literals: usize,
    [ll, of, ml]: &[Table; 3],
    last_offsets: &mut [u32; 3],
    data: &[u8],
    n: usize,
) -> Option<(Block<'a>, usize)> {
    let mut block = block.into_registers();
    let mut bits = Bits::new(data)?;
    let mut ll_state = bits.take(ll.log) as usize;
    let mut of_state = bits.take(of.log) as usize;
    let mut ml_state = bits.take(ml.log) as usize;
    let [mut last, mut last_2, mut last_3] = *last_offsets;
    let mut used = 0;
    for i in (0..n).rev() {
        bits.refill();
        let (l, o, m) = (ll.state(ll_state), of.state(of_state), ml.state(ml_state));
        let offset = o.base.wrapping_add(bits.take(o.extra.into()) as u32);
        let mut n_match = m.base;
        if m.extra > 0 {
            n_match += bits.take(m.extra.into()) as u32;
        }
        // 26 are for the next states.
        if u32::from(o.extra) + u32::from(m.extra) + u32::from(l.extra) > 56 - 26 {
            bits.refill();
        }
        let mut n_copied = l.base;
        if l.extra > 0 {
            n_copied += bits.take(l.extra.into()) as u32;
        }

        let offset = if o.extra > 1 {
            // Three less, since the first ones stand for the last offsets.
            (last, last_2, last_3) = (offset.wrapping_sub(3), last, last_2);
            last
        } else {
            match offset + u32::from(n_copied == 0) {
                1 => {}
                2 => (last, last_2) = (last_2, last),
                3 => (last, last_2, last_3) = (last_3, last, last_2),
                _ => (last, last_2, last_3) = (last.wrapping_sub(1), last, last_2),
            }
            last
        };

        if i > 0 {
            let next = bits.take(u32::from(l.bits) + u32::from(m.bits) + u32::from(o.bits));
            let low = |n: u64, bits: u8| (n & ((1 << bits) - 1)) as usize;
            of_state = usize::from(o.next) + low(next, o.bits);
            ml_state = usize::from(m.next) + low(next >> o.bits, m.bits);
            ll_state = usize::from(l.next) + (next >> o.bits >> m.bits) as usize;
        }

        let n_copied = n_copied as usize;
        if n_copied > n_literals - used {
            return None;
        }
        block.append_start(&literals[used..], n_copied)?;
        used += n_copied;
        block.copy(offset as usize, n_match as usize)?;
        if bits.is_overrun() {
            return None;
        }
    }
    bits.refill();
    if !bits.is_finished() {
        return None;
    }
    *last_offsets = [last, last_2, last_3];
    Some((block, used))
}
