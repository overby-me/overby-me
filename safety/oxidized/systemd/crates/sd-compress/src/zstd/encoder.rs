//! What the levels 3 and 4 of libzstd 1.6.0 do, from `zstd_double_fast.c`, `zstd_compress*.c` and `zstd_preSplit.c` (Copyright (c)
//! Meta Platforms, Inc. and affiliates, BSD-3-Clause, see `LICENSE` in this directory).
//!
//! For each position it looks at the last ones with the same 8 bytes and with the same 4 or 5, and at the last distance. What higher
//! levels do instead is in [`lazy`].

use std::ops::Range;

use super::BLOCK_SIZE_MAX;
use super::fse::{BitWriter, SYMBOLS, Table, normalize, optimal_table_log, write_norm};
use super::huffman::Codes;
use super::lazy::{self, Parameters};
use crate::match_len;

/// Positions before this one are never used, so 0 in the tables is none.
pub const FIRST: u32 = 2;
const MIN_MATCH: usize = 3;
/// A distance in a sequence is this much larger, smaller values stand for one of the last distances.
pub const N_REPS: u32 = 3;
/// So many literals are copied at once.
const LITERALS_PIECE: usize = 16;
pub const LAST_DISTANCE: u32 = 1;

const RAW: u8 = 0;
const RLE: u8 = 1;
const COMPRESSED: u8 = 2;
/// For literals: the codes are those of the last block.
const REPEATED: u8 = 3;

pub const WINDOW_LOG: u32 = 21;

#[derive(Clone, Copy)]
struct Sequence {
    literals: u32,
    distance: u32,
    /// Less the minimum.
    match_len: u32,
}

/// For one of the three parts of a sequence.
struct Part {
    default_norm: &'static [i16],
    default: Table,
    default_log: u32,
    /// Larger symbols are not in the default table.
    default_max: usize,
    max_log: u32,
}

const fn part(norm: &'static [i16], default_log: u32, max_log: u32) -> Part {
    Part {
        default_norm: norm,
        default: Table::new(norm, default_log),
        default_log,
        default_max: norm.len() - 1,
        max_log,
    }
}

static LITERALS: Part = part(
    &[
        4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1,
        1, 1, -1, -1, -1, -1,
    ],
    6,
    9,
);
static DISTANCES: Part = part(
    &[
        1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1,
    ],
    5,
    8,
);
static MATCHES: Part = part(
    &[
        1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
        1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1, -1,
    ],
    6,
    9,
);

/// The code of a length and the number of bits that follow it, by the value: lengths that are too long for this table have a
/// code for each power of two.
const LITERALS_CODES: [(u8, u8); 64] = codes(16, &[1, 1, 1, 1, 2, 2, 3, 3, 4]);
const MATCH_CODES: [(u8, u8); 128] = codes(32, &[1, 1, 1, 1, 2, 2, 3, 3, 4, 4, 5]);

const fn codes<const N: usize>(exact: usize, bits: &[u8]) -> [(u8, u8); N] {
    let mut table = [(0, 0); N];
    let mut i = 0;
    while i < exact {
        table[i] = (i as u8, 0);
        i += 1;
    }
    let mut code = 0;
    while code < bits.len() {
        let end = i + (1 << bits[code]);
        while i < end {
            table[i] = ((exact + code) as u8, bits[code]);
            i += 1;
        }
        code += 1;
    }
    table
}

#[inline(always)]
fn literals_code(n: u32) -> (u8, u8) {
    match LITERALS_CODES.get(n as usize) {
        Some(c) => *c,
        None => (n.ilog2() as u8 + 19, n.ilog2() as u8),
    }
}

#[inline(always)]
fn match_code(n: u32) -> (u8, u8) {
    match MATCH_CODES.get(n as usize) {
        Some(c) => *c,
        None => (n.ilog2() as u8 + 36, n.ilog2() as u8),
    }
}

#[inline(always)]
pub fn read_32(buf: &[u8], at: usize) -> u32 {
    let b = buf.get(at..).and_then(|b| b.first_chunk());
    b.map_or(0, |b| u32::from_le_bytes(*b))
}

#[inline(always)]
fn read_64(buf: &[u8], at: usize) -> u64 {
    let b = buf.get(at..).and_then(|b| b.first_chunk());
    b.map_or(0, |b| u64::from_le_bytes(*b))
}

