//! The encoders of LZMA and LZMA2, from `lzma2_encoder.c`, `lzma_encoder*.c` and `src/liblzma/rangecoder` of liblzma 5.8.4 (0BSD,
//! by Igor Pavlov and Lasse Collin). With the same options the output is the same.

use std::ops::Range;

use super::super::match_len;
use super::lzma::{
    ALIGN_BITS, ALIGN_SIZE, DIST_MODEL_END, DIST_MODEL_START, DIST_SLOTS, DIST_STATES,
    FULL_DISTANCES, LEN_LOW_SYMBOLS, LEN_MID_SYMBOLS, LEN_SYMBOLS, LenProbs, MATCH_LEN_MAX,
    MATCH_LEN_MIN, POS_STATES_MAX, Probs, State, TOP_VALUE, dist_state,
};
use super::match_finder::{Finder, Match, MatchFinder, OPTS, Options};

const CHUNK_MAX: usize = 1 << 16;
/// Another symbol may not fit into a chunk of this size.
const CHUNK_FULL: usize = CHUNK_MAX - (OPTS + 1);
const UNCOMPRESSED_MAX: usize = 1 << 21;
/// lc = 3, lp = 0, pb = 2, which all presets have.
const LC: u32 = 3;
const POS_STATES: usize = 4;
const PROPS: u8 = 2 * 45 + 3;

impl Options {
    /// `level` is from 0 to 9.
    pub const fn preset(level: usize) -> Option<Self> {
        if level > 9 {
            return None;
        }
        let log = [18, 20, 21, 22, 22, 23, 23, 24, 25, 26][level];
        let fast = level <= 3;
        Some(Self {
            dict_size: 1 << log,
            fast,
            finder: match level {
                0 => Finder::Hc3,
                1..=3 => Finder::Hc4,
                _ => Finder::Bt4,
            },
            nice_len: [128, 128, 273, 273, 16, 32, 64, 64, 64, 64][level],
            depth: if fast { [4, 8, 24, 48][level] } else { 0 },
        })
    }
}

/// The price of a bit in sixteenths of a bit, by its probability.
const PRICES: [u8; 128] = {
    let mut prices = [0; 128];
    let mut i = 0;
    while i < 128 {
        let mut w = i as u32 * 16 + 8;
        let mut bits = 0;
        let mut j = 0;
        while j < 4 {
            w *= w;
            bits <<= 1;
            while w >= 1 << 16 {
                w >>= 1;
                bits += 1;
            }
            j += 1;
        }
        prices[i] = ((11 << 4) - 15 - bits) as u8;
        i += 1;
    }
    prices
};

const INFINITY: u32 = 1 << 30;

#[inline(always)]
fn price(prob: u16, bit: bool) -> u32 {
    let p = if bit { prob ^ 2047 } else { prob };
    u32::from(PRICES[usize::from(p >> 4) & 127])
}

fn tree_price(probs: &[u16], bits: u32, symbol: usize) -> u32 {
    let mut n = 0;
    let mut symbol = symbol + (1 << bits);
    while symbol != 1 {
        let bit = symbol & 1 != 0;
        symbol >>= 1;
        n += price(probs[symbol], bit);
    }
    n
}

fn reverse_tree_price(probs: &[u16], bits: u32, symbol: usize) -> u32 {
    let mut n = 0;
    let mut node = 1;
    for i in 0..bits {
        let bit = symbol >> i & 1;
        n += price(probs[node], bit != 0);
        node = node << 1 | bit;
    }
    n
}

fn dist_slot(dist: u32) -> usize {
    if dist < DIST_MODEL_START as u32 {
        return dist as usize;
    }
    let high = dist.ilog2();
    (2 * high + (dist >> (high - 1) & 1)) as usize
}

struct RangeEncoder {
    low: u64,
    /// The bytes that wait for a carry: `cache`, and 0xFF for all others.
    cache_size: usize,
    cache: u8,
    range: u32,
    out: Vec<u8>,
}

impl RangeEncoder {
    fn new() -> Self {
        Self {
            low: 0,
            cache_size: 1,
            cache: 0,
            range: u32::MAX,
            out: Vec::with_capacity(CHUNK_MAX),
        }
    }

    fn shift_low(&mut self) {
        let carry = (self.low >> 32) as u8;
        if (self.low as u32) < 0xFF00_0000 || carry != 0 {
            self.out.push(self.cache.wrapping_add(carry));
            for _ in 1..self.cache_size {
                self.out.push(0xFFu8.wrapping_add(carry));
            }
            self.cache_size = 0;
            self.cache = (self.low >> 24) as u8;
        }
        self.cache_size += 1;
        self.low = (self.low & 0x00FF_FFFF) << 8;
    }

    #[inline(always)]
    fn normalize(&mut self) {
        if self.range < TOP_VALUE {
            self.shift_low();
            self.range <<= 8;
        }
    }

    #[inline(always)]
    fn bit(&mut self, prob: &mut u16, bit: bool) {
        self.normalize();
        let p = u32::from(*prob);
        let bound = (self.range >> 11) * p;
        if bit {
            self.low += u64::from(bound);
            self.range -= bound;
            *prob = (p - (p >> 5)) as u16;
        } else {
            self.range = bound;
            *prob = (p + ((2048 - p) >> 5)) as u16;
        }
    }

