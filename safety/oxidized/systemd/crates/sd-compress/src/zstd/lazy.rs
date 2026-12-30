//! What libzstd does with levels above 4: it looks at several earlier places for each one, and whether the next places have something
//! better. From `zstd_lazy.c` (Copyright (c) Meta Platforms, Inc. and affiliates, BSD-3-Clause, see `LICENSE` in this directory).
//!
//! This is for data that is a single block, up to [`SIZE_MAX`]. All of it is in the window then, and nothing is left for a next block.

use std::ops::Range;

use super::encoder::{FIRST, LAST_DISTANCE, N_REPS, read_32};
use crate::match_len;

/// The parameters of libzstd for more data are others.
pub const SIZE_MAX: usize = 128 << 10;
const SMALL: usize = 16 << 10;

const MIN_MATCH: usize = 4;
/// Of what follows a place, for rows: libzstd reads ahead.
const READ_AHEAD: usize = 8;
/// The bits of a hash that are compared before anything else, in a table of their own
const TAG_BITS: u32 = 8;
/// Without a match for 256 bytes the steps get larger. Above this step only the places that are looked at are remembered.
const SKIPPING: usize = 8;

/// A level, for data of a certain size
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Parameters {
    hash_log: u32,
    chain_log: u32,
    /// So many places are looked at.
    search_log: u32,
    /// How many of the next places may have something better
    pub depth: u32,
    /// Where the last places with a hash are: next to each other, or each one says where the one before it is.
    uses_rows: bool,
}

impl Parameters {
    /// `None` if there is another way for the level. Those that libzstd has another way for are like the next lower one: more than 10,
    /// or more than 8 for little data.
    pub fn new(level: i32, size: usize) -> Option<Self> {
        let is_small = size <= SMALL;
        let (search_log, depth) = match (is_small, level) {
            _ if size > SIZE_MAX => return None,
            (_, ..=3) | (false, 4) => return None,
            (true, 4) => (4, 0),
            (true, 5) => (3, 1),
            (true, 6) => (4, 2),
            (true, 7) => (6, 2),
            (true, _) => (8, 2),
            (false, 5) => (3, 0),
            (false, 6) => (3, 1),
            (false, 7) => (3, 2),
            (false, 8) => (4, 2),
            (false, 9) => (5, 2),
            (false, _) => (6, 2),
        };
        let window_log = size.max(64).next_power_of_two().ilog2();
        let (chain_log, hash_log) = if is_small { (14, 14) } else { (16, 17) };
        Some(Self {
            hash_log: hash_log.min(window_log + 1),
            chain_log: chain_log.min(window_log),
            search_log,
            depth,
            uses_rows: !is_small,
        })
    }

    fn row_size(&self) -> usize {
        1 << self.search_log.clamp(4, 6)
    }

    /// Where the row for a place starts, and its tag
    fn row(&self, buf: &[u8], at: usize) -> (usize, u8) {
        let size = self.row_size();
        let hash = hash(buf, at, self.hash_log - size.ilog2() + TAG_BITS);
        ((hash >> TAG_BITS) * size, hash as u8)
    }
}

/// The last places with the same hash
enum Places {
    /// By the hash, and by the place itself
    Chain(Vec<u32>, Vec<u32>),
    /// Each row has places, and their tags. In place of the first tag is where the last one is.
    Rows(Vec<u32>, Vec<u8>),
}

struct Finder<'a> {
    buf: &'a [u8],
    parameters: Parameters,
    places: Places,
    /// Those before this one are remembered.
    next: usize,
    is_skipping: bool,
}

fn position(at: usize) -> u32 {
    at as u32 + FIRST
}

fn hash(buf: &[u8], at: usize, bits: u32) -> usize {
    (read_32(buf, at).wrapping_mul(2_654_435_761) >> (32 - bits)) as usize
}

impl<'a> Finder<'a> {
    fn new(buf: &'a [u8], parameters: Parameters) -> Self {
        let hashes = vec![0; 1 << parameters.hash_log];
        let places = if parameters.uses_rows {
            Places::Rows(hashes, vec![0; 1 << parameters.hash_log])
        } else {
            Places::Chain(hashes, vec![0; 1 << parameters.chain_log])
        };
        Self {
            buf,
            parameters,
            places,
            next: 0,
            is_skipping: false,
        }
    }

    fn insert(&mut self, at: usize) {
        let p = self.parameters;
        match &mut self.places {
            Places::Chain(hashes, chain) => {
                let last = &mut hashes[hash(self.buf, at, p.hash_log)];
                let i = position(at) as usize & (chain.len() - 1);
                chain[i] = std::mem::replace(last, position(at));
            }
            Places::Rows(places, tags) => {
                let (row, tag) = p.row(self.buf, at);
                let mask = p.row_size() - 1;
                let i = match usize::from(tags[row]).wrapping_sub(1) & mask {
                    0 => mask,
                    i => i,
                };
                tags[row] = i as u8;
                tags[row + i] = tag;
                places[row + i] = position(at);
            }
        }
    }