/// What has to be saved for a block, or literals, to be worth it.
fn min_gain(size: usize) -> usize {
    (size >> 6) + 2
}

/// The last positions with a hash, by its upper `LOG` bits, or `64 - shift` if that is 0: the compiler makes better code if it knows
/// the number.
struct HashTable<'a, const LOG: u32> {
    positions: &'a mut [u32],
    shift: u32,
}

impl<'a, const LOG: u32> HashTable<'a, LOG> {
    #[inline(always)]
    fn new(positions: &'a mut [u32]) -> Self {
        Self {
            shift: 64 - positions.len().ilog2(),
            positions: if LOG == 0 {
                positions
            } else {
                &mut positions[..1 << LOG]
            },
        }
    }

    #[inline(always)]
    fn at(&mut self, hash: u64) -> &mut u32 {
        let shift = if LOG == 0 { self.shift } else { 64 - LOG };
        &mut self.positions[(hash >> shift) as usize]
    }

    #[inline(always)]
    fn replace(&mut self, hash: u64, position: u32) -> u32 {
        std::mem::replace(self.at(hash), position)
    }

    #[inline(always)]
    fn get(&mut self, hash: u64) -> u32 {
        *self.at(hash)
    }
}

/// The logarithms of the sizes of the tables for data of which there is a lot.
const LONG_LOG: u32 = 17;
const SHORT_LOG: u32 = 16;

/// Of eight bytes
#[inline(always)]
fn hash_long(word: u64) -> u64 {
    word.wrapping_mul(0xCF1B_BCDC_B7A5_6463)
}

/// Of the first `MIN` of eight bytes
#[inline(always)]
fn hash_short<const MIN: usize>(word: u64) -> u64 {
    if MIN == 4 {
        u64::from((word as u32).wrapping_mul(2_654_435_761)) << 32
    } else {
        (word << 24).wrapping_mul(889_523_592_379)
    }
}

/// Where the data is that blocks are made of.
#[derive(Clone, Copy)]
struct Window<'a> {
    buf: &'a [u8],
    /// The position of the first byte of `buf`, modulo 2^32.
    base: u32,
}

impl Window<'_> {
    #[inline(always)]
    fn position(&self, at: usize) -> u32 {
        (at as u32).wrapping_add(self.base)
    }
}

pub struct Encoder {
    window_size: u32,
    /// Whether short matches are of 4 bytes, else of 5.
    min_4: bool,
    long: Vec<u32>,
    short: Vec<u32>,
    /// The first position that may be used.
    low: u32,
    reps: [u32; 2],
    codes: Option<Codes>,
    sequences: Vec<Sequence>,
    literals: Vec<u8>,
    /// Bytes less than there were so far.
    saved: i64,
    is_first: bool,
    /// For a single block with a higher level
    parameters: Option<Parameters>,
}

impl Encoder {
    pub fn new(total: Option<u64>) -> Self {
        let (window, chain, hash, min_4) = match total {
            Some(..=0x4000) => (14, 14, 15, true),
            Some(..=0x2_0000) => (17, 15, 16, false),
            Some(..=0x4_0000) => (18, 16, 16, true),
            _ => (WINDOW_LOG, SHORT_LOG, LONG_LOG, false),
        };
        // Small tables for little data
        let window = total.map_or(window, |n| {
            window.min(n.clamp(64, 1 << 32).next_power_of_two().ilog2())
        });
        Self {
            window_size: 1 << window.max(10),
            min_4,
            long: vec![0; 1 << hash.min(window + 1)],
            short: vec![0; 1 << chain.min(window)],
            low: FIRST,
            reps: [1, 4],
            codes: None,
            sequences: Vec::new(),
            literals: Vec::new(),
            saved: 0,
            is_first: true,
            parameters: None,
        }
    }

    /// For so much data that comes at once.
    pub fn with_level(total: usize, level: i32) -> Self {
        let mut this = Self::new(Some(total as u64));
        this.parameters = Parameters::new(level, total);
        if this.parameters.is_some() {
            (this.long, this.short) = (Vec::new(), Vec::new());
        } else if level > 3 && total <= lazy::SIZE_MAX {
            let window = this.window_size.ilog2();
            this.long = vec![0; 1 << 17.min(window + 1)];
            this.short = vec![0; 1 << 17.min(window)];
            this.min_4 = true;
        }
        this
    }