    fn tree(&mut self, probs: &mut [u16], bits: u32, symbol: usize) {
        let mut node = 1;
        for i in (0..bits).rev() {
            let bit = symbol >> i & 1;
            self.bit(&mut probs[node], bit != 0);
            node = node << 1 | bit;
        }
    }

    fn reverse_tree(&mut self, probs: &mut [u16], bits: u32, symbol: usize) {
        let mut node = 1;
        for i in 0..bits {
            let bit = symbol >> i & 1;
            self.bit(&mut probs[node], bit != 0);
            node = node << 1 | bit;
        }
    }

    fn direct(&mut self, value: u32, bits: u32) {
        for i in (0..bits).rev() {
            self.normalize();
            self.range >>= 1;
            if value >> i & 1 != 0 {
                self.low += u64::from(self.range);
            }
        }
    }

    fn length(&mut self, probs: &mut LenProbs, pos_state: usize, len: usize) {
        let n = len - MATCH_LEN_MIN;
        self.bit(&mut probs.choice, n >= LEN_LOW_SYMBOLS);
        let Some(n) = n.checked_sub(LEN_LOW_SYMBOLS) else {
            return self.tree(&mut probs.low[pos_state], 3, n);
        };
        self.bit(&mut probs.choice2, n >= LEN_MID_SYMBOLS);
        match n.checked_sub(LEN_MID_SYMBOLS) {
            None => self.tree(&mut probs.mid[pos_state], 3, n),
            Some(n) => self.tree(&mut probs.high, 8, n),
        }
    }

    /// What `out` will have if it ends here.
    fn size(&self) -> usize {
        self.out.len() + self.cache_size + 4
    }

    /// Returns the output and starts anew.
    fn finish(&mut self) -> Vec<u8> {
        self.normalize();
        for _ in 0..5 {
            self.shift_low();
        }
        std::mem::replace(self, Self::new()).out
    }
}

struct LenPrices {
    prices: [[u32; LEN_SYMBOLS]; POS_STATES_MAX],
    /// When these are outdated.
    counters: [usize; POS_STATES_MAX],
    count: usize,
}

impl LenPrices {
    fn new(nice_len: usize) -> Self {
        Self {
            prices: [[0; LEN_SYMBOLS]; POS_STATES_MAX],
            counters: [0; POS_STATES_MAX],
            count: nice_len + 1 - MATCH_LEN_MIN,
        }
    }

    fn update(&mut self, probs: &LenProbs, pos_state: usize) {
        self.counters[pos_state] = self.count;
        let low = price(probs.choice, false);
        let not_low = price(probs.choice, true);
        let mid = not_low + price(probs.choice2, false);
        let high = not_low + price(probs.choice2, true);
        for (i, p) in self.prices[pos_state][..self.count].iter_mut().enumerate() {
            *p = match i {
                0..8 => low + tree_price(&probs.low[pos_state], 3, i),
                8..16 => mid + tree_price(&probs.mid[pos_state], 3, i - 8),
                _ => high + tree_price(&probs.high, 8, i - 16),
            };
        }
    }

    /// Has to be called before the length is encoded, or the output differs from that of liblzma.
    fn count_down(&mut self, probs: &LenProbs, pos_state: usize) {
        self.counters[pos_state] -= 1;
        if self.counters[pos_state] == 0 {
            self.update(probs, pos_state);
        }
    }

    fn get(&self, len: usize, pos_state: usize) -> u32 {
        self.prices[pos_state][len - MATCH_LEN_MIN]
    }
}

/// What to encode next.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Symbol {
    #[default]
    Literal,
    /// A match with one of the last four distances. Those with the last one can be a single byte.
    Rep(u8),
    /// A match with this distance, less one.
    Match(u32),
}

/// The cheapest way found so far to get to a position.
#[derive(Clone, Copy, Default)]
struct Optimal {
    state: State,
    reps: [u32; 4],
    price: u32,
    /// Where the last symbol starts, and what it is.
    prev: u32,
    symbol: Symbol,
    /// Whether there is a literal before that symbol, which starts at `prev` - 1 then, and before that possibly another
    /// symbol that starts there.
    literal_before: bool,
    before: Option<(u32, Symbol)>,
}

struct Prices {
    match_len: LenPrices,
    rep_len: LenPrices,
    dist_slot: [[u32; DIST_SLOTS]; DIST_STATES],
    dist: [[u32; FULL_DISTANCES]; DIST_STATES],
    slots: usize,
    align: [u32; ALIGN_SIZE],
    /// Matches since the prices were computed, and those with low bits.
    match_count: u32,
    align_count: u32,
    opts: Vec<Optimal>,
    end: usize,
    current: usize,
}

impl Prices {
    fn new(o: &Options) -> Box<Self> {
        Box::new(Self {
            match_len: LenPrices::new(o.nice_len),
            rep_len: LenPrices::new(o.nice_len),
            dist_slot: [[0; DIST_SLOTS]; DIST_STATES],
            dist: [[0; FULL_DISTANCES]; DIST_STATES],
            slots: 2 * o.dict_size.next_power_of_two().ilog2() as usize,
            align: [0; ALIGN_SIZE],
            match_count: 0,
            align_count: 0,
            opts: vec![Optimal::default(); OPTS],
            end: 0,
            current: 0,
        })
    }

