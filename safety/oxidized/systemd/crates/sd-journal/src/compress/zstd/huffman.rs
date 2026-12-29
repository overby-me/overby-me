//! Huffman codes for literals, from `huf_compress.c` of libzstd 1.6.0 (Copyright (c) Meta Platforms, Inc. and affiliates,
//! BSD-3-Clause, see `LICENSE` in this directory).

use super::fse::{BitWriter, Table, compress_weights, normalize, optimal_table_log, write_norm};

pub const MAX_BITS: u32 = 11;
/// Of the state machine that the weights are compressed with.
const WEIGHTS_LOG: u32 = 6;
const NONE: usize = usize::MAX;

#[derive(Clone, Copy, Default)]
struct Code {
    value: u16,
    bits: u8,
}

#[derive(Clone)]
pub struct Codes {
    codes: [Code; 256],
    max_symbol: usize,
    max_bits: u32,
}

#[derive(Clone, Copy, Default)]
struct Node {
    count: u32,
    parent: u16,
    byte: u8,
    bits: u8,
}

/// Every count of less than this has a bucket of its own, the others share one for each power of two.
const DISTINCT: u32 = 165;
const LOG_BUCKETS: u32 = 158;
const BUCKETS: usize = 192;

fn bucket(count: u32) -> usize {
    (if count < DISTINCT {
        count
    } else {
        count.ilog2() + LOG_BUCKETS
    }) as usize
}

/// By falling count. The order of equal ones decides who gets the longer code, so it has to be that of libzstd for the
/// output to be the same.
fn sort(nodes: &mut [Node], count: &[u32]) {
    let mut ends = [0usize; BUCKETS];
    for n in count {
        ends[bucket(*n)] += 1;
    }
    for i in (1..BUCKETS).rev() {
        ends[i - 1] += ends[i];
    }
    let starts = ends;
    let mut at = ends;
    for (byte, n) in count.iter().enumerate() {
        let i = bucket(*n) + 1;
        nodes[at[i]] = Node {
            count: *n,
            byte: byte as u8,
            ..Node::default()
        };
        at[i] += 1;
    }
    for i in DISTINCT as usize..BUCKETS - 1 {
        quick_sort(&mut nodes[starts[i]..starts[i - 1]]);
    }
}

fn quick_sort(mut nodes: &mut [Node]) {
    if nodes.len() <= 8 {
        for i in 1..nodes.len() {
            let key = nodes[i];
            let at = nodes[..i]
                .iter()
                .rposition(|n| n.count >= key.count)
                .map_or(0, |i| i + 1);
            nodes.copy_within(at..i, at + 1);
            nodes[at] = key;
        }
        return;
    }
    while nodes.len() > 1 {
        let last = nodes.len() - 1;
        let pivot = nodes[last].count;
        let mut middle = 0;
        for i in 0..last {
            if nodes[i].count > pivot {
                nodes.swap(middle, i);
                middle += 1;
            }
        }
        nodes.swap(middle, last);
        let (low, high) = nodes.split_at_mut(middle);
        let high = &mut high[1..];
        // The shorter part first keeps the stack short.
        if low.len() < high.len() {
            quick_sort(low);
            nodes = high;
        } else {
            quick_sort(high);
            nodes = low;
        }
    }
}

/// Sets the length of the codes without a limit, and returns the index of the rarest symbol. The inner nodes come after
/// the 256 symbols.
fn build_tree(nodes: &mut [Node; 512], symbols: usize) -> usize {
    const FIRST: usize = 256;
    let last = nodes[..symbols].iter().rposition(|n| n.count > 0);
    let last = last.unwrap_or(0).max(1);
    let root = FIRST + last - 1;
    for n in &mut nodes[FIRST..=root] {
        n.count = 1 << 30;
    }
    // Of the symbols that have no parent yet the last one, plus one, and of the inner nodes the first one
    let mut low_symbol = last + 1;
    let mut low_node = FIRST;
    for new in FIRST..=root {
        let mut count = 0;
        for _ in 0..2 {
            let of_symbol = match low_symbol.checked_sub(1) {
                Some(i) => nodes[i].count,
                None => 1 << 31,
            };
            let child = if new == FIRST || of_symbol < nodes[low_node].count {
                low_symbol -= 1;
                low_symbol
            } else {
                low_node += 1;
                low_node - 1
            };
            count += nodes[child].count;
            nodes[child].parent = new as u16;
        }
        nodes[new].count = count;
    }
    nodes[root].bits = 0;
    for i in (FIRST..root).rev().chain(0..=last) {
        nodes[i].bits = nodes[usize::from(nodes[i].parent)].bits + 1;
    }
    last
}