    /// Remembers the places before `at`.
    fn insert_until(&mut self, at: usize) {
        if self.is_skipping {
            // In a chain, one of them
            if !self.parameters.uses_rows && self.next < at {
                self.insert(self.next);
            }
        } else {
            if self.parameters.uses_rows && at - self.next > 384 {
                // Not all of a long match
                (self.next..self.next + 96).for_each(|i| self.insert(i));
                self.next = at - 32;
            }
            (self.next..at).for_each(|i| self.insert(i));
        }
        self.next = at;
    }

    /// The longest match for a place, and how far back that is
    fn find(&mut self, at: usize) -> Option<(usize, usize)> {
        self.insert_until(at);
        let end = self.buf.len();
        let mut best = None;
        let mut len = MIN_MATCH - 1;
        // Whether to look for another one
        let mut look_at = |from: usize| {
            // It has to be longer to be better.
            if read_32(self.buf, from + len - 3) == read_32(self.buf, at + len - 3) {
                let n = match_len(self.buf, at, from, 0, end - at);
                if n > len {
                    len = n;
                    best = Some((n, at - from));
                }
            }
            at + len < end
        };
        let attempts = 1 << self.parameters.search_log;
        match &self.places {
            Places::Chain(hashes, chain) => {
                let min = position(at).saturating_sub(chain.len() as u32);
                let mut place = hashes[hash(self.buf, at, self.parameters.hash_log)];
                for _ in 0..attempts {
                    if place < FIRST || !look_at((place - FIRST) as usize) || place <= min {
                        break;
                    }
                    place = chain[place as usize & (chain.len() - 1)];
                }
            }
            Places::Rows(places, tags) => {
                let (row, tag) = self.parameters.row(self.buf, at);
                let size = self.parameters.row_size();
                let (places, tags) = (&places[row..row + size], &tags[row..row + size]);
                let head = usize::from(tags[0]);
                let found = (0..size).map(|i| (head + i) & (size - 1));
                let found = found
                    .filter(|i| *i != 0 && tags[*i] == tag)
                    .map(|i| places[i]);
                let found = found.take_while(|p| *p >= FIRST).take(attempts.min(size));
                for place in found {
                    if !look_at((place - FIRST) as usize) {
                        break;
                    }
                }
                self.insert(at);
                self.next = at + 1;
            }
        }
        best
    }
}

/// Calls `store` for each sequence: literals, distance with [`N_REPS`] added or [`LAST_DISTANCE`], and the length of the match.
/// Returns how many literals there are after the last one.
pub fn find_sequences(
    buf: &[u8],
    parameters: Parameters,
    mut store: impl FnMut(Range<usize>, u32, usize),
) -> usize {
    let mut finder = Finder::new(buf, parameters);
    let end = buf.len();
    let ahead = if parameters.uses_rows { READ_AHEAD } else { 0 };
    let Some(limit) = end.checked_sub(8 + ahead) else {
        return end;
    };
    let is_rep = |at: usize, rep: usize| rep > 0 && read_32(buf, at) == read_32(buf, at - rep);
    let rep_len = |at: usize, rep: usize| match_len(buf, at, at - rep, MIN_MATCH, end - at);
    // The larger the distance the more bits it takes.
    let bits = |distance: u32| distance.ilog2() as i32;

    let (mut rep, mut rep2) = (1, 0);
    let mut anchor = 0;
    let mut at = 1;
    while at < limit {
        let (mut len, mut distance, mut start) = (0, LAST_DISTANCE, at + 1);
        if is_rep(at + 1, rep) {
            len = rep_len(at + 1, rep);
        }
        if len == 0 || parameters.depth > 0 {
            if let Some((n, back)) = finder.find(at)
                && n > len
            {
                (len, distance, start) = (n, back as u32 + N_REPS, at);
            }
            if len < MIN_MATCH {
                let step = ((at - anchor) >> 8) + 1;
                at += step;
                finder.is_skipping = step > SKIPPING;
                continue;
            }
            // Each place that is better starts anew.
            let mut depth = 0;
            while depth < parameters.depth && at < limit {
                depth += 1;
                at += 1;
                let (factor, plus) = if depth == 1 { (3, 4) } else { (4, 7) };
                if is_rep(at, rep) {
                    let n = rep_len(at, rep);
                    if n as i32 * factor > len as i32 * factor - bits(distance) + 1 {
                        (len, distance, start) = (n, LAST_DISTANCE, at);
                    }
                }
                if let Some((n, back)) = finder.find(at) {
                    let new = back as u32 + N_REPS;
                    if n as i32 * 4 - bits(new) > len as i32 * 4 - bits(distance) + plus {
                        (len, distance, start) = (n, new, at);
                        depth = 0;
                    }
                }
            }
        }

        if distance != LAST_DISTANCE {
            let back = (distance - N_REPS) as usize;
            while start > anchor && start > back && buf[start - 1] == buf[start - back - 1] {
                start -= 1;
                len += 1;
            }
            (rep, rep2) = (back, rep);
        }
        store(anchor..start, distance, len);
        at = start + len;
        anchor = at;
        finder.is_skipping = false;
        while at <= limit && is_rep(at, rep2) {
            let n = rep_len(at, rep2);
            (rep, rep2) = (rep2, rep);
            store(at..at, LAST_DISTANCE, n);
            at += n;
            anchor = at;
        }
    }
    end - anchor
}