    fn reset(&mut self, probs: &Probs) {
        for pos_state in 0..POS_STATES {
            self.match_len.update(&probs.match_len, pos_state);
            self.rep_len.update(&probs.rep_len, pos_state);
        }
        self.match_count = u32::MAX / 2;
        self.align_count = u32::MAX / 2;
        self.end = 0;
        self.current = 0;
    }

    fn update(&mut self, probs: &Probs) {
        if self.match_count >= 1 << 7 {
            self.match_count = 0;
            for state in 0..DIST_STATES {
                for slot in 0..self.slots {
                    let direct = if slot >= DIST_MODEL_END {
                        (slot as u32 / 2 - 1 - ALIGN_BITS) << 4
                    } else {
                        0
                    };
                    self.dist_slot[state][slot] =
                        direct + tree_price(&probs.dist_slot[state], 6, slot);
                }
                self.dist[state][..DIST_MODEL_START]
                    .copy_from_slice(&self.dist_slot[state][..DIST_MODEL_START]);
            }
            for dist in DIST_MODEL_START..FULL_DISTANCES {
                let slot = dist_slot(dist as u32);
                let bits = slot as u32 / 2 - 1;
                let base = (2 | slot & 1) << bits;
                let n = reverse_tree_price(&probs.dist_special[base - slot..], bits, dist - base);
                for state in 0..DIST_STATES {
                    self.dist[state][dist] = n + self.dist_slot[state][slot];
                }
            }
        }
        if self.align_count >= ALIGN_SIZE as u32 {
            self.align_count = 0;
            for (i, p) in self.align.iter_mut().enumerate() {
                *p = reverse_tree_price(&probs.dist_align, ALIGN_BITS, i);
            }
        }
    }

    #[inline(always)]
    fn of_match(&self, dist: u32, len: usize, pos_state: usize) -> u32 {
        let state = dist_state(len);
        let of_dist = match self.dist[state].get(dist as usize) {
            Some(p) => *p,
            None => self.dist_slot[state][dist_slot(dist)] + self.align[dist as usize % ALIGN_SIZE],
        };
        of_dist + self.match_len.get(len, pos_state)
    }

    /// Adds the positions up to `new`, to which no way is known yet, and returns the last one.
    fn extend(&mut self, end: usize, new: usize) -> usize {
        for o in self.opts.iter_mut().take(new + 1).skip(end + 1) {
            o.price = INFINITY;
        }
        end.max(new)
    }

    #[inline(always)]
    fn set(&mut self, at: usize, price: u32, prev: usize, symbol: Symbol) {
        let o = &mut self.opts[at];
        o.price = price;
        o.prev = prev as u32;
        o.symbol = symbol;
        o.literal_before = false;
    }

    #[inline(always)]
    fn offer(&mut self, at: usize, price: u32, prev: usize, symbol: Symbol) {
        if price < self.opts[at].price {
            self.set(at, price, prev, symbol);
        }
    }

    /// Turns the way to `at` around, so that each symbol says where the next one starts, and returns the first one.
    fn backward(&mut self, mut at: usize) -> (Symbol, usize) {
        self.end = at;
        let mut prev = self.opts[at].prev as usize;
        let mut symbol = self.opts[at].symbol;
        loop {
            let o = self.opts[at];
            if o.literal_before {
                let literal = &mut self.opts[prev];
                literal.symbol = Symbol::Literal;
                literal.literal_before = false;
                literal.prev = prev as u32 - 1;
                if let Some((start, symbol)) = o.before {
                    let first = &mut self.opts[prev - 1];
                    first.literal_before = false;
                    first.prev = start;
                    first.symbol = symbol;
                }
            }
            let o = &mut self.opts[prev];
            let next = (o.prev as usize, o.symbol);
            o.symbol = symbol;
            o.prev = at as u32;
            at = prev;
            (prev, symbol) = next;
            if at == 0 {
                break;
            }
        }
        self.current = self.opts[0].prev as usize;
        (self.opts[0].symbol, self.current)
    }
}

/// What the ways that go on from a position have in common.
struct Here<'a> {
    probs: &'a Probs,
    buffer: &'a [u8],
    /// In the buffer.
    at: usize,
    /// In the array.
    cur: usize,
    /// In the data.
    position: usize,
    nice_len: usize,
    /// How many bytes there are, at most as many as the array has room for.
    available: usize,
    state: State,
    reps: [u32; 4],
    match_price: u32,
    rep_match_price: u32,
}