    #[cfg(test)]
    pub fn set_first_position(&mut self, position: u32) {
        self.low = position;
    }

    pub fn window_size(&self) -> u32 {
        self.window_size
    }

    /// Appends blocks for `range` to `out`, until that has more than `max` bytes. What is before the range are the last
    /// bytes that were encoded, at least as many as the window has. Returns `base` for the next call.
    pub fn encode(
        &mut self,
        buf: &[u8],
        range: Range<usize>,
        mut base: u32,
        is_last: bool,
        out: &mut Vec<u8>,
        max: usize,
    ) -> u32 {
        let mut at = range.start;
        while at < range.end && out.len() <= max {
            let w = Window { buf, base };
            if w.position(at) > 3 << 30 {
                let n = w.position(at) - self.window_size - FIRST;
                for p in self.long.iter_mut().chain(&mut self.short) {
                    *p = p.saturating_sub(n);
                }
                self.low = self.low.saturating_sub(n).max(FIRST);
                base = base.wrapping_sub(n);
            }
            let w = Window { buf, base };
            let end = at + self.block_size(&buf[at..range.end]);
            let start = out.len();
            self.encode_block(w, at..end, is_last && end == range.end, out);
            self.saved += (end - at) as i64 - (out.len() - start) as i64;
            self.is_first = false;
            at = end;
        }
        base
    }

    /// Ends a full block early if the data changes, but only if there were savings before.
    fn block_size(&self, data: &[u8]) -> usize {
        match data.first_chunk() {
            Some(data) if self.saved >= 3 => split(data),
            _ => data.len().min(BLOCK_SIZE_MAX),
        }
    }

    fn encode_block(
        &mut self,
        w: Window<'_>,
        range: Range<usize>,
        is_last: bool,
        out: &mut Vec<u8>,
    ) {
        let data = &w.buf[range.clone()];
        let start = out.len();
        let header = |out: &mut [u8], kind: u8, size: usize| {
            let n = u32::from(is_last) | u32::from(kind) << 1 | (size as u32) << 3;
            out[start..start + 3].copy_from_slice(&n.to_le_bytes()[..3]);
        };
        out.extend_from_slice(&[0; 3]);
        if data.len() >= 7 {
            self.sequences.clear();
            self.literals.clear();
            let old_reps = self.reps;
            let last_literals = if let Some(p) = self.parameters {
                lazy::find_sequences(data, p, |literals, distance, len| {
                    self.sequences.push(Sequence {
                        literals: literals.len() as u32,
                        distance,
                        match_len: (len - MIN_MATCH) as u32,
                    });
                    self.literals.extend_from_slice(&data[literals]);
                })
            } else if self.min_4 {
                self.find_sequences::<4, 0, 0>(w, range)
            } else if self.long.len() == 1 << LONG_LOG && self.short.len() == 1 << SHORT_LOG {
                self.find_sequences::<5, LONG_LOG, SHORT_LOG>(w, range)
            } else {
                self.find_sequences::<5, 0, 0>(w, range)
            };
            self.literals
                .extend_from_slice(&data[data.len() - last_literals..]);

            let codes = self.encode_contents(out);
            let size = out.len() - start - 3;
            let codes = codes.filter(|_| size < data.len() - min_gain(data.len()));
            // Old decoders do not expect this in the first block.
            if !self.is_first
                && (size < 25 || codes.is_none())
                && data.iter().all(|b| *b == data[0])
            {
                self.reps = old_reps;
                header(out, RLE, data.len());
                out.truncate(start + 3);
                out.push(data[0]);
                return;
            }
            if let Some(codes) = codes {
                if codes.is_some() {
                    self.codes = codes;
                }
                header(out, COMPRESSED, size);
                return;
            }
            self.reps = old_reps;
        }
        header(out, RAW, data.len());
        out.truncate(start + 3);
        out.extend_from_slice(data);
    }

