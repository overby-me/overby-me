//! Dates, by the C library and its time zones.

use std::ffi::CString;

fn broken_down(time: i64, utc: bool) -> libc::tm {
    let time = time as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        if utc {
            libc::gmtime_r(&time, &mut tm);
        } else {
            libc::localtime_r(&time, &mut tm);
        }
    }
    tm
}

pub fn strftime(format: &str, time: i64, utc: bool) -> String {
    let tm = broken_down(time, utc);
    // With a character in front, an empty result differs from a buffer that is too small.
    let Ok(format) = CString::new(format!(" {format}")) else {
        return String::new();
    };
    let mut buffer = vec![0u8; 256];
    loop {
        let length = unsafe {
            libc::strftime(
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                format.as_ptr(),
                &tm,
            )
        };
        if length > 0 {
            return String::from_utf8_lossy(&buffer[1..length]).into_owned();
        }
        buffer.resize(buffer.len() * 2, 0);
    }
}

/// Of `YYYY MM DD HH MM SS [DST]`. -1 if it is something else, as in gawk.
pub fn mktime(spec: &str, utc: bool) -> f64 {
    let numbers: Vec<i32> = spec
        .split_whitespace()
        .map_while(|part| part.parse().ok())
        .collect();
    let [year, month, day, hour, minute, second, rest @ ..] = numbers.as_slice() else {
        return -1.0;
    };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = year - 1900;
    tm.tm_mon = month - 1;
    tm.tm_mday = *day;
    tm.tm_hour = *hour;
    tm.tm_min = *minute;
    tm.tm_sec = *second;
    tm.tm_isdst = rest.first().copied().unwrap_or(-1);
    let time = unsafe {
        if utc {
            libc::timegm(&mut tm)
        } else {
            libc::mktime(&mut tm)
        }
    };
    time as f64
}