impl Here<'_> {
    fn is_match_price(&self, state: State, position: usize, is_match: bool) -> u32 {
        price(
            self.probs.is_match[state.index()][position % POS_STATES],
            is_match,
        )
    }

    /// Of the byte at `at`, if `from` would have come if the last match had gone on.
    fn literal_price(&self, at: usize, from: Option<usize>) -> u32 {
        let byte = self.buffer[at];
        let probs = &self.probs.literal[usize::from(self.buffer[at - 1] >> (8 - LC))];
        let Some(from) = from else {
            return tree_price(probs, 8, usize::from(byte));
        };
        let mut n = 0;
        each_matched_bit(byte, self.buffer[from], |i, bit| n += price(probs[i], bit));
        n
    }

    fn short_rep_price(&self) -> u32 {
        let state = self.state.index();
        price(self.probs.is_rep0[state], false)
            + price(
                self.probs.is_rep0_long[state][self.position % POS_STATES],
                false,
            )
    }

    /// Of a repetition of the distance `rep`, without its length.
    fn rep_price(&self, rep: usize, state: State, pos_state: usize) -> u32 {
        let state = state.index();
        let probs = self.probs;
        if rep == 0 {
            return price(probs.is_rep0[state], false)
                + price(probs.is_rep0_long[state][pos_state], true);
        }
        let n = price(probs.is_rep0[state], true) + price(probs.is_rep1[state], rep != 1);
        if rep == 1 {
            n
        } else {
            n + price(probs.is_rep2[state], rep != 2)
        }
    }
}

impl Prices {
    /// The state and the last distances after the best way to `cur`.
    fn arrive(&self, cur: usize) -> (State, [u32; 4]) {
        let go = |from: usize, symbol: Symbol, single: bool| {
            let Optimal { state, reps, .. } = self.opts[from];
            match symbol {
                Symbol::Literal => (state.literal(), reps),
                Symbol::Rep(0) if single => (state.short_rep(), reps),
                Symbol::Rep(n) => {
                    let mut reps = reps;
                    reps[..=usize::from(n)].rotate_right(1);
                    (state.long_rep(), reps)
                }
                Symbol::Match(dist) => (state.match_(), [dist, reps[0], reps[1], reps[2]]),
            }
        };
        let o = &self.opts[cur];
        let prev = o.prev as usize;
        if !o.literal_before {
            return go(prev, o.symbol, prev + 1 == cur);
        }
        let (state, reps) = match o.before {
            Some((start, symbol)) => {
                let (state, reps) = go(start as usize, symbol, false);
                (state.literal(), reps)
            }
            None => go(prev - 1, Symbol::Literal, true),
        };
        (state.long_rep(), reps)
    }

    /// Looks at all ways that go on from `here.cur`, where the matches of `mf` are for. `end` is the furthest position
    /// that has a way to it, and so is the result.
    fn step(
        &mut self,
        here: &Here<'_>,
        mf: &MatchFinder,
        found: (usize, usize),
        end: usize,
    ) -> usize {
        let Here { at, cur, .. } = *here;
        let next = cur + 1;
        let from = at - here.reps[0] as usize - 1;
        let is_same = here.buffer[at] == here.buffer[from];
        let literal_price = self.opts[cur].price
            + here.is_match_price(here.state, here.position, false)
            + here.literal_price(at, (!here.state.after_literal()).then_some(from));
        let mut is_single = literal_price < self.opts[next].price;
        self.offer(next, literal_price, cur, Symbol::Literal);
        if is_same
            && !(self.opts[next].prev < cur as u32 && self.opts[next].symbol == Symbol::Rep(0))
        {
            let price = here.rep_match_price + here.short_rep_price();
            if price <= self.opts[next].price {
                self.set(next, price, cur, Symbol::Rep(0));
                is_single = true;
            }
        }
        if here.available < 2 {
            return end;
        }

        let mut end = end;
        if !is_single && !is_same {
            end = self.literal_and_rep(here, 0, from, here.state, literal_price, None, end);
        }
        let limit = here.available.min(here.nice_len);
        let pos_state = here.position % POS_STATES;
        let mut first_len = MATCH_LEN_MIN;
        for (rep, dist) in here.reps.into_iter().enumerate() {
            let len = mf.rep_len(at, dist, limit);
            if len == 0 {
                continue;
            }
            end = self.extend(end, cur + len);
            let price = here.rep_match_price + here.rep_price(rep, here.state, pos_state);
            let symbol = Symbol::Rep(rep as u8);
            for len in MATCH_LEN_MIN..=len {
                self.offer(
                    cur + len,
                    price + self.rep_len.get(len, pos_state),
                    cur,
                    symbol,
                );
            }
            if rep == 0 {
                first_len = len + 1;
            }
            let price = price + self.rep_len.get(len, pos_state);
            let from = at - dist as usize - 1;
            end = self.literal_and_rep(
                here,
                len,
                from,
                here.state.long_rep(),
                price,
                Some(symbol),
                end,
            );
        }
        let last_len = found.1.min(limit);
        if last_len >= first_len {
            end = self.extend(end, cur + last_len);
            end = self.matches(here, &mf.matches[..found.0], first_len..last_len + 1, end);
        }
        end
    }

