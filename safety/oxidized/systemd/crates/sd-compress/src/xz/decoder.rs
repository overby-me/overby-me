//! The decoder of LZMA2, from `lzma_decoder.c`, `lzma2_decoder.c` and `lz_decoder.[ch]` of liblzma 5.8.4 (0BSD, by Igor
//! Pavlov, Lasse Collin and others).

use std::hint::select_unpredictable;

use super::lzma::{
    ALIGN_BITS, DIST_MODEL_END, DIST_MODEL_START, LenProbs, MATCH_LEN_MIN, Probs, State, TOP_VALUE,
    dist_state,
};

/// Not less than the longest match, and a multiple of the 16 bytes that positions are aligned to. When the dictionary is
/// full, so many bytes are copied from its end to its beginning, and as many separate the oldest byte from the newest. So
/// no match is split, and the copy may write a little too much.
const REPEAT_MAX: usize = 288;
const INIT_POS: usize = 2 * REPEAT_MAX;
/// What a match is copied by.
const COPY: usize = 32;

struct RangeDecoder<'a> {
    range: u32,
    code: u32,
    input: &'a [u8],
    /// Goes beyond the end, where zeros are read. The caller has to look at it now and then.
    pos: usize,
}

impl<'a> RangeDecoder<'a> {
    fn new(input: &'a [u8]) -> Option<Self> {
        let (0, code) = input.split_first().map(|(a, b)| (*a, b.first_chunk()))? else {
            return None;
        };
        Some(Self {
            range: u32::MAX,
            code: u32::from_be_bytes(*code?),
            input,
            pos: 5,
        })
    }

    #[inline(always)]
    fn normalize(&mut self) {
        if self.range < TOP_VALUE {
            self.range <<= 8;
            let byte = self.input.get(self.pos).copied().unwrap_or(0);
            self.code = self.code << 8 | u32::from(byte);
            self.pos += 1;
        }
    }

    #[inline(always)]
    fn bit(&mut self, prob: &mut u16) -> bool {
        self.normalize();
        let p = u32::from(*prob);
        let bound = (self.range >> 11) * p;
        if self.code < bound {
            self.range = bound;
            *prob = (p + ((2048 - p) >> 5)) as u16;
            false
        } else {
            self.range -= bound;
            self.code -= bound;
            *prob = (p - (p >> 5)) as u16;
            true
        }
    }

    /// The same without a branch, for bits that nobody can predict.
    #[inline(always)]
    fn random_bit(&mut self, prob: &mut u16) -> usize {
        self.normalize();
        let p = u32::from(*prob);
        let bound = (self.range >> 11) * p;
        let bit = self.code >= bound;
        self.range = select_unpredictable(bit, self.range - bound, bound);
        self.code -= select_unpredictable(bit, bound, 0);
        *prob = select_unpredictable(bit, p - (p >> 5), p + ((2048 - p) >> 5)) as u16;
        usize::from(bit)
    }

    #[inline(always)]
    fn tree<const BITS: usize>(&mut self, probs: &mut [u16]) -> usize {
        let mut symbol = 1;
        for _ in 0..BITS {
            symbol = symbol << 1 | self.random_bit(&mut probs[symbol]);
        }
        symbol - (1 << BITS)
    }

    #[inline(always)]
    fn matched_literal(&mut self, probs: &mut [u16; 0x300], byte: u8) -> u8 {
        let mut symbol = 1;
        let mut byte = usize::from(byte);
        let mut offset = 0x100;
        for _ in 0..8 {
            byte <<= 1;
            let match_bit = byte & offset;
            let bit = self.random_bit(&mut probs[offset + match_bit + symbol]);
            symbol = symbol << 1 | bit;
            offset &= byte ^ bit.wrapping_sub(1);
        }
        symbol as u8
    }

    #[inline(always)]
    fn direct(&mut self, bits: u32) -> u32 {
        let mut n = 0;
        for _ in 0..bits {
            self.normalize();
            self.range >>= 1;
            let bit = self.code >= self.range;
            self.code -= select_unpredictable(bit, self.range, 0);
            n = n << 1 | u32::from(bit);
        }
        n
    }

