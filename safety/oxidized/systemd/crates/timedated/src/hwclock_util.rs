//! `src/timedate/hwclock-util.c`: the hardware clock.

use std::os::fd::{AsRawFd, OwnedFd};

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sd_basic::{Errno, Result};

/// The part of `struct tm` that the kernel knows, `struct rtc_time`.
#[repr(C)]
#[derive(Default)]
pub struct RtcTime {
    tm_sec: i32,
    tm_min: i32,
    tm_hour: i32,
    tm_mday: i32,
    tm_mon: i32,
    tm_year: i32,
    tm_wday: i32,
    tm_yday: i32,
    tm_isdst: i32,
}

nix::ioctl_read!(rtc_rd_time, b'p', 0x09, RtcTime);
nix::ioctl_write_ptr!(rtc_set_time, b'p', 0x0a, RtcTime);

fn open_rtc() -> Result<OwnedFd> {
    open(
        "/dev/rtc",
        OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
}

/// ENODATA if the clock says that it lost power.
pub fn hwclock_get() -> Result<libc::tm> {
    let fd = open_rtc()?;
    let mut t = RtcTime::default();
    // SAFETY: the kernel writes a structure of the size that is part of the request.
    unsafe { rtc_rd_time(fd.as_raw_fd(), &raw mut t) }.map_err(|e| {
        if e == Errno::EINVAL {
            Errno::ENODATA
        } else {
            e
        }
    })?;

    // SAFETY: all zeros is a valid value.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    (tm.tm_sec, tm.tm_min, tm.tm_hour) = (t.tm_sec, t.tm_min, t.tm_hour);
    (tm.tm_mday, tm.tm_mon, tm.tm_year) = (t.tm_mday, t.tm_mon, t.tm_year);
    // Whether that is daylight saving time is nothing the kernel knows.
    tm.tm_isdst = -1;
    Ok(tm)
}

pub fn hwclock_set(tm: &libc::tm) -> Result {
    let fd = open_rtc()?;
    let t = RtcTime {
        tm_sec: tm.tm_sec,
        tm_min: tm.tm_min,
        tm_hour: tm.tm_hour,
        tm_mday: tm.tm_mday,
        tm_mon: tm.tm_mon,
        tm_year: tm.tm_year,
        tm_wday: tm.tm_wday,
        tm_yday: tm.tm_yday,
        tm_isdst: tm.tm_isdst,
    };
    // SAFETY: the kernel only reads the structure.
    unsafe { rtc_set_time(fd.as_raw_fd(), &raw const t) }.map(drop)
}
