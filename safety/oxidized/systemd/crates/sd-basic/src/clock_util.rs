//! `src/shared/clock-util.c`: whether the hardware clock runs in local time.

use std::fs::File;
use std::io::BufReader;

use crate::errno::{Errno, Result, errno_of};
use crate::fileio::{LONG_LINE_MAX, read_line};
use crate::time::{Usec, localtime_or_gmtime_usec, now};

/// The time of the build, in seconds: no clock can be right that shows less. Like upstream from the build
/// environment, so that builds are reproducible, or else the day of the release this is.
pub const TIME_EPOCH: Usec = match option_env!("SOURCE_DATE_EPOCH") {
    Some(s) => parse_epoch(s.as_bytes()),
    None => 1_790_035_200,
};

const fn parse_epoch(s: &[u8]) -> Usec {
    let (mut n, mut i) = (0, 0);
    while i < s.len() {
        assert!(s[i].is_ascii_digit(), "SOURCE_DATE_EPOCH is not a number");
        n = n * 10 + (s[i] - b'0') as Usec;
        i += 1;
    }
    n
}

pub const EPOCH_CLOCK_FILE: &str = "/usr/lib/clock-epoch";
pub const TIMESYNCD_CLOCK_FILE_DIR: &str = "/var/lib/systemd/timesync/";
pub const TIMESYNCD_CLOCK_FILE: &str = "/var/lib/systemd/timesync/clock";

/// The third line of /etc/adjtime, which `None` stands for, is "UTC", "LOCAL" or missing.
pub fn clock_is_localtime(adjtime_path: Option<&str>) -> Result<bool> {
    let f = match File::open(adjtime_path.unwrap_or("/etc/adjtime")) {
        Ok(f) => f,
        Err(e) if errno_of(&e) == Errno::ENOENT => return Ok(false),
        Err(e) => return Err(errno_of(&e)),
    };
    let mut f = BufReader::new(f);

    for _ in 0..2 {
        if read_line(&mut f, LONG_LINE_MAX)?.is_none() {
            return Ok(false);
        }
    }
    Ok(read_line(&mut f, LONG_LINE_MAX)?.as_deref() == Some("LOCAL"))
}

/// Tells the kernel the offset of local time, and returns it in minutes.
///
/// If the hardware clock runs in local time, the very first call also warps the system clock,
/// so that it runs in UTC instead of what was read from the hardware clock.
pub fn clock_set_timezone() -> Result<i32> {
    let tm = localtime_or_gmtime_usec(now(libc::CLOCK_REALTIME), false)?;
    let minutesdelta = (tm.tm_gmtoff / 60) as i32;
    settimezone(-minutesdelta)?;
    Ok(minutesdelta)
}

/// `settimeofday()` without a time.
pub fn settimezone(minuteswest: i32) -> Result {
    // `struct timezone` without daylight saving time, which libc has no definition of.
    let tz = [minuteswest, 0];
    // SAFETY: the kernel only reads the structure.
    Errno::result(unsafe { libc::settimeofday(std::ptr::null(), tz.as_ptr().cast()) }).map(drop)
}

#[cfg(test)]
#[path = "tests/clock_util.rs"]
mod tests;