    /// Returns the number of literals after the last sequence.
    #[inline(never)]
    fn find_sequences<const MIN: usize, const LONG: u32, const SHORT: u32>(
        &mut self,
        w: Window<'_>,
        range: Range<usize>,
    ) -> usize {
        let buf = w.buf;
        let Range { start, end } = range;
        let limit = end.saturating_sub(8);
        let lowest = self.lowest(w.position(end));
        // How far back a match can be extended
        let first = end - (w.position(end) - lowest) as usize;
        // The first byte cannot have a match.
        let mut at = start.max(first + 1);
        let max_rep = w.position(at) - self.lowest(w.position(at));
        let saved = self.reps.map(|r| if r > max_rep { r } else { 0 });
        let [mut rep, mut rep2] = self.reps.map(|r| if r > max_rep { 0 } else { r });
        let mut long_table = HashTable::<LONG>::new(&mut self.long);
        let mut short_table = HashTable::<SHORT>::new(&mut self.short);
        // Nothing in the loop has to look whether there is room.
        self.sequences.reserve((end - start) / MIN_MATCH + 1);
        self.literals.reserve(end - start + LITERALS_PIECE);
        let (sequences, all_literals) = (&mut self.sequences, &mut self.literals);
        let mut store = |literals: Range<usize>, distance: u32, len: usize| {
            sequences.push(Sequence {
                literals: literals.len() as u32,
                distance,
                match_len: (len - MIN_MATCH) as u32,
            });
            // Mostly there are few, and a fixed number is faster.
            match buf.get(literals.start..).and_then(|b| b.first_chunk()) {
                Some(piece) if literals.len() <= LITERALS_PIECE => {
                    let end = all_literals.len() + literals.len();
                    let piece: &[u8; LITERALS_PIECE] = piece;
                    all_literals.extend_from_slice(piece);
                    all_literals.truncate(end);
                }
                _ => all_literals.extend_from_slice(&buf[literals]),
            }
        };

        let mut anchor = start;
        'all: loop {
            let mut step = 1;
            let mut next_step = at + 256;
            let mut next = at + step;
            if next > limit {
                break;
            }
            let mut word = read_64(buf, at);
            let mut hash = hash_long(word);
            let mut long = long_table.get(hash);
            let searched = loop {
                let position = w.position(at);
                long_table.replace(hash, position);
                let short = short_table.replace(hash_short::<MIN>(word), position);
                if rep > 0 && read_32(buf, at + 1 - rep as usize) == (word >> 8) as u32 {
                    let to = at + 1;
                    let len = match_len(buf, to, to - rep as usize, 4, end - to);
                    store(anchor..to, LAST_DISTANCE, len);
                    break std::mem::replace(&mut at, to + len);
                }
                let next_word = read_64(buf, next);
                let next_hash = hash_long(next_word);
                let mut found = None;
                let mut next_long = 0;
                if long >= lowest {
                    let from = at - (position - long) as usize;
                    if read_64(buf, from) == word {
                        found = Some((at, from, match_len(buf, at, from, 8, end - at)));
                    }
                }
                if found.is_none() {
                    next_long = long_table.get(next_hash);
                    if short >= lowest {
                        let from = at - (position - short) as usize;
                        if read_32(buf, from) == word as u32 {
                            found = Some((at, from, match_len(buf, at, from, 4, end - at)));
                        }
                    }
                    // Perhaps there is a longer one at the next position.
                    if let Some((_, _, len)) = found
                        && next_long > lowest
                    {
                        let from = next - (w.position(next) - next_long) as usize;
                        if read_64(buf, from) == next_word {
                            let next_len = match_len(buf, next, from, 8, end - next);
                            if next_len > len {
                                found = Some((next, from, next_len));
                            }
                        }
                    }
                }
                if let Some((mut to, mut from, mut len)) = found {
                    while to > anchor && from > first && buf[to - 1] == buf[from - 1] {
                        to -= 1;
                        from -= 1;
                        len += 1;
                    }
                    (rep, rep2) = ((to - from) as u32, rep);
                    // Else the position could be within the match, where it does not belong.
                    if step < 4 {
                        long_table.replace(next_hash, w.position(next));
                    }
                    store(anchor..to, rep + N_REPS, len);
                    break std::mem::replace(&mut at, to + len);
                }
                if next >= next_step {
                    step += 1;
                    next_step += 256;
                }
                at = next;
                next += step;
                word = next_word;
                hash = next_hash;
                long = next_long;
                if next > limit {
                    break 'all;
                }
            };
            anchor = at;
            if at > limit {
                continue;
            }
            for i in [searched + 2, at - 2] {
                long_table.replace(hash_long(read_64(buf, i)), w.position(i));
            }
            for i in [searched + 2, at - 1] {
                short_table.replace(hash_short::<MIN>(read_64(buf, i)), w.position(i));
            }
            while at <= limit && rep2 > 0 && read_32(buf, at) == read_32(buf, at - rep2 as usize) {
                let len = match_len(buf, at, at - rep2 as usize, 4, end - at);
                (rep, rep2) = (rep2, rep);
                let word = read_64(buf, at);
                short_table.replace(hash_short::<MIN>(word), w.position(at));
                long_table.replace(hash_long(word), w.position(at));
                store(at..at, LAST_DISTANCE, len);
                at += len;
                anchor = at;
            }
        }