/// Shortens codes to at most `target` bits, and makes others longer for that. Returns the length of the longest.
fn limit_bits(nodes: &mut [Node; 512], last: usize, target: u32) -> u32 {
    let largest = u32::from(nodes[last].bits);
    if largest <= target {
        return largest;
    }
    let base_cost = 1i32 << (largest - target);
    let mut cost = 0;
    // So many symbols have shorter codes than the target.
    let mut shorter = last + 1;
    while let Some(n) = nodes[..shorter].last_mut()
        && u32::from(n.bits) >= target
    {
        cost += base_cost - (1 << (largest - u32::from(n.bits)));
        n.bits = target as u8;
        shorter -= 1;
    }
    cost >>= largest - target;

    // The rarest symbol of those whose code is so much shorter than the target
    let mut rank_last = [NONE; u32::BITS as usize + 1];
    let mut current = target;
    for (i, n) in nodes[..shorter].iter().enumerate().rev() {
        if u32::from(n.bits) < current {
            current = u32::from(n.bits);
            rank_last[(target - current) as usize] = i;
        }
    }
    while cost > 0 {
        let mut by = cost.ilog2() as usize + 1;
        while by > 1 {
            let (high, low) = (rank_last[by], rank_last[by - 1]);
            if high != NONE && (low == NONE || nodes[high].count <= 2 * nodes[low].count) {
                break;
            }
            by -= 1;
        }
        let Some(n) = rank_last[by..].iter().position(|i| *i != NONE) else {
            break;
        };
        by += n;
        let i = rank_last[by];
        cost -= 1 << (by - 1);
        nodes[i].bits += 1;
        if rank_last[by - 1] == NONE {
            rank_last[by - 1] = i;
        }
        rank_last[by] = match i.checked_sub(1) {
            Some(i) if usize::from(nodes[i].bits) + by == target as usize => i,
            _ => NONE,
        };
    }
    while cost < 0 {
        if rank_last[1] == NONE {
            let n = nodes[..shorter]
                .iter()
                .rposition(|n| u32::from(n.bits) < target);
            let i = n.map_or(0, |n| n + 1);
            nodes[i].bits -= 1;
            rank_last[1] = i;
        } else {
            nodes[rank_last[1] + 1].bits -= 1;
            rank_last[1] += 1;
        }
        cost += 1;
    }
    target
}

impl Codes {
    /// `count` ends with the last symbol that occurs. There have to be two of them.
    pub fn new(count: &[u32], total: usize) -> Self {
        let max_symbol = count.len() - 1;
        let limit = optimal_table_log(MAX_BITS, total, max_symbol, 1);
        let mut nodes = [Node::default(); 512];
        sort(&mut nodes, count);
        let last = build_tree(&mut nodes, count.len());
        let max_bits = limit_bits(&mut nodes, last, limit);

        let mut n_codes = [0u16; MAX_BITS as usize + 1];
        for n in &nodes[..=last] {
            n_codes[usize::from(n.bits)] += 1;
        }
        let mut next = [0u16; MAX_BITS as usize + 1];
        let mut min = 0;
        for bits in (1..=max_bits as usize).rev() {
            next[bits] = min;
            min = (min + n_codes[bits]) >> 1;
        }
        let mut codes = [Code::default(); 256];
        for n in &nodes[..count.len()] {
            codes[usize::from(n.byte)].bits = n.bits;
        }
        for c in &mut codes[..count.len()] {
            c.value = next[usize::from(c.bits)];
            next[usize::from(c.bits)] += 1;
        }
        Self {
            codes,
            max_symbol,
            max_bits,
        }
    }

