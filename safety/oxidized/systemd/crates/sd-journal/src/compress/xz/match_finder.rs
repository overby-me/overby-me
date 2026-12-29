//! The window of the encoder and the search for matches in it, from `src/liblzma/lz` of liblzma 5.8.4 (0BSD, by Igor
//! Pavlov and Lasse Collin).

use super::CRC32;
use super::lzma::{MATCH_LEN_MAX, MATCH_LEN_MIN};

/// Entries of the array for optimal parsing. Together with the longest match, what is read before it is encoded.
pub const OPTS: usize = 1 << 12;
const KEEP_AFTER: usize = OPTS + 1 + MATCH_LEN_MAX;
/// Comparisons read eight bytes at once.
const EXTRA: usize = 8;

const HASH_2_SIZE: usize = 1 << 10;
const HASH_3_SIZE_MAX: usize = 1 << 16;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Finder {
    /// Chains of the positions with the same hash of three or of four bytes.
    Hc3,
    Hc4,
    /// Binary trees instead of chains.
    Bt4,
}

#[derive(Clone, Copy)]
pub struct Options {
    pub dict_size: u32,
    /// Without optimal parsing.
    pub fast: bool,
    pub finder: Finder,
    /// A match of this length is good enough to stop searching.
    pub nice_len: usize,
    /// How many candidates to look at, 0 for a number that depends on `nice_len`.
    pub depth: u32,
}

#[derive(Clone, Copy, Default)]
pub struct Match {
    pub len: u32,
    /// Less one.
    pub dist: u32,
}

/// How many bytes are equal at `a` and `b` in `buf`, at most `limit`. The first `len` are known to be.
#[inline(always)]
pub fn match_len(buf: &[u8], a: usize, b: usize, mut len: usize, limit: usize) -> usize {
    let word = |i: usize| {
        buf.get(i..)
            .and_then(|b| b.first_chunk())
            .map_or(0, |b| u64::from_le_bytes(*b))
    };
    while len < limit {
        let x = word(a + len) ^ word(b + len);
        if x != 0 {
            return limit.min(len + x.trailing_zeros() as usize / 8);
        }
        len += 8;
    }
    limit
}

pub struct MatchFinder {
    pub buffer: Vec<u8>,
    size: usize,
    keep_before: usize,
    pub read_pos: usize,
    /// How much of what is before `read_pos` is not encoded yet.
    pub read_ahead: usize,
    /// The search has to stop here, unless there is no more data.
    pub read_limit: usize,
    write_pos: usize,
    pub finishing: bool,

    /// Added to `read_pos` it gives what the tables have. 0 is no position.
    offset: u32,
    finder: Finder,
    hash: Vec<u32>,
    hash_mask: u32,
    /// Of the table for three bytes, if there is one for four as well.
    hash_3_size: usize,
    son: Vec<u32>,
    cyclic_pos: usize,
    cyclic_size: usize,
    depth: u32,
    pub nice_len: usize,
    pub matches: [Match; MATCH_LEN_MAX + 1],
}