        // The distances that were out of reach are not lost.
        let saved2 = if saved[0] != 0 && rep != 0 {
            saved[0]
        } else {
            saved[1]
        };
        self.reps = [
            if rep != 0 { rep } else { saved[0] },
            if rep2 != 0 { rep2 } else { saved2 },
        ];
        end - anchor
    }

    /// The first position that is in the window at `position`.
    fn lowest(&self, position: u32) -> u32 {
        if position - self.low > self.window_size {
            position - self.window_size
        } else {
            self.low
        }
    }

    /// Returns the new codes for literals, if there are any. `None` if it is not worth it.
    #[expect(
        clippy::option_option,
        reason = "the outer one is for the caller, the inner one for the next block"
    )]
    fn encode_contents(&self, out: &mut Vec<u8>) -> Option<Option<Codes>> {
        let codes = self.encode_literals(out);
        let n = self.sequences.len();
        match n {
            0..128 => out.push(n as u8),
            128..0x7F00 => out.extend_from_slice(&(n as u16 | 0x8000).to_be_bytes()),
            _ => {
                out.push(0xFF);
                out.extend_from_slice(&((n - 0x7F00) as u16).to_le_bytes());
            }
        }
        if n == 0 {
            return Some(codes);
        }

        let symbols: Vec<[u8; 3]> = self
            .sequences
            .iter()
            .map(|s| {
                [
                    literals_code(s.literals).0,
                    s.distance.ilog2() as u8,
                    match_code(s.match_len).0,
                ]
            })
            .collect();
        let mut single = [const { None }; 3];
        let head = out.len();
        out.push(0);
        let mut last_table = 0;
        for (i, part) in [&LITERALS, &DISTANCES, &MATCHES].into_iter().enumerate() {
            let start = out.len();
            let effort = self.parameters.map(|p| p.depth);
            let (kind, table) = build_table(part, &symbols, i, effort, out)?;
            out[head] |= kind << (6 - 2 * i);
            if kind == COMPRESSED {
                last_table = out.len() - start;
            }
            single[i] = table;
        }
        let table = |i: usize, part: &'static Part| single[i].as_ref().unwrap_or(&part.default);
        let start = out.len();
        self.encode_sequences(
            &symbols,
            [
                table(0, &LITERALS),
                table(1, &DISTANCES),
                table(2, &MATCHES),
            ],
            out,
        );
        // Decoders up to 1.3.4 want four bytes from there on.
        if last_table != 0 && last_table + out.len() - start < 4 {
            return None;
        }
        Some(codes)
    }

    fn encode_sequences(&self, symbols: &[[u8; 3]], tables: [&Table; 3], out: &mut Vec<u8>) {
        out.reserve(self.sequences.len() * 8 + 16);
        let mut w = BitWriter::new(out);
        let mut sequences = self.sequences.iter().zip(symbols).rev();
        let Some((s, [ll, of, ml])) = sequences.next() else {
            return;
        };
        let extra = |w: &mut BitWriter<'_>, s: &Sequence| {
            let (ll_bits, ml_bits) = (literals_code(s.literals).1, match_code(s.match_len).1);
            w.add_low(s.literals, u32::from(ll_bits));
            w.add_low(s.match_len, u32::from(ml_bits));
            if ll_bits + ml_bits > 14 {
                w.flush();
            }
            w.add_low(s.distance, s.distance.ilog2());
            w.flush();
        };
        let mut literals = tables[0].start(*ll);
        let mut distances = tables[1].start(*of);
        let mut matches = tables[2].start(*ml);
        extra(&mut w, s);
        for (s, [ll, of, ml]) in sequences {
            distances.encode(&mut w, *of);
            matches.encode(&mut w, *ml);
            literals.encode(&mut w, *ll);
            w.flush();
            extra(&mut w, s);
        }
        matches.finish(&mut w);
        distances.finish(&mut w);
        literals.finish(&mut w);
        w.finish();
    }

    /// Returns the codes if they are new ones.
    fn encode_literals(&self, out: &mut Vec<u8>) -> Option<Codes> {
        let data = &self.literals[..];
        let start = out.len();
        if data.len() >= 64 {
            let header_size = match data.len() {
                0..0x400 => 3,
                0x400..0x4000 => 4,
                _ => 5,
            };
            out.resize(start + header_size, 0);
            let codes = self.compress_literals(out);
            let size = out.len() - start - header_size;
            if let Some(codes) = codes
                && size < data.len() - min_gain(data.len())
            {
                let kind = if codes.is_some() {
                    COMPRESSED
                } else {
                    REPEATED
                };
                // One stream or four, and the size of the sizes
                let format = match header_size {
                    3 => u64::from(data.len() >= 256),
                    4 => 2,
                    _ => 3,
                };
                let bits = [10, 14, 18][header_size - 3];
                let header = u64::from(kind)
                    | format << 2
                    | (data.len() as u64) << 4
                    | (size as u64) << (4 + bits);
                out[start..start + header_size]
                    .copy_from_slice(&header.to_le_bytes()[..header_size]);
                return codes;
            }
            out.truncate(start);
            if data.iter().all(|b| *b == data[0]) {
                literals_header(RLE, data.len(), out);
                out.push(data[0]);
                return None;
            }
        }
        literals_header(RAW, data.len(), out);
        out.extend_from_slice(data);
        None
    }

    /// Returns the codes if they are new ones. `None` if the literals cannot be compressed.
    #[expect(clippy::option_option, reason = "as with encode_contents()")]
    fn compress_literals(&self, out: &mut Vec<u8>) -> Option<Option<Codes>> {
        const SAMPLE: usize = 4096;
        let data = &self.literals[..];
        let start = out.len();
        let largest = |data: &[u8]| histogram(data).into_iter().max().unwrap_or(0) as usize;
        if data.len() >= 10 * SAMPLE && data.len() / self.sequences.len().max(1) >= 20 {
            let total = largest(&data[..SAMPLE]) + largest(&data[data.len() - SAMPLE..]);
            if total <= 2 * SAMPLE / 128 + 4 {
                return None;
            }
        }
        let count = histogram(data);
        let largest = count.iter().copied().max()? as usize;
        if largest == data.len() || largest <= (data.len() >> 7) + 4 {
            return None;
        }
        let count = &count[..=count.iter().rposition(|n| *n > 0)?];

        let single = data.len() < 256;
        let old = self.codes.as_ref().filter(|c| c.has_all(count));
        if let Some(old) = old
            && data.len() <= 1024
        {
            old.encode(data, single, out)?;
            return (out.len() - start < data.len() - 1).then_some(None);
        }
        let new = Codes::new(count, data.len());
        new.describe(out)?;
        let table_size = out.len() - start;
        if let Some(old) = old
            && (old.size_of(count) <= table_size + new.size_of(count)
                || table_size + 12 >= data.len())
        {
            out.truncate(start);
            old.encode(data, single, out)?;
            return (out.len() - start < data.len() - 1).then_some(None);
        }
        if table_size + 12 >= data.len() {
            return None;
        }
        new.encode(data, single, out)?;
        (out.len() - start < data.len() - 1).then_some(Some(new))
    }
}

