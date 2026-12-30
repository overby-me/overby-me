//! LZ4 that takes its time: `LZ4HC_compress_hashChain()` of `lib/lz4hc.c` in LZ4 1.10.0 (BSD-2-Clause, see
//! `LICENSE-lz4`). With the same level the output is the same.

use crate::match_len;

const MIN_MATCH: usize = 4;
/// The end of a block consists of at least that many literals.
const LAST_LITERALS: usize = 5;
/// No match starts in the last bytes of a block.
const MF_LIMIT: usize = 12;
const DISTANCE_MAX: u32 = 0xFFFF;
/// A match of this length needs no more than its token.
const SHORT_MATCH: usize = 18;
/// The position of the first byte. 0 is none.
const FIRST: u32 = DISTANCE_MAX + 1;
const HASH_LOG: u32 = 15;

/// How many places are looked at. Of the others in the library 1 and 2 save half as much, and those from 9 on nothing more.
fn attempts(level: i32) -> usize {
    1 << (level.clamp(3, 8) - 1)
}

#[derive(Clone, Copy, Default)]
struct Match {
    start: usize,
    len: usize,
    distance: u16,
}

impl Match {
    fn end(&self) -> usize {
        self.start + self.len
    }

    /// Leaves out the beginning.
    fn cut(&mut self, n: usize) {
        self.start += n;
        self.len = self.len.saturating_sub(n);
    }
}

struct Finder<'a> {
    buf: &'a [u8],
    attempts: usize,
    /// The last place with a hash, and how far it is from each place to the one before with the same hash.
    last: Vec<u32>,
    chain: Vec<u16>,
    /// Those before this one are remembered.
    next: usize,
}

fn read_32(buf: &[u8], at: usize) -> u32 {
    let b = buf.get(at..).and_then(|b| b.first_chunk());
    b.map_or(0, |b| u32::from_le_bytes(*b))
}

fn hash(word: u32) -> usize {
    (word.wrapping_mul(2_654_435_761) >> (32 - HASH_LOG)) as usize
}

impl Finder<'_> {
    /// A match that has `at` in it, does not start before `low`, and is longer than `len`. Without one that is what comes back.
    fn find(&mut self, at: usize, low: usize, len: usize) -> Match {
        let buf = self.buf;
        for i in self.next..at {
            let last = &mut self.last[hash(read_32(buf, i))];
            let position = i as u32 + FIRST;
            self.chain[usize::from(i as u16)] = (position - *last).min(DISTANCE_MAX) as u16;
            *last = position;
        }
        self.next = at;

        let word = read_32(buf, at);
        let position = at as u32 + FIRST;
        let lowest = FIRST.max(position - DISTANCE_MAX);
        let limit = buf.len() - LAST_LITERALS - at;
        let mut best = Match {
            start: at,
            len,
            distance: 0,
        };
        let mut place = self.last[hash(word)];
        for _ in 0..self.attempts {
            if place < lowest {
                break;
            }
            let from = (place - FIRST) as usize;
            // It has to have these two bytes to be longer.
            let i = low + best.len - 1;
            if buf[i..i + 2] == buf[from + i - at..from + i - at + 2] && read_32(buf, from) == word
            {
                let before = buf[low..at].iter().rev().zip(buf[..from].iter().rev());
                let back = before.take_while(|(a, b)| a == b).count();
                let len = back + match_len(buf, at, from, MIN_MATCH, limit);
                if len > best.len {
                    best = Match {
                        start: at - back,
                        len,
                        distance: (at - from) as u16,
                    };
                }
            }
            place -= u32::from(self.chain[usize::from(from as u16)]);
        }
        best
    }

    /// One that begins in the last `n` bytes of `m` or before, and is longer. Without one it has the same length or none.
    fn find_longer(&mut self, m: Match, n: usize) -> Match {
        if m.end() + MF_LIMIT <= self.buf.len() {
            self.find(m.end() - n, m.start, m.len)
        } else {
            Match::default()
        }
    }
}

/// A number from 15 on, of which the token has the first 15
fn put_length(out: &mut Vec<u8>, n: usize) {
    if let Some(n) = n.checked_sub(15) {
        out.resize(out.len() + n / 255, 255);
        out.push((n % 255) as u8);
    }
}

struct Block<'a> {
    buf: &'a [u8],
    out: &'a mut Vec<u8>,
    /// What comes before this is in `out`.
    done: usize,
}

impl Block<'_> {
    fn put(&mut self, m: Match) {
        let literals = &self.buf[self.done..m.start];
        let len = m.len - MIN_MATCH;
        self.out
            .push((literals.len().min(15) << 4 | len.min(15)) as u8);
        put_length(self.out, literals.len());
        self.out.extend_from_slice(literals);
        self.out.extend_from_slice(&m.distance.to_le_bytes());
        put_length(self.out, len);
        self.done = m.end();
    }

    fn end(self) {
        let literals = &self.buf[self.done..];
        self.out.push((literals.len().min(15) << 4) as u8);
        put_length(self.out, literals.len());
        self.out.extend_from_slice(literals);
    }
}

/// Appends the block. Where matches overlap it chooses those that together save the most.
pub fn compress(buf: &[u8], level: i32, out: &mut Vec<u8>) {
    let mut block = Block { buf, out, done: 0 };
    let Some(limit) = buf.len().checked_sub(MF_LIMIT).filter(|n| *n > 0) else {
        return block.end();
    };
    let mut finder = Finder {
        buf,
        attempts: attempts(level),
        last: vec![0; 1 << HASH_LOG],
        chain: vec![0; FIRST as usize],
        next: 0,
    };
    // How much of the first one is used if the second one starts within it
    let share = |one: Match, two: Match| {
        let len = one.len.min(SHORT_MATCH);
        len.min(two.end() - MIN_MATCH - one.start)
    };

    let mut at = 0;
    'next: while at <= limit {
        let mut one = finder.find(at, at, MIN_MATCH - 1);
        if one.len < MIN_MATCH {
            at += 1;
            continue;
        }
        let mut zero = one;
        'two: loop {
            let mut two = finder.find_longer(one, 2);
            if two.len <= one.len {
                block.put(one);
                at = one.end();
                continue 'next;
            }
            if zero.start < one.start && two.start < one.start + zero.len {
                one = zero;
            }
            if two.start - one.start < 3 {
                one = two;
                continue;
            }
            loop {
                let distance = two.start - one.start;
                if distance < SHORT_MATCH {
                    two.cut(share(one, two).saturating_sub(distance));
                }
                let three = finder.find_longer(two, 3);
                if three.len <= two.len {
                    one.len = one.len.min(two.start - one.start);
                    block.put(one);
                    block.put(two);
                    at = two.end();
                    continue 'next;
                }
                if three.start < one.end() {
                    two = three;
                    continue;
                }
                if three.start < one.end() + 3 {
                    // There is no room for the second one between the others.
                    two.cut(one.end().saturating_sub(two.start));
                    if two.len < MIN_MATCH {
                        two = three;
                    }
                    block.put(one);
                    (one, zero) = (three, two);
                    continue 'two;
                }
                let distance = two.start - one.start;
                if distance < one.len {
                    one.len = if distance < SHORT_MATCH {
                        let len = share(one, two);
                        two.cut(len.saturating_sub(distance));
                        len
                    } else {
                        distance
                    };
                }
                block.put(one);
                (one, two) = (two, three);
            }
        }
    }
    block.end();
}