impl MatchFinder {
    /// `total` is the size of the data, if it is known. Then there is a single call of `fill`.
    pub fn new(o: &Options, total: Option<usize>) -> Self {
        let Options {
            dict_size, finder, ..
        } = *o;
        let dict = dict_size as usize;
        // The size of a chunk has to fit, as it may have to be stored.
        let keep_before = (OPTS + dict).max(1 << 16);
        let reserve = dict / 2 + (OPTS + KEEP_AFTER) / 2 + (1 << 19);
        let size = total.unwrap_or(keep_before + reserve) + KEEP_AFTER;
        let is_tree = finder == Finder::Bt4;
        // liblzma always has the maximum. But most fields of the journal are so short that clearing the tables would take
        // longer than all the rest.
        let hash_3_size = total.map_or(HASH_3_SIZE_MAX, |n| {
            (2 * n).next_power_of_two().clamp(1 << 12, HASH_3_SIZE_MAX)
        });

        let mut hash_mask = (dict_size - 1) >> 1;
        hash_mask |= hash_mask >> 1;
        hash_mask |= hash_mask >> 2;
        hash_mask |= hash_mask >> 4;
        hash_mask |= hash_mask >> 8;
        hash_mask |= hash_3_size as u32 - 1;
        if hash_mask > 1 << 24 {
            hash_mask = if finder == Finder::Hc3 {
                (1 << 24) - 1
            } else {
                hash_mask >> 1
            };
        }
        let small_tables = if finder == Finder::Hc3 {
            HASH_2_SIZE
        } else {
            HASH_2_SIZE + hash_3_size
        };
        let depth = match (o.depth, is_tree) {
            (0, true) => 16 + o.nice_len as u32 / 2,
            (0, false) => 4 + o.nice_len as u32 / 4,
            (n, _) => n,
        };
        Self {
            // The kernel provides these three only as far as they are used.
            buffer: vec![0; size + EXTRA],
            hash: vec![0; small_tables + hash_mask as usize + 1],
            son: vec![0; (dict + 1) * if is_tree { 2 } else { 1 }],
            size,
            keep_before,
            read_pos: 0,
            read_ahead: 0,
            read_limit: 0,
            write_pos: 0,
            finishing: false,
            offset: dict_size + 1,
            finder,
            hash_mask,
            hash_3_size,
            cyclic_pos: 0,
            cyclic_size: dict + 1,
            depth,
            nice_len: o.nice_len,
            matches: [Match::default(); MATCH_LEN_MAX + 1],
        }
    }

    /// Takes as much of `input` as there is room for.
    pub fn fill(&mut self, input: &mut &[u8], finish: bool) {
        if self.read_pos >= self.size - KEEP_AFTER {
            // Positions keep their lowest bits, on which the encoding depends.
            let n = (self.read_pos - self.keep_before) & !15;
            self.buffer.copy_within(n..self.write_pos, 0);
            self.offset = self.offset.wrapping_add(n as u32);
            self.read_pos -= n;
            self.read_limit -= n;
            self.write_pos -= n;
        }
        let (part, rest) = input.split_at(input.len().min(self.size - self.write_pos));
        *input = rest;
        let end = self.write_pos + part.len();
        self.buffer[self.write_pos..end].copy_from_slice(part);
        self.buffer[end..end + EXTRA].fill(0);
        self.write_pos = end;
        if finish && input.is_empty() {
            self.finishing = true;
            self.read_limit = end;
        } else {
            self.read_limit = self.read_limit.max(end.saturating_sub(KEEP_AFTER));
        }
    }

    pub fn available(&self) -> usize {
        self.write_pos - self.read_pos
    }

    pub fn unencoded(&self) -> usize {
        self.available() + self.read_ahead
    }

    /// Of the next byte to encode.
    pub fn encode_pos(&self) -> usize {
        self.read_pos - self.read_ahead
    }

    /// Moves by one byte and returns the number of matches for it, which are in `matches` by their length, and the length
    /// of the last one.
    pub fn find(&mut self) -> (usize, usize) {
        let at = self.read_pos;
        self.read_ahead += 1;
        let limit = self.available().min(self.nice_len);
        let count = if limit < self.min_len() {
            self.read_pos += 1;
            0
        } else if self.finder == Finder::Hc3 {
            self.find_3(limit)
        } else {
            self.find_4(limit)
        };
        let Some(best) = count.checked_sub(1).map(|i| self.matches[i]) else {
            return (0, 0);
        };
        let mut len = best.len as usize;
        if len == self.nice_len {
            let limit = (self.write_pos - at).min(MATCH_LEN_MAX);
            len = match_len(&self.buffer, at, at - best.dist as usize - 1, len, limit);
        }
        (count, len)
    }

    pub fn skip(&mut self, n: usize) {
        self.read_ahead += n;
        for _ in 0..n {
            let limit = self.available().min(self.nice_len);
            if limit < self.min_len() {
                self.read_pos += 1;
                continue;
            }
            let pos = self.pos();
            let (hash_2, hash_3, hash) = self.hashes();
            self.hash[hash_2] = pos;
            if let Some(h) = hash_3 {
                self.hash[h] = pos;
            }
            let candidate = std::mem::replace(&mut self.hash[hash], pos);
            self.enter(candidate, limit);
        }
    }