fn literals_header(kind: u8, len: usize, out: &mut Vec<u8>) {
    let (format, size) = match len {
        0..32 => return out.push(kind | (len as u8) << 3),
        32..4096 => (1, 2),
        _ => (3, 3),
    };
    let header = u32::from(kind) | format << 2 | (len as u32) << 4;
    out.extend_from_slice(&header.to_le_bytes()[..size]);
}

fn histogram(data: &[u8]) -> [u32; 256] {
    // Equal bytes in a row would wait for each other with a single table.
    let mut counts = [[0u32; 256]; 4];
    let (words, rest) = data.as_chunks::<4>();
    for word in words {
        for (count, b) in counts.iter_mut().zip(word) {
            count[usize::from(*b)] += 1;
        }
    }
    let [mut sum, others @ ..] = counts;
    for b in rest {
        sum[usize::from(*b)] += 1;
    }
    for other in &others {
        for (n, m) in sum.iter_mut().zip(other) {
            *n += m;
        }
    }
    sum
}

/// In units of 1/256 bit, for a symbol that comes so many times in 256
fn cost(n: u32) -> usize {
    (256.0 * (256.0 / f64::from(n)).log2()) as usize
}

/// How many bits the symbols take with the default table
fn default_cost(part: &Part, count: &[u32]) -> usize {
    let costs = part.default_norm.iter().zip(count).map(|(norm, n)| {
        let norm = u32::from(norm.unsigned_abs());
        *n as usize * cost(norm << (8 - part.default_log))
    });
    costs.sum::<usize>() >> 8
}

