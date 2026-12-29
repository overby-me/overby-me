//! RFC 3492. Names from the network are decoded, so nothing in here is larger than the label it comes from.

use crate::{Error, Result};

const BASE: u32 = 36;
const T_MIN: u32 = 1;
const T_MAX: u32 = 26;
const SKEW: u32 = 38;
const DAMP: u32 = 700;
const INITIAL_BIAS: u32 = 72;
const INITIAL_N: u32 = 0x80;
const DELIMITER: char = '-';

/// Section 6.1
fn adapt(delta: u32, count: u32, is_first: bool) -> u32 {
    let mut delta = if is_first { delta / DAMP } else { delta / 2 };
    delta += delta / count;
    let mut k = 0;
    while delta > (BASE - T_MIN) * T_MAX / 2 {
        delta /= BASE - T_MIN;
        k += BASE;
    }
    k + (BASE - T_MIN + 1) * delta / (delta + SKEW)
}

fn threshold(k: u32, bias: u32) -> u32 {
    k.saturating_sub(bias).clamp(T_MIN, T_MAX)
}

/// Section 6.2, for what is behind the prefix, if that has at most `max` characters. An empty label, or one with nothing
/// outside of ASCII, is an error in the library, and by RFC 5890, 2.3.2.1 such a label is not valid.
pub fn decode(input: &[char], max: usize) -> Result<Vec<char>> {
    let (mut out, digits) = match input.iter().rposition(|c| *c == DELIMITER) {
        // Section 3.1: only if there is something in front of it.
        Some(0) => return Err(Error::BadPunycode),
        Some(at) => (input[..at].to_vec(), &input[at + 1..]),
        None => (Vec::new(), input),
    };
    if digits.is_empty() {
        return Err(Error::BadPunycode);
    }
    if out.len() > max {
        return Err(Error::PunycodeTooBig);
    }
    let mut digits = digits.iter();
    let (mut n, mut i, mut bias) = (INITIAL_N, 0u32, INITIAL_BIAS);
    while !digits.as_slice().is_empty() {
        let old_i = i;
        let mut w = 1u32;
        let mut k = BASE;
        loop {
            let digit = match digits.next() {
                Some(c @ '0'..='9') => u32::from(*c) - u32::from('0') + 26,
                Some(c) if c.is_ascii_alphabetic() => {
                    u32::from(c.to_ascii_lowercase()) - u32::from('a')
                }
                _ => return Err(Error::BadPunycode),
            };
            i = digit
                .checked_mul(w)
                .and_then(|d| i.checked_add(d))
                .ok_or(Error::PunycodeOverflow)?;
            let t = threshold(k, bias);
            if digit < t {
                break;
            }
            w = w.checked_mul(BASE - t).ok_or(Error::PunycodeOverflow)?;
            k += BASE;
        }
        let count = u32::try_from(out.len() + 1).map_err(|_e| Error::PunycodeOverflow)?;
        bias = adapt(i - old_i, count, old_i == 0);
        n = n.checked_add(i / count).ok_or(Error::PunycodeOverflow)?;
        i %= count;
        let c = char::from_u32(n).ok_or(Error::BadPunycode)?;
        if out.len() == max {
            return Err(Error::PunycodeTooBig);
        }
        out.insert(i as usize, c);
        i += 1;
    }
    Ok(out)
}

fn digit(d: u32) -> char {
    char::from(if d < 26 {
        b'a' + d as u8
    } else {
        b'0' + (d - 26) as u8
    })
}

/// Section 6.3, if that has at most `max` characters.
pub fn encode(out: &mut String, label: &[char], max: usize) -> Result {
    let start = out.len();
    // Each character takes one at least. What follows is slow for long labels.
    if label.len() > max {
        return Err(Error::PunycodeTooBig);
    }
    out.extend(label.iter().filter(|c| c.is_ascii()));
    let basic = label.iter().filter(|c| c.is_ascii()).count() as u32;
    if basic > 0 {
        out.push(DELIMITER);
    }
    let (mut n, mut delta, mut bias, mut done) = (INITIAL_N, 0u32, INITIAL_BIAS, basic);
    while let Some(m) = label
        .iter()
        .map(|c| u32::from(*c))
        .filter(|c| *c >= n)
        .min()
    {
        // At most 0x10ffff times 63.
        delta += (m - n) * (done + 1);
        n = m;
        for &c in label {
            let c = u32::from(c);
            if c < n {
                delta += 1;
            }
            if c == n {
                let mut q = delta;
                let mut k = BASE;
                loop {
                    let t = threshold(k, bias);
                    if q < t {
                        break;
                    }
                    out.push(digit(t + (q - t) % (BASE - t)));
                    q = (q - t) / (BASE - t);
                    k += BASE;
                }
                out.push(digit(q));
                bias = adapt(delta, done + 1, done == basic);
                delta = 0;
                done += 1;
            }
        }
        delta += 1;
        n += 1;
    }
    if out.len() - start > max {
        return Err(Error::PunycodeTooBig);
    }
    Ok(())
}