    #[inline(always)]
    fn length(&mut self, probs: &mut LenProbs, pos_state: usize) -> usize {
        MATCH_LEN_MIN
            + if !self.bit(&mut probs.choice) {
                self.tree::<3>(&mut probs.low[pos_state])
            } else if !self.bit(&mut probs.choice2) {
                8 + self.tree::<3>(&mut probs.mid[pos_state])
            } else {
                16 + self.tree::<8>(&mut probs.high)
            }
    }

    #[inline(always)]
    fn distance(&mut self, probs: &mut Probs, len: usize) -> u32 {
        let slot = self.tree::<6>(&mut probs.dist_slot[dist_state(len)]);
        if slot < DIST_MODEL_START {
            return slot as u32;
        }
        let bits = (slot >> 1) as u32 - 1;
        let base = 2 | (slot & 1) as u32;
        if slot < DIST_MODEL_END {
            let base = base << bits;
            let probs = &mut probs.dist_special[base as usize - slot..];
            return base + self.reverse_tree(probs, bits);
        }
        let high = base << (bits - ALIGN_BITS) | self.direct(bits - ALIGN_BITS);
        high << ALIGN_BITS | self.reverse_tree(&mut probs.dist_align, ALIGN_BITS)
    }

    #[inline(always)]
    fn reverse_tree(&mut self, probs: &mut [u16], bits: u32) -> u32 {
        let mut symbol = 1;
        let mut n = 0;
        for i in 0..bits {
            let bit = self.random_bit(&mut probs[symbol]);
            symbol = symbol << 1 | bit;
            n |= (bit as u32) << i;
        }
        n
    }
}

/// Where the byte `distance` + 1 bytes ago is. A distance that reaches further back than the beginning goes on at the end.
#[inline(always)]
fn index_back(pos: usize, distance: u32, size: usize) -> usize {
    let distance = distance as usize;
    if distance < pos {
        pos - distance - 1
    } else {
        pos + size - REPEAT_MAX - distance - 1
    }
}

#[inline(always)]
fn copy_match(dict: &mut [u8], pos: usize, distance: u32, size: usize, len: usize) -> Option<()> {
    let distance_bytes = distance as usize + 1;
    if distance_bytes >= COPY {
        let mut from = index_back(pos, distance, size);
        let mut to = pos;
        while to < pos + len {
            let block: [u8; COPY] = *dict.get(from..)?.first_chunk()?;
            *dict.get_mut(to..)?.first_chunk_mut()? = block;
            from += COPY;
            to += COPY;
        }
        return Some(());
    }
    let area = dict.get_mut(pos.checked_sub(distance_bytes)?..pos + len)?;
    if distance == 0 {
        let byte = area[0];
        area.fill(byte);
    } else {
        for i in distance_bytes..area.len() {
            area[i] = area[i - distance_bytes];
        }
    }
    Some(())
}

/// Decodes chunk by chunk.
pub struct Lzma2 {
    /// Only so much is initialized as was used so far.
    dict: Vec<u8>,
    size: usize,
    pos: usize,
    wrapped: bool,
    probs: Box<Probs>,
    state: State,
    reps: [u32; 4],
    /// What is left of a match at the end of the dictionary.
    pending: usize,
    lc: u32,
    lp_mask: usize,
    pb_mask: usize,
    need_dict_reset: bool,
    need_props: bool,
    /// Whether decoding has ended at an end marker, which is a mistake in LZMA2.
    marker: bool,
}