    fn matches(
        &mut self,
        here: &Here<'_>,
        matches: &[Match],
        lens: Range<usize>,
        mut end: usize,
    ) -> usize {
        let pos_state = here.position % POS_STATES;
        let price = here.match_price + price(here.probs.is_rep[here.state.index()], false);
        let mut i = 0;
        for len in lens.clone() {
            while (matches[i].len as usize) < len {
                i += 1;
            }
            let dist = matches[i].dist;
            let price = price + self.of_match(dist, len, pos_state);
            let symbol = Symbol::Match(dist);
            self.offer(here.cur + len, price, here.cur, symbol);
            if len == matches[i].len as usize || len + 1 == lens.end {
                let from = here.at - dist as usize - 1;
                end = self.literal_and_rep(
                    here,
                    len,
                    from,
                    here.state.match_(),
                    price,
                    Some(symbol),
                    end,
                );
            }
        }
        end
    }

    /// Tries to go on with a literal and a repetition of the last distance after `len` bytes, which cost `price` and are
    /// `before`. Without these the literal is part of it. `from` is where `here.at` is repeated from.
    #[expect(clippy::too_many_arguments, reason = "three calls with different ones")]
    fn literal_and_rep(
        &mut self,
        here: &Here<'_>,
        len: usize,
        from: usize,
        state: State,
        price_before: u32,
        before: Option<Symbol>,
        end: usize,
    ) -> usize {
        let start = len + 1;
        let limit = here.available.min(start + here.nice_len);
        if start >= limit {
            return end;
        }
        let rep_len = match_len(here.buffer, here.at, from, start, limit) - start;
        if rep_len < MATCH_LEN_MIN {
            return end;
        }
        let literal_price = if before.is_some() {
            here.is_match_price(state, here.position + len, false)
                + here.literal_price(here.at + len, Some(from + len))
        } else {
            0
        };
        let state = state.literal();
        let position = here.position + start;
        let pos_state = position % POS_STATES;
        let total = price_before
            + literal_price
            + here.is_match_price(state, position, true)
            + price(here.probs.is_rep[state.index()], true)
            + here.rep_price(0, state, pos_state)
            + self.rep_len.get(rep_len, pos_state);
        let prev = here.cur + start;
        let at = prev + rep_len;
        let end = self.extend(end, at);
        if total < self.opts[at].price {
            self.set(at, total, prev, Symbol::Rep(0));
            self.opts[at].literal_before = true;
            self.opts[at].before = before.map(|s| (here.cur as u32, s));
        }
        end
    }
}

struct Lzma {
    rc: RangeEncoder,
    probs: Box<Probs>,
    state: State,
    reps: [u32; 4],
    /// The number of matches for the byte after the current one, and the length of the longest.
    found: (usize, usize),
    started: bool,
    /// Of the next byte.
    position: usize,
    /// Only for optimal parsing.
    prices: Option<Box<Prices>>,
}

impl Lzma {
    fn new(o: &Options) -> Self {
        let mut this = Self {
            rc: RangeEncoder::new(),
            probs: Probs::new(),
            state: State::default(),
            reps: [0; 4],
            found: (0, 0),
            started: false,
            position: 0,
            prices: (!o.fast).then(|| Prices::new(o)),
        };
        this.reset();
        this
    }

    fn reset(&mut self) {
        self.probs = Probs::new();
        self.state = State::default();
        self.reps = [0; 4];
        if let Some(p) = &mut self.prices {
            p.reset(&self.probs);
        }
    }

    /// Goes on until there is too little data for the match finder, which gives false, or until the output reaches `max_size`
    /// or the position in the buffer `limit`.
    fn encode(&mut self, mf: &mut MatchFinder, limit: usize, max_size: usize) -> bool {
        if !self.started {
            if mf.read_pos >= mf.read_limit {
                return false;
            }
            mf.skip(1);
            mf.read_ahead = 0;
            self.rc.bit(&mut self.probs.is_match[0][0], false);
            let byte = usize::from(mf.buffer[0]);
            self.rc.tree(&mut self.probs.literal[0], 8, byte);
            self.position = 1;
            self.started = true;
        }
        while mf.encode_pos() < limit && self.rc.size() < max_size {
            if mf.read_pos >= mf.read_limit {
                if !mf.finishing {
                    return false;
                }
                if mf.read_ahead == 0 {
                    break;
                }
            }
            let (symbol, len) = match &mut self.prices {
                None => self.parse_fast(mf),
                Some(p) if p.end != p.current => {
                    let o = &p.opts[p.current];
                    let next = o.prev as usize;
                    let len = next - p.current;
                    p.current = next;
                    (o.symbol, len)
                }
                Some(p) => {
                    if mf.read_ahead == 0 {
                        p.update(&self.probs);
                    }
                    self.parse_optimal(mf)
                }
            };
            self.encode_symbol(mf, symbol, len);
            mf.read_ahead -= len;
            self.position += len;
        }
        true
    }

