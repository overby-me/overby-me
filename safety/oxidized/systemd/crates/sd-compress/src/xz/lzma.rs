//! What the encoder and the decoder of LZMA share, from `lzma_common.h` of liblzma 5.8.4 (0BSD, by Igor Pavlov and
//! Lasse Collin).

pub const MATCH_LEN_MIN: usize = 2;
pub const MATCH_LEN_MAX: usize = 273;
pub const LEN_LOW_SYMBOLS: usize = 8;
pub const LEN_MID_SYMBOLS: usize = 8;
pub const LEN_SYMBOLS: usize = LEN_LOW_SYMBOLS + LEN_MID_SYMBOLS + 256;

pub const DIST_STATES: usize = 4;
pub const DIST_SLOTS: usize = 64;
/// From this slot on a distance has more bits than the slot says.
pub const DIST_MODEL_START: usize = 4;
/// From this slot on, only the lowest of them have a model.
pub const DIST_MODEL_END: usize = 14;
pub const FULL_DISTANCES: usize = 1 << (DIST_MODEL_END / 2);
pub const ALIGN_BITS: u32 = 4;
pub const ALIGN_SIZE: usize = 1 << ALIGN_BITS;

pub const POS_STATES_MAX: usize = 16;
/// lc + lp is at most 4.
pub const LITERAL_CODERS_MAX: usize = 16;
/// Of 11 bits.
pub const PROB_INIT: u16 = 1 << 10;
pub const TOP_VALUE: u32 = 1 << 24;

pub fn dist_state(len: usize) -> usize {
    (len - MATCH_LEN_MIN).min(DIST_STATES - 1)
}

/// What the last symbols were: literals, matches, repetitions of a distance. The first seven end in a literal.
#[derive(Clone, Copy, Default)]
pub struct State(u8);

impl State {
    /// There are only 12, but 16 spare the check of the index.
    pub const COUNT: usize = 16;

    pub fn index(self) -> usize {
        usize::from(self.0) & (Self::COUNT - 1)
    }

    pub fn after_literal(self) -> bool {
        self.0 < 7
    }

    pub fn literal(self) -> Self {
        Self(match self.0 {
            0..=3 => 0,
            4..=9 => self.0 - 3,
            _ => self.0 - 6,
        })
    }

    pub fn match_(self) -> Self {
        Self(if self.after_literal() { 7 } else { 10 })
    }

    pub fn long_rep(self) -> Self {
        Self(if self.after_literal() { 8 } else { 11 })
    }

    pub fn short_rep(self) -> Self {
        Self(if self.after_literal() { 9 } else { 11 })
    }
}

pub struct LenProbs {
    pub choice: u16,
    pub choice2: u16,
    pub low: [[u16; LEN_LOW_SYMBOLS]; POS_STATES_MAX],
    pub mid: [[u16; LEN_MID_SYMBOLS]; POS_STATES_MAX],
    pub high: [u16; 256],
}

impl LenProbs {
    const INIT: Self = Self {
        choice: PROB_INIT,
        choice2: PROB_INIT,
        low: [[PROB_INIT; LEN_LOW_SYMBOLS]; POS_STATES_MAX],
        mid: [[PROB_INIT; LEN_MID_SYMBOLS]; POS_STATES_MAX],
        high: [PROB_INIT; 256],
    };
}

pub struct Probs {
    pub is_match: [[u16; POS_STATES_MAX]; State::COUNT],
    pub is_rep: [u16; State::COUNT],
    pub is_rep0: [u16; State::COUNT],
    pub is_rep1: [u16; State::COUNT],
    pub is_rep2: [u16; State::COUNT],
    pub is_rep0_long: [[u16; POS_STATES_MAX]; State::COUNT],
    pub dist_slot: [[u16; DIST_SLOTS]; DIST_STATES],
    /// The tree of a slot starts where its first distance is, less the slot.
    pub dist_special: [u16; FULL_DISTANCES],
    pub dist_align: [u16; ALIGN_SIZE],
    pub match_len: LenProbs,
    pub rep_len: LenProbs,
    /// Three trees each: without a byte to compare with, and with one whose bit is 0 or 1.
    pub literal: [[u16; 0x300]; LITERAL_CODERS_MAX],
}

impl Probs {
    pub fn new() -> Box<Self> {
        Box::new(Self {
            is_match: [[PROB_INIT; POS_STATES_MAX]; State::COUNT],
            is_rep: [PROB_INIT; State::COUNT],
            is_rep0: [PROB_INIT; State::COUNT],
            is_rep1: [PROB_INIT; State::COUNT],
            is_rep2: [PROB_INIT; State::COUNT],
            is_rep0_long: [[PROB_INIT; POS_STATES_MAX]; State::COUNT],
            dist_slot: [[PROB_INIT; DIST_SLOTS]; DIST_STATES],
            dist_special: [PROB_INIT; FULL_DISTANCES],
            dist_align: [PROB_INIT; ALIGN_SIZE],
            match_len: LenProbs::INIT,
            rep_len: LenProbs::INIT,
            literal: [[PROB_INIT; 0x300]; LITERAL_CODERS_MAX],
        })
    }
}