impl Lzma2 {
    /// `None` if there is no memory for the dictionary.
    pub fn new(dict_size: u32) -> Option<Self> {
        let size = (dict_size as usize)
            .max(4096)
            .checked_next_multiple_of(16)?
            .checked_add(INIT_POS)?;
        let mut dict = Vec::new();
        dict.try_reserve_exact(size.checked_add(COPY)?).ok()?;
        dict.resize(INIT_POS, 0);
        Some(Self {
            dict,
            size,
            pos: INIT_POS,
            wrapped: false,
            probs: Probs::new(),
            state: State::default(),
            reps: [0; 4],
            pending: 0,
            lc: 0,
            lp_mask: 0,
            pb_mask: 0,
            need_dict_reset: true,
            need_props: true,
            marker: false,
        })
    }

    /// Decodes `data` without chunks: `size` bytes, or up to the end marker. That may also follow the last of `size` bytes.
    pub fn decode_alone(
        &mut self,
        props: u8,
        data: &[u8],
        size: Option<u64>,
        max: usize,
    ) -> Option<Vec<u8>> {
        self.set_props(props)?;
        let mut rc = RangeDecoder::new(data)?;
        let mut out = Vec::new();
        let mut left = size.unwrap_or(u64::MAX);
        while left > 0 {
            let end = self.next_part(usize::try_from(left).unwrap_or(usize::MAX).min(1 << 16));
            let start = self.pos;
            let decoded = self.decode_part(&mut rc, end);
            if decoded.is_none() && !(self.marker && size.is_none()) {
                return None;
            }
            if out.len() + (self.pos - start) > max {
                return None;
            }
            out.extend_from_slice(&self.dict[start..self.pos]);
            left -= (self.pos - start) as u64;
            if self.marker {
                break;
            }
        }
        rc.normalize();
        if rc.code != 0 {
            // Only an end marker can be left.
            let end = self.next_part(1);
            if self.decode_part(&mut rc, end).is_some() || !self.marker {
                return None;
            }
            rc.normalize();
        }
        (self.pending == 0 && rc.code == 0 && rc.pos <= data.len()).then_some(out)
    }

