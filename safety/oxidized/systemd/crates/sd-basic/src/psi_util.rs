//! `src/basic/psi-util.c`: pressure stall information.

use std::cell::Cell;
use std::io::BufReader;

use crate::errno::errno_is_not_supported;
use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::fileio::{LONG_LINE_MAX, read_line, read_virtual_file};
use crate::parse_util::{LoadAvg, parse_loadavg_fixed_point, safe_atou64};
use crate::time::{USEC_PER_MSEC, USEC_PER_SEC, Usec};
use crate::{Errno, Result};

string_table! {
    pub enum PressureType {
        Some = "some",
        Full = "full",
    }
}

string_table! {
    pub enum PressureResource {
        Memory = "memory",
        Cpu = "cpu",
        Io = "io",
    }
}

impl PressureResource {
    /// The environment variable that tells a service which file to watch.
    pub const fn env_watch(self) -> &'static str {
        match self {
            Self::Memory => "MEMORY_PRESSURE_WATCH",
            Self::Cpu => "CPU_PRESSURE_WATCH",
            Self::Io => "IO_PRESSURE_WATCH",
        }
    }

    /// The one with what to write to that file first.
    pub const fn env_write(self) -> &'static str {
        match self {
            Self::Memory => "MEMORY_PRESSURE_WRITE",
            Self::Cpu => "CPU_PRESSURE_WRITE",
            Self::Io => "IO_PRESSURE_WRITE",
        }
    }
}

pub const PRESSURE_DEFAULT_TYPE: &str = "some";
pub const PRESSURE_DEFAULT_THRESHOLD_USEC: Usec = 200 * USEC_PER_MSEC;
pub const PRESSURE_DEFAULT_WINDOW_USEC: Usec = 2 * USEC_PER_SEC;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResourcePressure {
    pub avg10: LoadAvg,
    pub avg60: LoadAvg,
    pub avg300: LoadAvg,
    pub total: Usec,
}

/// `some avg10=0.22 avg60=0.17 avg300=1.11 total=58761459`
pub fn read_resource_pressure(path: &str, kind: PressureType) -> Result<ResourcePressure> {
    let f = std::fs::File::open(path).map_err(|e| crate::errno::errno_of(&e))?;
    let mut f = BufReader::new(f);
    let line = loop {
        let l = read_line(&mut f, LONG_LINE_MAX)?.ok_or(Errno::ENODATA)?;
        if let Some(rest) = l.strip_prefix(kind.as_str())
            && (rest.is_empty() || rest.starts_with(|c: char| c.is_ascii_whitespace()))
        {
            break rest.trim_start().to_owned();
        }
    };

    fn put<T>(field: &mut Option<T>, value: Result<T>) -> Result {
        if field.is_some() {
            return Err(Errno::EINVAL);
        }
        *field = Some(value?);
        Ok(())
    }
    let (mut avg10, mut avg60, mut avg300, mut total) = (None, None, None, None);
    let mut p = Some(line.as_str());
    while let Some(word) = extract_first_word(&mut p, None, ExtractFlags::empty())? {
        match word.split_once('=') {
            Some(("avg10", v)) => put(&mut avg10, parse_loadavg_fixed_point(v))?,
            Some(("avg60", v)) => put(&mut avg60, parse_loadavg_fixed_point(v))?,
            Some(("avg300", v)) => put(&mut avg300, parse_loadavg_fixed_point(v))?,
            Some(("total", v)) => put(&mut total, safe_atou64(v))?,
            _ => {}
        }
    }
    match (avg10, avg60, avg300, total) {
        (Some(avg10), Some(avg60), Some(avg300), Some(total)) => Ok(ResourcePressure {
            avg10,
            avg60,
            avg300,
            total,
        }),
        _ => Err(Errno::EINVAL),
    }
}

/// Whether the kernel has this, and has it turned on.
pub fn is_pressure_supported() -> Result<bool> {
    thread_local!(static CACHED: Cell<Option<bool>> = const { Cell::new(None) });
    if let Some(b) = CACHED.get() {
        return Ok(b);
    }
    // The files exist without support as well, and then cannot be read.
    for p in [
        "/proc/pressure/cpu",
        "/proc/pressure/io",
        "/proc/pressure/memory",
    ] {
        match read_virtual_file(p, Some(0)) {
            Err(e) if e == Errno::ENOENT || errno_is_not_supported(e) => {
                CACHED.set(Some(false));
                return Ok(false);
            }
            r => r?,
        };
    }
    CACHED.set(Some(true));
    Ok(true)
}

#[cfg(test)]
#[path = "tests/psi_util.rs"]
mod tests;