    pub fn has_all(&self, count: &[u32]) -> bool {
        count.len() <= self.max_symbol + 1
            && count
                .iter()
                .zip(&self.codes)
                .all(|(n, c)| *n == 0 || c.bits > 0)
    }

    /// In bytes, without the description of the codes.
    pub fn size_of(&self, count: &[u32]) -> usize {
        let bits: usize = count
            .iter()
            .zip(&self.codes)
            .map(|(n, c)| *n as usize * usize::from(c.bits))
            .sum();
        bits >> 3
    }

    /// Writes the lengths of all codes but the last, which follows from them. `None` if that is not possible, which means
    /// that they are not worth it.
    pub fn describe(&self, out: &mut Vec<u8>) -> Option<()> {
        let mut weights: Vec<u8> = self.codes[..self.max_symbol]
            .iter()
            .map(|c| match c.bits {
                0 => 0,
                n => (self.max_bits + 1) as u8 - n,
            })
            .collect();
        let start = out.len();
        out.push(0);
        if describe_compressed(&weights, out).is_some() {
            let size = out.len() - start - 1;
            if size > 1 && size < self.max_symbol / 2 {
                out[start] = size as u8;
                return Some(());
            }
        }
        out.truncate(start);
        if self.max_symbol > 128 {
            return None;
        }
        out.push(127 + self.max_symbol as u8);
        weights.resize(weights.len().next_multiple_of(2), 0);
        let (pairs, _) = weights.as_chunks::<2>();
        out.extend(pairs.iter().map(|[a, b]| a << 4 | b));
        Some(())
    }

    fn encode_stream(&self, data: &[u8], out: &mut Vec<u8>) {
        out.reserve(data.len() * self.max_bits as usize / 8 + 16);
        let mut w = BitWriter::new(out);
        // Four codes and what is left of a byte fit at once.
        let mut groups = data.rchunks_exact(4);
        let add = |w: &mut BitWriter<'_>, b: u8| {
            let c = self.codes[usize::from(b)];
            w.add(u64::from(c.value), u32::from(c.bits));
        };
        for group in &mut groups {
            for b in group.iter().rev() {
                add(&mut w, *b);
            }
            w.flush();
        }
        for b in groups.remainder().iter().rev() {
            add(&mut w, *b);
        }
        w.flush();
        w.finish();
    }

    /// In one stream or in four of equal length with a table of their sizes. `None` if one gets too long.
    pub fn encode(&self, data: &[u8], single: bool, out: &mut Vec<u8>) -> Option<()> {
        if single {
            self.encode_stream(data, out);
            return Some(());
        }
        let sizes = out.len();
        out.extend_from_slice(&[0; 6]);
        for (i, part) in data.chunks(data.len().div_ceil(4)).enumerate() {
            let start = out.len();
            self.encode_stream(part, out);
            let size = u16::try_from(out.len() - start).ok()?;
            if i < 3 {
                out[sizes + 2 * i..][..2].copy_from_slice(&size.to_le_bytes());
            }
        }
        Some(())
    }
}

fn describe_compressed(weights: &[u8], out: &mut Vec<u8>) -> Option<()> {
    let mut count = [0u32; MAX_BITS as usize + 2];
    for w in weights {
        count[usize::from(*w)] += 1;
    }
    let max_count = count.iter().copied().max()? as usize;
    let max_weight = count.iter().rposition(|n| *n > 0)?;
    if weights.len() <= 2 || max_count == weights.len() || max_count == 1 {
        return None;
    }
    let log = optimal_table_log(WEIGHTS_LOG, weights.len(), max_weight, 2);
    let norm = normalize(log, &count[..=max_weight], weights.len(), false)?;
    write_norm(out, &norm, log)?;
    compress_weights(out, &Table::new(&norm, log), weights);
    Some(())
}
