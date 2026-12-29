//! The normalization form C, UAX #15, for characters that UTS #46 leaves in a name. Those that never come out of a
//! normalization are mapped before, or are an error, so their decompositions are not there.

use crate::properties::properties;
use crate::tables::{COMPOSED, COMPOSED_BY_PARTS};

// The Unicode Standard, 3.12: Hangul syllables are computed.
const S_BASE: u32 = 0xac00;
const L_BASE: u32 = 0x1100;
const V_BASE: u32 = 0x1161;
const T_BASE: u32 = 0x11a7;
const L_COUNT: u32 = 19;
const V_COUNT: u32 = 21;
const T_COUNT: u32 = 28;
const S_COUNT: u32 = L_COUNT * V_COUNT * T_COUNT;

const MASK: u64 = 0x1f_ffff;

fn split(c: char) -> Option<(char, char)> {
    let code = u32::from(c);
    let s = code.wrapping_sub(S_BASE);
    let (a, b) = if s < S_COUNT {
        match s % T_COUNT {
            0 => (
                L_BASE + s / T_COUNT / V_COUNT,
                V_BASE + s / T_COUNT % V_COUNT,
            ),
            t => (code - t, T_BASE + t),
        }
    } else {
        let i = COMPOSED
            .binary_search_by_key(&u64::from(code), |entry| entry >> 42)
            .ok()?;
        (
            (COMPOSED[i] >> 21 & MASK) as u32,
            (COMPOSED[i] & MASK) as u32,
        )
    };
    Some((char::from_u32(a)?, char::from_u32(b)?))
}

fn join(a: char, b: char) -> Option<char> {
    let (first, second) = (u32::from(a), u32::from(b));
    let (l, v) = (first.wrapping_sub(L_BASE), second.wrapping_sub(V_BASE));
    if l < L_COUNT && v < V_COUNT {
        return char::from_u32(S_BASE + (l * V_COUNT + v) * T_COUNT);
    }
    let (s, t) = (first.wrapping_sub(S_BASE), second.wrapping_sub(T_BASE));
    if s < S_COUNT && s % T_COUNT == 0 && (1..T_COUNT).contains(&t) {
        return char::from_u32(first + t);
    }
    let parts = u64::from(first) << 21 | u64::from(second);
    let i = COMPOSED_BY_PARTS
        .binary_search_by_key(&parts, |i| COMPOSED[usize::from(*i)] & (MASK << 21 | MASK))
        .ok()?;
    char::from_u32((COMPOSED[usize::from(COMPOSED_BY_PARTS[i])] >> 42) as u32)
}

fn push_decomposed(out: &mut Vec<char>, c: char) {
    // Only the first part can be taken apart again.
    if let Some((a, b)) = split(c) {
        push_decomposed(out, a);
        out.push(b);
    } else {
        out.push(c);
    }
}

pub fn nfc(text: Vec<char>) -> Vec<char> {
    if crate::is_ascii(&text) {
        return text;
    }
    let class = |c: &char| properties(*c).combining_class;
    let mut decomposed = Vec::with_capacity(text.len());
    for c in text {
        push_decomposed(&mut decomposed, c);
    }
    for marks in decomposed.chunk_by_mut(|a, b| class(a) != 0 && class(b) != 0) {
        marks.sort_by_key(class);
    }

    let mut out: Vec<char> = Vec::with_capacity(decomposed.len());
    // The last one with class 0, and the class of what follows it and stays.
    let mut starter = None;
    let mut last_class = 0;
    for c in decomposed {
        let class = class(&c);
        if let Some(at) = starter
            && (out.len() == at + 1 || last_class < class)
            && let Some(joined) = join(out[at], c)
        {
            out[at] = joined;
            continue;
        }
        if class == 0 {
            starter = Some(out.len());
        }
        last_class = class;
        out.push(c);
    }
    out
}