    fn encode_symbol(&mut self, mf: &MatchFinder, symbol: Symbol, len: usize) {
        let pos_state = self.position % POS_STATES;
        let state = self.state.index();
        let rc = &mut self.rc;
        let probs = &mut *self.probs;
        rc.bit(
            &mut probs.is_match[state][pos_state],
            symbol != Symbol::Literal,
        );
        match symbol {
            Symbol::Literal => self.encode_literal(mf),
            Symbol::Match(dist) => {
                rc.bit(&mut probs.is_rep[state], false);
                self.state = self.state.match_();
                if let Some(p) = &mut self.prices {
                    p.match_len.count_down(&probs.match_len, pos_state);
                    p.match_count += 1;
                }
                rc.length(&mut probs.match_len, pos_state, len);
                self.encode_distance(dist, len);
                let [a, b, c, _] = self.reps;
                self.reps = [dist, a, b, c];
            }
            Symbol::Rep(n) => {
                rc.bit(&mut probs.is_rep[state], true);
                rc.bit(&mut probs.is_rep0[state], n != 0);
                if n == 0 {
                    rc.bit(&mut probs.is_rep0_long[state][pos_state], len != 1);
                } else {
                    rc.bit(&mut probs.is_rep1[state], n != 1);
                    if n != 1 {
                        rc.bit(&mut probs.is_rep2[state], n != 2);
                    }
                    self.reps[..=usize::from(n)].rotate_right(1);
                }
                if len == 1 {
                    self.state = self.state.short_rep();
                    return;
                }
                if let Some(p) = &mut self.prices {
                    p.rep_len.count_down(&probs.rep_len, pos_state);
                }
                rc.length(&mut probs.rep_len, pos_state, len);
                self.state = self.state.long_rep();
            }
        }
    }

    fn encode_literal(&mut self, mf: &MatchFinder) {
        let at = mf.encode_pos();
        let byte = mf.buffer[at];
        let probs = &mut self.probs.literal[usize::from(mf.buffer[at - 1] >> (8 - LC))];
        if self.state.after_literal() {
            self.rc.tree(probs, 8, usize::from(byte));
        } else {
            let other = mf.buffer[at - self.reps[0] as usize - 1];
            each_matched_bit(byte, other, |i, bit| self.rc.bit(&mut probs[i], bit));
        }
        self.state = self.state.literal();
    }

    fn encode_distance(&mut self, dist: u32, len: usize) {
        let slot = dist_slot(dist);
        self.rc
            .tree(&mut self.probs.dist_slot[dist_state(len)], 6, slot);
        if slot < DIST_MODEL_START {
            return;
        }
        let bits = slot as u32 / 2 - 1;
        let base = (2 | slot & 1) << bits;
        let low = dist as usize - base;
        if slot < DIST_MODEL_END {
            let probs = &mut self.probs.dist_special[base - slot..];
            self.rc.reverse_tree(probs, bits, low);
            return;
        }
        self.rc
            .direct((low >> ALIGN_BITS) as u32, bits - ALIGN_BITS);
        self.rc
            .reverse_tree(&mut self.probs.dist_align, ALIGN_BITS, low % ALIGN_SIZE);
        if let Some(p) = &mut self.prices {
            p.align_count += 1;
        }
    }

    /// Chooses the next symbol by rules of thumb and a look at the next byte.
    fn parse_fast(&mut self, mf: &mut MatchFinder) -> (Symbol, usize) {
        let much_smaller = |small: u32, big: u32| big >> 7 > small;
        let (mut count, mut len_main) = if mf.read_ahead == 0 {
            mf.find()
        } else {
            self.found
        };
        let at = mf.read_pos - 1;
        let available = (mf.available() + 1).min(MATCH_LEN_MAX);
        if available < 2 {
            return (Symbol::Literal, 1);
        }

        let (mut rep, mut rep_len) = (0, 0);
        for (i, dist) in self.reps.into_iter().enumerate() {
            let len = mf.rep_len(at, dist, available);
            if len >= mf.nice_len {
                mf.skip(len - 1);
                return (Symbol::Rep(i as u8), len);
            }
            if len > rep_len {
                (rep, rep_len) = (i as u8, len);
            }
        }
        if len_main >= mf.nice_len {
            let dist = mf.matches[count - 1].dist;
            mf.skip(len_main - 1);
            return (Symbol::Match(dist), len_main);
        }

        let mut dist_main = 0;
        if len_main >= 2 {
            dist_main = mf.matches[count - 1].dist;
            while count > 1 {
                let shorter = mf.matches[count - 2];
                if len_main != shorter.len as usize + 1 || !much_smaller(shorter.dist, dist_main) {
                    break;
                }
                count -= 1;
                len_main = shorter.len as usize;
                dist_main = shorter.dist;
            }
            if len_main == 2 && dist_main >= 0x80 {
                len_main = 1;
            }
        }
        if rep_len >= 2
            && (rep_len + 1 >= len_main
                || rep_len + 2 >= len_main && dist_main > 1 << 9
                || rep_len + 3 >= len_main && dist_main > 1 << 15)
        {
            mf.skip(rep_len - 1);
            return (Symbol::Rep(rep), rep_len);
        }
        if len_main < 2 || available <= 2 {
            return (Symbol::Literal, 1);
        }

        self.found = mf.find();
        let (count, len) = self.found;
        if len >= 2 {
            let dist = mf.matches[count - 1].dist;
            if len >= len_main && dist < dist_main
                || len == len_main + 1 && !much_smaller(dist_main, dist)
                || len > len_main + 1
                || len + 1 >= len_main && len_main >= 3 && much_smaller(dist, dist_main)
            {
                return (Symbol::Literal, 1);
            }
        }
        let next = at + 1;
        let limit = (len_main - 1).max(2);
        for dist in self.reps {
            let from = next - dist as usize - 1;
            if mf.buffer[next..next + limit] == mf.buffer[from..from + limit] {
                return (Symbol::Literal, 1);
            }
        }
        mf.skip(len_main - 2);
        (Symbol::Match(dist_main), len_main)
    }

