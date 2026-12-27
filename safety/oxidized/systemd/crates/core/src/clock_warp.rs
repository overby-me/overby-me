//! `src/core/clock-warp.c`: making sure that the clock is not completely off.

use nix::time::{ClockId, clock_settime};
use sd_basic::clock_util::{EPOCH_CLOCK_FILE, TIMESYNCD_CLOCK_FILE, settimezone};
use sd_basic::log::LOG_INFO;
use sd_basic::sd_messages::SD_MESSAGE_TIME_BUMP;
use sd_basic::time::{
    USEC_PER_DAY, USEC_PER_SEC, Usec, format_timespan, format_timestamp, now, timespec_store,
    usec_add,
};
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_struct, log_warning_errno};

/// In seconds. Like upstream from the build environment, so that builds are reproducible, or else
/// the day of the release this is.
const TIME_EPOCH: Usec = match option_env!("SOURCE_DATE_EPOCH") {
    Some(s) => parse(s.as_bytes()),
    None => 1_790_035_200,
};

/// `-Dclock-valid-range-usec-max=`, 15 years.
const CLOCK_VALID_RANGE_USEC_MAX: Usec = 473_364_000_000_000;

const fn parse(s: &[u8]) -> Usec {
    let (mut n, mut i) = (0, 0);
    while i < s.len() {
        assert!(s[i].is_ascii_digit(), "SOURCE_DATE_EPOCH is not a number");
        n = n * 10 + (s[i] - b'0') as Usec;
        i += 1;
    }
    n
}

/// The very first call to settimeofday() warps the clock. This is a dummy call, so that all later
/// ones behave as expected.
pub fn clock_reset_timewarp() -> Result {
    settimezone(0)
}

fn mtime(path: &str) -> Usec {
    match nix::sys::stat::stat(path) {
        Ok(st) => st.st_mtime as Usec * USEC_PER_SEC + st.st_mtime_nsec as Usec / 1000,
        Err(e) => {
            if e != Errno::ENOENT {
                log_warning_errno!(e, "Could not stat {path}, ignoring");
            }
            0
        }
    }
}

/// Moves the clock to the epoch if it is before that, or too far ahead of it.
pub fn clock_apply_epoch(allow_backwards: bool) {
    let timesyncd_usec = mtime(TIMESYNCD_CLOCK_FILE);
    let builtin_usec = TIME_EPOCH * USEC_PER_SEC;
    let epoch_usec = mtime(EPOCH_CLOCK_FILE)
        .max(timesyncd_usec)
        .max(builtin_usec);
    if epoch_usec == 0 {
        log_debug!("Clock epoch is 0, skipping clock adjustment.");
        return;
    }

    let now_usec = now(libc::CLOCK_REALTIME);
    let advance = now_usec < epoch_usec;
    if !advance && !(allow_backwards && now_usec > usec_add(epoch_usec, CLOCK_VALID_RANGE_USEC_MAX))
    {
        return;
    }

    let range = format_timespan(CLOCK_VALID_RANGE_USEC_MAX, USEC_PER_DAY);
    let ts = timespec_store(epoch_usec);
    if let Err(e) = clock_settime(ClockId::CLOCK_REALTIME, ts.into()) {
        if advance {
            log_error_errno!(e, "Current system time is before epoch, but cannot correct");
        } else {
            log_error_errno!(
                e,
                "Current system time is further ahead than {range} after epoch, but cannot correct"
            );
        }
        return;
    }

    let from = if epoch_usec == builtin_usec {
        "built-in epoch".to_owned()
    } else if epoch_usec == timesyncd_usec {
        format!("timestamp on {TIMESYNCD_CLOCK_FILE}")
    } else {
        format!("timestamp on {EPOCH_CLOCK_FILE}")
    };
    let time = format_timestamp(epoch_usec).unwrap_or_default();
    if advance {
        log_struct!(
            LOG_INFO,
            ["MESSAGE_ID" => SD_MESSAGE_TIME_BUMP, "REALTIME_USEC" => epoch_usec, "DIRECTION" => "forwards"],
            "System time advanced to {from}: {time}"
        );
    } else {
        log_struct!(
            LOG_INFO,
            ["MESSAGE_ID" => SD_MESSAGE_TIME_BUMP, "REALTIME_USEC" => epoch_usec, "DIRECTION" => "backwards"],
            "System time was further ahead than {range} after {from}, clock reset to {time}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_is_parsed() {
        assert_eq!(parse(b"315532800"), 315_532_800);
        assert_eq!(parse(b""), 0);
    }
}