    /// Decodes a chunk with its header, but not the end marker, and appends the result to `out`.
    pub fn decode_chunk(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Option<()> {
        let control = *chunk.first()?;
        if control >= 0xE0 || control == 1 {
            self.need_props = true;
            self.need_dict_reset = false;
            self.pos = INIT_POS;
            self.wrapped = false;
            self.dict[INIT_POS - 1] = 0;
        } else if self.need_dict_reset {
            return None;
        }

        let be16 = |i: usize| Some(u16::from_be_bytes(*chunk.get(i..)?.first_chunk()?));
        if control < 0x80 {
            let data = chunk.get(3..)?;
            if control > 2 || data.len() != usize::from(be16(1)?) + 1 {
                return None;
            }
            self.store(data, out);
            return Some(());
        }

        let size = (usize::from(control & 0x1F) << 16) + usize::from(be16(1)?) + 1;
        let mut data = chunk.get(5..)?;
        if control >= 0xC0 {
            let (props, rest) = data.split_first()?;
            data = rest;
            self.set_props(*props)?;
            self.need_props = false;
        } else if self.need_props {
            return None;
        }
        if control >= 0xA0 {
            self.probs = Probs::new();
            self.state = State::default();
            self.reps = [0; 4];
        }
        if data.len() != usize::from(be16(3)?) + 1 {
            return None;
        }
        self.decode(data, size, out)
    }

    fn set_props(&mut self, props: u8) -> Option<()> {
        let (pb, rest) = (props / 45, props % 45);
        let (lp, lc) = (rest / 9, rest % 9);
        if pb > 4 || lc + lp > 4 {
            return None;
        }
        self.lc = u32::from(lc);
        self.lp_mask = (1 << lp) - 1;
        self.pb_mask = (1 << pb) - 1;
        Some(())
    }

    /// Returns the end of the next part of `n` bytes that is in one piece, after providing the room for it.
    fn next_part(&mut self, n: usize) -> usize {
        if self.pos == self.size {
            self.dict.copy_within(self.size - REPEAT_MAX..self.size, 0);
            self.pos = REPEAT_MAX;
            self.wrapped = true;
        }
        let end = self.size.min(self.pos + n);
        if self.dict.len() < end + COPY {
            self.dict.resize(end + COPY, 0);
        }
        end
    }

    fn store(&mut self, mut data: &[u8], out: &mut Vec<u8>) {
        out.extend_from_slice(data);
        while !data.is_empty() {
            let end = self.next_part(data.len());
            let (part, rest) = data.split_at(end - self.pos);
            self.dict[self.pos..end].copy_from_slice(part);
            self.pos = end;
            data = rest;
        }
    }

    fn decode(&mut self, data: &[u8], size: usize, out: &mut Vec<u8>) -> Option<()> {
        let mut rc = RangeDecoder::new(data)?;
        let mut left = size;
        while left > 0 {
            let end = self.next_part(left);
            let start = self.pos;
            self.decode_part(&mut rc, end)?;
            out.extend_from_slice(&self.dict[start..end]);
            left -= end - start;
        }
        rc.normalize();
        (self.pending == 0 && rc.code == 0 && rc.pos == data.len()).then_some(())
    }

    fn decode_part(&mut self, rc: &mut RangeDecoder<'_>, end: usize) -> Option<()> {
        let (lc, lp_mask, pb_mask) = (self.lc, self.lp_mask, self.pb_mask);
        let size = self.size;
        let probs = &mut *self.probs;
        let dict = self.dict.as_mut_slice();
        let mut pos = self.pos;
        let mut state = self.state;
        let [mut rep0, mut rep1, mut rep2, mut rep3] = self.reps;
        let mut local = RangeDecoder { ..*rc };
        let mut len = self.pending;

        while pos < end {
            if len > 0 {
                let n = len.min(end - pos);
                copy_match(dict, pos, rep0, size, n)?;
                pos += n;
                len -= n;
                continue;
            }
            if local.pos > local.input.len() {
                return None;
            }
            let pos_state = pos & pb_mask & 15;
            if !local.bit(&mut probs.is_match[state.index()][pos_state]) {
                let previous = usize::from(dict[pos - 1]);
                let coder = ((pos & lp_mask) << lc) + (previous << lc >> 8);
                let literal = &mut probs.literal[coder & 15];
                dict[pos] = if state.after_literal() {
                    local.tree::<8>(literal) as u8
                } else {
                    let byte = dict[index_back(pos, rep0, size)];
                    local.matched_literal(literal, byte)
                };
                pos += 1;
                state = state.literal();
                continue;
            }

            let full = if self.wrapped { size } else { pos } - INIT_POS;
            if !local.bit(&mut probs.is_rep[state.index()]) {
                state = state.match_();
                (rep3, rep2, rep1) = (rep2, rep1, rep0);
                len = local.length(&mut probs.match_len, pos_state);
                rep0 = local.distance(probs, len);
                // The distance of the end marker is too long for any dictionary.
                if rep0 as usize >= full {
                    self.marker = rep0 == u32::MAX;
                    self.pending = 0;
                    self.pos = pos;
                    *rc = local;
                    return None;
                }
                continue;
            }
            if full == 0 {
                return None;
            }
            if !local.bit(&mut probs.is_rep0[state.index()]) {
                if !local.bit(&mut probs.is_rep0_long[state.index()][pos_state]) {
                    state = state.short_rep();
                    dict[pos] = dict[index_back(pos, rep0, size)];
                    pos += 1;
                    continue;
                }
            } else if !local.bit(&mut probs.is_rep1[state.index()]) {
                (rep0, rep1) = (rep1, rep0);
            } else if !local.bit(&mut probs.is_rep2[state.index()]) {
                (rep0, rep1, rep2) = (rep2, rep0, rep1);
            } else {
                (rep0, rep1, rep2, rep3) = (rep3, rep0, rep1, rep2);
            }
            state = state.long_rep();
            len = local.length(&mut probs.rep_len, pos_state);
        }

        self.pos = pos;
        self.state = state;
        self.reps = [rep0, rep1, rep2, rep3];
        self.pending = len;
        *rc = local;
        Some(())
    }
}