/// Of a table of its own that has no mistakes by rounding
fn own_cost(count: &[u32], total: usize) -> usize {
    let costs = count.iter().filter(|n| **n > 0).map(|n| {
        let part = 256 * *n as usize / total;
        *n as usize * cost(part.max(1) as u32)
    });
    costs.sum::<usize>() >> 8
}

/// Chooses between the default table, a single symbol and a table of its own, which is described in `out`. Returns the
/// table, unless it is the default one. `effort` is the depth of [`Parameters`], if there are any.
fn build_table(
    part: &Part,
    symbols: &[[u8; 3]],
    i: usize,
    effort: Option<u32>,
    out: &mut Vec<u8>,
) -> Option<(u8, Option<Table>)> {
    let mut count = [0u32; SYMBOLS];
    for s in symbols {
        count[usize::from(s[i])] += 1;
    }
    let total = symbols.len();
    let max_symbol = count.iter().rposition(|n| *n > 0)?;
    let most_frequent = count.iter().copied().max()? as usize;
    let default_allowed = max_symbol <= part.default_max;
    if most_frequent == total {
        if default_allowed && total <= 2 {
            return Some((RAW, None));
        }
        out.push(max_symbol as u8);
        return Some((RLE, Some(Table::single())));
    }
    let log = optimal_table_log(part.max_log, total, max_symbol, 2);
    let is_default_better = match effort {
        _ if !default_allowed => false,
        Some(1..) => {
            let count = &count[..=max_symbol];
            let mut table = Vec::new();
            write_norm(
                &mut table,
                &normalize(log, count, total, total >= 2048)?,
                log,
            )?;
            default_cost(part, count) <= 8 * table.len() + own_cost(count, total)
        }
        _ => {
            let few = if effort.is_some() { 7 } else { 8 };
            total < few << part.default_log >> 3 || most_frequent < total >> (part.default_log - 1)
        }
    };
    if is_default_better {
        return Some((RAW, None));
    }
    // The last symbol is not encoded: it is in the initial state.
    let last = usize::from(symbols.last()?[i]);
    let total = if count[last] > 1 {
        count[last] -= 1;
        total - 1
    } else {
        total
    };
    let norm = normalize(log, &count[..=max_symbol], total, total >= 2048)?;
    write_norm(out, &norm, log)?;
    Some((COMPRESSED, Some(Table::new(&norm, log))))
}

/// Compares the bytes of each 8K with those before, by a sample.
fn split(data: &[u8; BLOCK_SIZE_MAX]) -> usize {
    const CHUNK: usize = 8 << 10;
    const RATE: usize = 43;
    const N_EVENTS: i64 = ((CHUNK - 1) / RATE) as i64;
    let sample = |data: &[u8]| {
        let mut events = [0i64; 256];
        for b in data[..CHUNK - 1].iter().step_by(RATE) {
            events[usize::from(*b)] += 1;
        }
        events
    };
    let mut past = sample(data);
    let mut n_past = N_EVENTS;
    let mut penalty = 3;
    for at in (CHUNK..BLOCK_SIZE_MAX).step_by(CHUNK) {
        let new = sample(&data[at..]);
        let distance: i64 = past
            .iter()
            .zip(&new)
            .map(|(a, b)| (a * N_EVENTS - b * n_past).abs())
            .sum();
        if distance >= n_past * N_EVENTS * (14 + penalty) / 16 {
            return at;
        }
        for (a, b) in past.iter_mut().zip(&new) {
            *a += b;
        }
        n_past += N_EVENTS;
        penalty = (penalty - 1).max(0);
    }
    BLOCK_SIZE_MAX
}