    /// Finds the cheapest way through the next bytes, by the prices of the symbols as of now.
    fn parse_optimal(&mut self, mf: &mut MatchFinder) -> (Symbol, usize) {
        let mut end = match self.begin_optimal(mf) {
            Ok(end) => end,
            Err(only) => return only,
        };
        let Some(prices) = &mut self.prices else {
            return (Symbol::Literal, 1);
        };
        let mut cur = 1;
        while cur < end {
            self.found = mf.find();
            if self.found.1 >= mf.nice_len {
                break;
            }
            let (state, reps) = prices.arrive(cur);
            let o = &mut prices.opts[cur];
            (o.state, o.reps) = (state, reps);
            let position = self.position + cur;
            let match_price = o.price
                + price(
                    self.probs.is_match[state.index()][position % POS_STATES],
                    true,
                );
            let here = Here {
                probs: &self.probs,
                buffer: &mf.buffer,
                at: mf.read_pos - 1,
                cur,
                position,
                nice_len: mf.nice_len,
                available: (mf.available() + 1).min(OPTS - 1 - cur),
                state,
                reps,
                match_price,
                rep_match_price: match_price + price(self.probs.is_rep[state.index()], true),
            };
            end = prices.step(&here, mf, self.found, end);
            cur += 1;
        }
        prices.backward(cur)
    }

    /// Enters the ways from the current position and returns the end of the longest, or the only one that makes sense.
    fn begin_optimal(
        &mut self,
        mf: &mut MatchFinder,
    ) -> std::result::Result<usize, (Symbol, usize)> {
        let literal = Err((Symbol::Literal, 1));
        let (count, len_main) = if mf.read_ahead == 0 {
            mf.find()
        } else {
            self.found
        };
        let at = mf.read_pos - 1;
        let available = (mf.available() + 1).min(MATCH_LEN_MAX);
        let Some(prices) = &mut self.prices else {
            return literal;
        };
        if available < 2 {
            return literal;
        }
        let rep_lens = self.reps.map(|dist| mf.rep_len(at, dist, available));
        let longest = (1..4).fold(0, |a, b| if rep_lens[b] > rep_lens[a] { b } else { a });
        let len_rep = rep_lens[longest];
        if len_rep >= mf.nice_len {
            mf.skip(len_rep - 1);
            return Err((Symbol::Rep(longest as u8), len_rep));
        }
        if len_main >= mf.nice_len {
            let dist = mf.matches[count - 1].dist;
            mf.skip(len_main - 1);
            return Err((Symbol::Match(dist), len_main));
        }
        let from = at - self.reps[0] as usize - 1;
        let is_same = mf.buffer[at] == mf.buffer[from];
        let end = len_main.max(len_rep);
        if end < 2 && !is_same {
            return literal;
        }

        let state = self.state;
        let pos_state = self.position % POS_STATES;
        let match_price = price(self.probs.is_match[state.index()][pos_state], true);
        let here = Here {
            probs: &self.probs,
            buffer: &mf.buffer,
            at,
            cur: 0,
            position: self.position,
            nice_len: mf.nice_len,
            available,
            state,
            reps: self.reps,
            match_price,
            rep_match_price: match_price + price(self.probs.is_rep[state.index()], true),
        };
        let mut first = Optimal {
            price: here.is_match_price(state, self.position, false)
                + here.literal_price(at, (!state.after_literal()).then_some(from)),
            ..Default::default()
        };
        let short_rep_price = here.rep_match_price + here.short_rep_price();
        if is_same && short_rep_price < first.price {
            first.price = short_rep_price;
            first.symbol = Symbol::Rep(0);
        }
        if end < 2 {
            return Err((first.symbol, 1));
        }
        prices.opts[0].state = state;
        prices.opts[0].reps = self.reps;
        prices.opts[1] = first;
        prices.extend(1, end);
        for (rep, len) in rep_lens.into_iter().enumerate() {
            let price = here.rep_match_price + here.rep_price(rep, state, pos_state);
            for len in MATCH_LEN_MIN..=len {
                let price = price + prices.rep_len.get(len, pos_state);
                prices.offer(len, price, 0, Symbol::Rep(rep as u8));
            }
        }
        let first_len = (rep_lens[0] + 1).max(MATCH_LEN_MIN);
        let price = match_price + price(self.probs.is_rep[state.index()], false);
        let mut i = 0;
        for len in first_len..=len_main {
            while (mf.matches[i].len as usize) < len {
                i += 1;
            }
            let dist = mf.matches[i].dist;
            let price = price + prices.of_match(dist, len, pos_state);
            prices.offer(len, price, 0, Symbol::Match(dist));
        }
        Ok(end)
    }
}

