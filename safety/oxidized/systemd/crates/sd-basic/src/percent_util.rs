//! Percent, permille and permyriad values; the symbols are part of the syntax.

use crate::parse_util::safe_atoi;
use crate::{Errno, Result};

fn parse_parts_value(p: &str, symbol: &str, places: u32) -> Result<i32> {
    let p = p.strip_suffix(symbol).ok_or(Errno::EINVAL)?;
    let scale = 10i32.pow(places);
    let (n, q) = match p.split_once('.').filter(|_| places > 0) {
        None => (p, 0),
        Some((n, d)) => {
            if d.is_empty() || d.len() > places as usize || !d.bytes().all(|c| c.is_ascii_digit()) {
                return Err(Errno::EINVAL);
            }
            let q: i32 = d.parse().map_err(|_e| Errno::EINVAL)?;
            (n, q * 10i32.pow(places - d.len() as u32))
        }
    };
    let v = safe_atoi(n)?;
    if v < 0 {
        return Err(Errno::ERANGE);
    }
    if v > (i32::MAX - q) / scale {
        return Err(Errno::ERANGE);
    }
    Ok(v * scale + q)
}

fn bounded(v: i32, max: i32) -> Result<i32> {
    if v > max { Err(Errno::ERANGE) } else { Ok(v) }
}

pub fn parse_percent_unbounded(p: &str) -> Result<i32> {
    parse_parts_value(p, "%", 0)
}

pub fn parse_percent(p: &str) -> Result<i32> {
    bounded(parse_percent_unbounded(p)?, 100)
}

pub fn parse_permille_unbounded(p: &str) -> Result<i32> {
    if p.ends_with('‰') {
        parse_parts_value(p, "‰", 0)
    } else {
        parse_parts_value(p, "%", 1)
    }
}

pub fn parse_permille(p: &str) -> Result<i32> {
    bounded(parse_permille_unbounded(p)?, 1000)
}

pub fn parse_permyriad_unbounded(p: &str) -> Result<i32> {
    if p.ends_with('‱') {
        parse_parts_value(p, "‱", 0)
    } else if p.ends_with('‰') {
        parse_parts_value(p, "‰", 1)
    } else {
        parse_parts_value(p, "%", 2)
    }
}

pub fn parse_permyriad(p: &str) -> Result<i32> {
    bounded(parse_permyriad_unbounded(p)?, 10000)
}

fn scale_from(v: i32, max: u64) -> u32 {
    ((v.clamp(0, max as i32) as u64 * u64::from(u32::MAX) + max / 2) / max) as u32
}

fn scale_to(scale: u32, max: u64) -> i32 {
    ((u64::from(scale) * max + u64::from(u32::MAX / 2)) / u64::from(u32::MAX)) as i32
}

/// Values relative to 100% == 2^32-1, rounded to closest.
pub fn uint32_scale_from_percent(percent: i32) -> u32 {
    scale_from(percent, 100)
}

pub fn uint32_scale_from_permille(permille: i32) -> u32 {
    scale_from(permille, 1000)
}

pub fn uint32_scale_from_permyriad(permyriad: i32) -> u32 {
    scale_from(permyriad, 10000)
}

pub fn uint32_scale_to_percent(scale: u32) -> i32 {
    scale_to(scale, 100)
}

pub fn uint32_scale_to_permille(scale: u32) -> i32 {
    scale_to(scale, 1000)
}

pub fn uint32_scale_to_permyriad(scale: u32) -> i32 {
    scale_to(scale, 10000)
}

/// `PERMYRIAD_AS_PERCENT_FORMAT_STR`.
pub fn format_permyriad_as_percent(x: i32) -> String {
    format!("{}.{:02}%", x / 100, x % 100)
}

#[cfg(test)]
#[path = "tests/percent_util.rs"]
mod tests;
