//! `tc-util.c`

use std::sync::OnceLock;

use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fileio::read_one_line_file;
use sd_basic::parse_util::safe_atou16_full;
use sd_basic::percent_util::parse_permyriad;
use sd_netlink::linux::TC_LINKLAYER_ETHERNET;

use crate::prelude::*;

/// `struct tc_ratespec`
#[derive(Clone, Copy, Default)]
pub struct TcRatespec {
    pub cell_log: u8,
    pub linklayer: u8,
    pub overhead: u16,
    pub cell_align: i16,
    pub mpu: u16,
    /// In bytes per second.
    pub rate: u32,
}

impl TcRatespec {
    /// With the highest number if it does not fit. Then the message has an attribute with 64 bits, too.
    pub fn new(rate: u64) -> Self {
        Self {
            rate: u32::try_from(rate).unwrap_or(u32::MAX),
            ..Self::default()
        }
    }

    pub fn to_bytes(self) -> Vec<u8> {
        let mut bytes = vec![self.cell_log, self.linklayer];
        bytes.extend(self.overhead.to_ne_bytes());
        bytes.extend(self.cell_align.to_ne_bytes());
        bytes.extend(self.mpu.to_ne_bytes());
        bytes.extend(self.rate.to_ne_bytes());
        bytes
    }
}

/// How the kernel gets the transmission times for packets of 256 sizes.
pub type RateTable = [u32; 256];

/// A structure that has only fields of 32 bits.
pub fn u32s_to_bytes(fields: &[u32]) -> Vec<u8> {
    fields.iter().flat_map(|f| f.to_ne_bytes()).collect()
}

/// Ticks per microsecond, and the frequency of the timer.
#[expect(
    clippy::cast_precision_loss,
    reason = "the constant is a power of ten far below the limit"
)]
pub fn tc_init() -> Result<(f64, u32)> {
    static PSCHED: OnceLock<(f64, u32)> = OnceLock::new();
    if let Some(psched) = PSCHED.get() {
        return Ok(*psched);
    }
    let line = read_one_line_file("/proc/net/psched")?;
    let fields: Vec<u32> = line
        .split_whitespace()
        .map_while(|f| u32::from_str_radix(f, 16).ok())
        .collect();
    let [ticks_to_usec, usec_to_ticks, clock_resolution, hz, ..] = fields[..] else {
        return Err(Errno::EIO);
    };
    let clock_factor = f64::from(clock_resolution) / USEC_PER_SEC as f64;
    let ticks_in_usec = f64::from(ticks_to_usec) / f64::from(usec_to_ticks) * clock_factor;
    Ok(*PSCHED.get_or_init(|| (ticks_in_usec, hz)))
}

#[expect(
    clippy::cast_precision_loss,
    reason = "upstream calculates with double as well, and the kernel gets the same number"
)]
pub fn tc_time_to_tick(t: Usec) -> Result<u32> {
    let (ticks_in_usec, _) = tc_init()?;
    u32::try_from((t as f64 * ticks_in_usec) as u64)
        .ok()
        .ok_or(Errno::ERANGE)
}

/// A percentage, as the part of `u32::MAX`.
pub fn parse_tc_percent(s: &str) -> Result<u32> {
    let permyriad = parse_permyriad(s)?;
    Ok((f64::from(permyriad) / 10000.0 * f64::from(u32::MAX)) as u32)
}

/// In ticks, for `size` bytes with `rate` bytes per second.
#[expect(
    clippy::cast_precision_loss,
    reason = "upstream calculates with double as well, and the kernel gets the same number"
)]
pub fn tc_transmit_time(rate: u64, size: u32) -> Result<u32> {
    tc_time_to_tick((USEC_PER_SEC as f64 * (f64::from(size) / rate as f64)) as Usec)
}

pub fn tc_fill_ratespec_and_table(rate: &mut TcRatespec, mtu: u32) -> Result<RateTable> {
    let mtu = if mtu == 0 { 2047 } else { mtu };
    let mut cell_log = 0;
    while mtu >> cell_log > 255 {
        cell_log += 1;
    }
    let mut table = [0; 256];
    for (i, ticks) in (1u64..).zip(&mut table) {
        let size = ((i << cell_log) as u32).max(rate.mpu.into());
        *ticks = tc_transmit_time(rate.rate.into(), size)?;
    }
    rate.cell_align = -1;
    rate.cell_log = cell_log;
    rate.linklayer = TC_LINKLAYER_ETHERNET;
    Ok(table)
}

/// Two hexadecimal numbers, `MAJOR:MINOR`.
pub fn parse_handle(t: &str) -> Result<u32> {
    let mut p = Some(t);
    let major = extract_first_word(&mut p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS)?
        .ok_or(Errno::EINVAL)?;
    let minor = p.ok_or(Errno::EINVAL)?;
    let major = safe_atou16_full(&major, 16)?;
    Ok(u32::from(major) << 16 | u32::from(safe_atou16_full(minor, 16)?))
}

/// `TC_H_MAJ()`, in place.
pub fn tc_h_maj(handle: u32) -> u32 {
    handle & 0xffff_0000
}

/// `TC_H_MIN()`
pub fn tc_h_min(handle: u32) -> u32 {
    handle & 0xffff
}

/// As it is written in configuration files.
pub fn handle_to_string(handle: u32) -> String {
    format!("{:x}:{:x}", handle >> 16, tc_h_min(handle))
}