/// Calls `f` for each bit of a literal after a match, with the index of its model. `other` is the byte that would have
/// come if the match had gone on.
#[inline(always)]
fn each_matched_bit(byte: u8, other: u8, mut f: impl FnMut(usize, bool)) {
    let mut offset = 0x100;
    let mut symbol = usize::from(byte) + 0x100;
    let mut other = usize::from(other);
    for _ in 0..8 {
        other <<= 1;
        let index = offset + (other & offset) + (symbol >> 8);
        f(index, symbol & 0x80 != 0);
        symbol <<= 1;
        offset &= !(other ^ symbol);
    }
}

/// Encodes to chunks. All of the input goes into one stream.
pub struct Lzma2 {
    mf: MatchFinder,
    lzma: Lzma,
    /// Of the current chunk.
    uncompressed: usize,
    need_dict_reset: bool,
    need_props: bool,
    need_state_reset: bool,
}

impl Lzma2 {
    /// `total` is the size of the data, if it is known. Then there is a single call of `encode`.
    pub fn new(o: &Options, total: Option<usize>) -> Self {
        Self {
            mf: MatchFinder::new(o, total),
            lzma: Lzma::new(o),
            uncompressed: 0,
            need_dict_reset: true,
            need_props: true,
            need_state_reset: false,
        }
    }

    /// Appends all complete chunks to `out`, and the last one with the end marker if `finish`. Stops when `out` has
    /// more than `max` bytes.
    pub fn encode(&mut self, mut input: &[u8], finish: bool, out: &mut Vec<u8>, max: usize) {
        while out.len() <= max {
            if !self.mf.finishing && self.mf.read_pos >= self.mf.read_limit {
                if input.is_empty() && !finish {
                    return;
                }
                self.mf.fill(&mut input, finish);
            }
            if self.mf.unencoded() == 0 && self.uncompressed == 0 {
                if self.mf.finishing {
                    out.push(0);
                    return;
                }
                continue;
            }
            self.encode_chunk(out);
        }
    }

    /// Goes on with the current chunk, as far as the data suffices, and appends it if it is complete.
    fn encode_chunk(&mut self, out: &mut Vec<u8>) {
        if self.need_state_reset && self.uncompressed == 0 {
            self.lzma.reset();
        }
        let start = self.mf.encode_pos();
        let limit = (start + UNCOMPRESSED_MAX - self.uncompressed).saturating_sub(MATCH_LEN_MAX);
        let is_complete = self.lzma.encode(&mut self.mf, limit, CHUNK_FULL);
        self.uncompressed += self.mf.encode_pos() - start;
        if !is_complete {
            return;
        }
        let data = self.lzma.rc.finish();
        if data.len() >= self.uncompressed {
            let size = self.uncompressed + std::mem::take(&mut self.mf.read_ahead);
            let end = self.mf.read_pos;
            out.push(if self.need_dict_reset { 1 } else { 2 });
            out.extend_from_slice(&((size - 1) as u16).to_be_bytes());
            out.extend_from_slice(&self.mf.buffer[end - size..end]);
            self.need_state_reset = true;
        } else {
            let reset = match (self.need_props, self.need_dict_reset, self.need_state_reset) {
                (true, true, _) => 3,
                (true, false, _) => 2,
                (false, _, true) => 1,
                (false, _, false) => 0,
            };
            let size = self.uncompressed - 1;
            out.push(0x80 | reset << 5 | (size >> 16) as u8);
            out.extend_from_slice(&(size as u16).to_be_bytes());
            out.extend_from_slice(&((data.len() - 1) as u16).to_be_bytes());
            if self.need_props {
                out.push(PROPS);
            }
            out.extend_from_slice(&data);
            self.need_props = false;
            self.need_state_reset = false;
        }
        self.need_dict_reset = false;
        self.uncompressed = 0;
    }
}

/// One stream of LZMA without a header, as 7-Zip has it: with the options of level 6, and a marker at the end.
pub struct LzmaEncoder {
    mf: MatchFinder,
    lzma: Lzma,
}

impl Default for LzmaEncoder {
    fn default() -> Self {
        Self {
            mf: MatchFinder::new(&Self::OPTIONS, None),
            lzma: Lzma::new(&Self::OPTIONS),
        }
    }
}

impl LzmaEncoder {
    const OPTIONS: Options = match Options::preset(6) {
        Some(o) => o,
        None => panic!(),
    };

    /// What a decoder has to know: lc, lp and pb, and the size of the window.
    pub const PROPERTIES: [u8; 5] = {
        let [a, b, c, d] = Self::OPTIONS.dict_size.to_le_bytes();
        [PROPS, a, b, c, d]
    };

    /// Appends to `out` what is ready.
    pub fn write(&mut self, data: &[u8], out: &mut Vec<u8>) {
        self.encode(data, false, out);
    }

    pub fn finish(mut self, out: &mut Vec<u8>) {
        self.encode(&[], true, out);
        self.lzma
            .encode_symbol(&self.mf, Symbol::Match(u32::MAX), MATCH_LEN_MIN);
        out.append(&mut self.lzma.rc.finish());
    }

    fn encode(&mut self, mut input: &[u8], finish: bool, out: &mut Vec<u8>) {
        while !input.is_empty() || finish && !self.mf.finishing {
            self.mf.fill(&mut input, finish);
            self.lzma.encode(&mut self.mf, usize::MAX, usize::MAX);
            out.append(&mut self.lzma.rc.out);
        }
    }
}