    fn min_len(&self) -> usize {
        if self.finder == Finder::Hc3 { 3 } else { 4 }
    }

    fn pos(&self) -> u32 {
        self.offset.wrapping_add(self.read_pos as u32)
    }

    /// Where the tables have the last position with the same two, three and four bytes. Without the fourth byte the last
    /// one is for three.
    #[inline(always)]
    fn hashes(&self) -> (usize, Option<usize>, usize) {
        let next = self.buffer.get(self.read_pos..).unwrap_or_default();
        let [a, b, c, d] = next.first_chunk().copied().unwrap_or_default();
        let two = CRC32[0][usize::from(a)] ^ u32::from(b);
        let three = two ^ u32::from(c) << 8;
        let hash_2 = two as usize & (HASH_2_SIZE - 1);
        if self.finder == Finder::Hc3 {
            let hash = HASH_2_SIZE + (three & self.hash_mask) as usize;
            return (hash_2, None, hash);
        }
        let four = three ^ CRC32[0][usize::from(d)] << 5;
        (
            hash_2,
            Some(HASH_2_SIZE + (three as usize & (self.hash_3_size - 1))),
            HASH_2_SIZE + self.hash_3_size + (four & self.hash_mask) as usize,
        )
    }

    fn move_pos(&mut self) {
        self.cyclic_pos += 1;
        if self.cyclic_pos == self.cyclic_size {
            self.cyclic_pos = 0;
        }
        self.read_pos += 1;
        if self.pos() == u32::MAX {
            self.normalize();
        }
    }

    /// Makes the positions in the tables smaller before they overflow.
    #[cold]
    fn normalize(&mut self) {
        let n = u32::MAX - self.cyclic_size as u32;
        for x in self.hash.iter_mut().chain(&mut self.son) {
            *x = x.saturating_sub(n);
        }
        self.offset = self.offset.wrapping_sub(n);
    }

    /// Whether the `n` bytes that start `delta` bytes ago are in the window and equal to the next ones.
    fn is_match(&self, delta: u32, n: usize) -> bool {
        let at = self.read_pos;
        let from = at.wrapping_sub(delta as usize);
        (delta as usize) < self.cyclic_size
            && self.buffer[from..from + n] == self.buffer[at..at + n]
    }

    fn find_3(&mut self, limit: usize) -> usize {
        let pos = self.pos();
        let (hash_2, _, hash) = self.hashes();
        let delta = pos - std::mem::replace(&mut self.hash[hash_2], pos);
        let candidate = std::mem::replace(&mut self.hash[hash], pos);
        let mut count = 0;
        let mut best = 2;
        if self.is_match(delta, 2) {
            best = match_len(
                &self.buffer,
                self.read_pos,
                self.read_pos - delta as usize,
                best,
                limit,
            );
            self.matches[0] = Match {
                len: best as u32,
                dist: delta - 1,
            };
            count = 1;
            if best == limit {
                self.enter(candidate, limit);
                return count;
            }
        }
        self.search(candidate, limit, best, count)
    }

    fn find_4(&mut self, limit: usize) -> usize {
        let pos = self.pos();
        let (hash_2, hash_3, hash) = self.hashes();
        let mut delta = pos - std::mem::replace(&mut self.hash[hash_2], pos);
        let delta_3 = hash_3.map_or(u32::MAX, |h| {
            pos - std::mem::replace(&mut self.hash[h], pos)
        });
        let candidate = std::mem::replace(&mut self.hash[hash], pos);
        let mut count = 0;
        let mut best = 1;
        if self.is_match(delta, 2) {
            best = 2;
            self.matches[0] = Match {
                len: 2,
                dist: delta - 1,
            };
            count = 1;
        }
        if delta != delta_3 && self.is_match(delta_3, 3) {
            best = 3;
            self.matches[count].dist = delta_3 - 1;
            count += 1;
            delta = delta_3;
        }
        if count > 0 {
            best = match_len(
                &self.buffer,
                self.read_pos,
                self.read_pos - delta as usize,
                best,
                limit,
            );
            self.matches[count - 1].len = best as u32;
            if best == limit {
                self.enter(candidate, limit);
                return count;
            }
        }
        self.search(candidate, limit, best.max(3), count)
    }

    /// Adds the current position without a search.
    #[inline(always)]
    fn enter(&mut self, candidate: u32, limit: usize) {
        if self.finder == Finder::Bt4 {
            self.tree::<false>(candidate, limit, 0, 0);
        } else {
            self.son[self.cyclic_pos] = candidate;
        }
        self.move_pos();
    }

    #[inline(always)]
    fn search(&mut self, candidate: u32, limit: usize, best: usize, count: usize) -> usize {
        let count = if self.finder == Finder::Bt4 {
            self.tree::<true>(candidate, limit, best, count)
        } else {
            self.chain(candidate, limit, best, count)
        };
        self.move_pos();
        count
    }

    fn chain(
        &mut self,
        mut candidate: u32,
        limit: usize,
        mut best: usize,
        mut count: usize,
    ) -> usize {
        let pos = self.pos();
        let at = self.read_pos;
        self.son[self.cyclic_pos] = candidate;
        for _ in 0..self.depth {
            let delta = (pos - candidate) as usize;
            if delta >= self.cyclic_size {
                break;
            }
            let from = at - delta;
            candidate = self.son[if delta > self.cyclic_pos {
                self.cyclic_pos + self.cyclic_size - delta
            } else {
                self.cyclic_pos - delta
            }];
            if self.buffer[from + best] == self.buffer[at + best]
                && self.buffer[from] == self.buffer[at]
            {
                let len = match_len(&self.buffer, at, from, 1, limit);
                if len > best {
                    best = len;
                    self.matches[count] = Match {
                        len: len as u32,
                        dist: delta as u32 - 1,
                    };
                    count += 1;
                    if len == limit {
                        break;
                    }
                }
            }
        }
        count
    }

    /// Makes the current position the root of the tree. Each pair in `son` has the positions whose data sorts before and
    /// those whose data sorts after that of its own.
    fn tree<const SEARCH: bool>(
        &mut self,
        mut candidate: u32,
        limit: usize,
        mut best: usize,
        mut count: usize,
    ) -> usize {
        let pos = self.pos();
        let at = self.read_pos;
        let buffer = &self.buffer[..];
        let son = &mut self.son[..];
        let mut before = self.cyclic_pos * 2;
        let mut after = before + 1;
        let (mut len_before, mut len_after) = (0, 0);
        for _ in 0..self.depth {
            let delta = (pos - candidate) as usize;
            if delta >= self.cyclic_size {
                break;
            }
            let pair = 2 * if delta > self.cyclic_pos {
                self.cyclic_pos + self.cyclic_size - delta
            } else {
                self.cyclic_pos - delta
            };
            let from = at - delta;
            let mut len = len_before.min(len_after);
            if buffer[from + len] == buffer[at + len] {
                len = match_len(buffer, at, from, len + 1, limit);
                if SEARCH && len > best {
                    best = len;
                    self.matches[count] = Match {
                        len: len as u32,
                        dist: delta as u32 - 1,
                    };
                    count += 1;
                }
                if len == limit {
                    son[before] = son[pair];
                    son[after] = son[pair + 1];
                    return count;
                }
            }
            if buffer[from + len] < buffer[at + len] {
                son[before] = candidate;
                before = pair + 1;
                candidate = son[before];
                len_before = len;
            } else {
                son[after] = candidate;
                after = pair;
                candidate = son[after];
                len_after = len;
            }
        }
        son[before] = 0;
        son[after] = 0;
        count
    }

    /// The length of a match with what is `dist` + 1 bytes before `at`, 0 if it is not long enough for one.
    #[inline(always)]
    pub fn rep_len(&self, at: usize, dist: u32, limit: usize) -> usize {
        let from = at - dist as usize - 1;
        if self.buffer[at] != self.buffer[from] || self.buffer[at + 1] != self.buffer[from + 1] {
            return 0;
        }
        match_len(&self.buffer, at, from, MATCH_LEN_MIN, limit)
    }
}
