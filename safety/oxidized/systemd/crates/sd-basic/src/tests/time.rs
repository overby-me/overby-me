//! From `src/test/test-time-util.c`.

use super::*;
use crate::log::LOG_DEBUG;

#[path = "in_child.rs"]
mod in_child;
use in_child::in_child;

fn have_timezones() -> bool {
    std::path::Path::new("/usr/share/zoneinfo/Europe/Berlin").exists()
}

#[test]
fn test_verify_timezone() {
    if have_timezones() {
        assert_eq!(verify_timezone("Europe/Berlin", LOG_DEBUG), Ok(()));
        assert_eq!(verify_timezone("Australia/Sydney", LOG_DEBUG), Ok(()));
        assert_eq!(verify_timezone("Europe", LOG_DEBUG), Err(Errno::EISDIR));
    }
    assert_eq!(verify_timezone("UTC", LOG_DEBUG), Ok(()));
    assert_eq!(
        verify_timezone("Europe/Do not exist", LOG_DEBUG),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        verify_timezone("Europe/DoNotExist", LOG_DEBUG),
        Err(Errno::ENOENT)
    );
    assert_eq!(
        verify_timezone("/DoNotExist", LOG_DEBUG),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        verify_timezone("DoNotExist/", LOG_DEBUG),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        verify_timezone("Europe//Berlin", LOG_DEBUG),
        Err(Errno::EINVAL)
    );
    assert_eq!(verify_timezone("", LOG_DEBUG), Err(Errno::EINVAL));
    assert_eq!(
        verify_timezone(&"a".repeat(4096), LOG_DEBUG),
        Err(Errno::ENAMETOOLONG)
    );
}

#[test]
fn test_get_timezones() {
    let zones = get_timezones().unwrap();
    assert!(zones.iter().any(|z| z == "UTC"));
    assert!(zones.is_sorted());
    for zone in &zones {
        assert_eq!(verify_timezone(zone, LOG_DEBUG), Ok(()), "{zone}");
    }
}

#[test]
fn test_usec_arithmetic() {
    for (a, b, sum) in [
        (0, 0, 0),
        (1, 4, 5),
        (USEC_INFINITY, 5, USEC_INFINITY),
        (5, USEC_INFINITY, USEC_INFINITY),
        (USEC_INFINITY - 5, 2, USEC_INFINITY - 3),
        (USEC_INFINITY - 2, 2, USEC_INFINITY),
        (USEC_INFINITY - 1, 2, USEC_INFINITY),
        (USEC_INFINITY, 2, USEC_INFINITY),
    ] {
        assert_eq!(usec_add(a, b), sum, "{a} + {b}");
    }
    for (a, b, difference) in [
        (0, 0, 0),
        (0, 2, 0),
        (0, USEC_INFINITY, 0),
        (1, 0, 1),
        (1, 1, 0),
        (1, 2, 0),
        (1, USEC_INFINITY, 0),
        (USEC_INFINITY - 1, 0, USEC_INFINITY - 1),
        (USEC_INFINITY - 1, 1, USEC_INFINITY - 2),
        (USEC_INFINITY - 1, USEC_INFINITY - 2, 1),
        (USEC_INFINITY - 1, USEC_INFINITY - 1, 0),
        (USEC_INFINITY - 1, USEC_INFINITY, 0),
        (USEC_INFINITY, 0, USEC_INFINITY),
        (USEC_INFINITY, 1, USEC_INFINITY),
        (USEC_INFINITY, USEC_INFINITY, USEC_INFINITY),
    ] {
        assert_eq!(usec_sub_unsigned(a, b), difference, "{a} - {b}");
    }
}

fn assert_similar(a: Usec, b: Usec) {
    assert!(a.abs_diff(b) < 10 * USEC_PER_SEC, "{a} {b}");
}

#[test]
fn test_usec_shift_clock() {
    use libc::{CLOCK_BOOTTIME, CLOCK_MONOTONIC, CLOCK_REALTIME, CLOCK_REALTIME_ALARM};
    const H: Usec = USEC_PER_HOUR;

    let rt = now(CLOCK_REALTIME);
    let mn = now(CLOCK_MONOTONIC);
    let bt = now(CLOCK_BOOTTIME);

    assert_eq!(
        usec_shift_clock(USEC_INFINITY, CLOCK_REALTIME, CLOCK_MONOTONIC),
        USEC_INFINITY
    );
    assert_similar(
        usec_shift_clock(rt + H, CLOCK_REALTIME, CLOCK_MONOTONIC),
        mn + H,
    );
    assert_similar(
        usec_shift_clock(rt + 2 * H, CLOCK_REALTIME, CLOCK_BOOTTIME),
        bt + 2 * H,
    );
    assert_eq!(
        usec_shift_clock(rt + 3 * H, CLOCK_REALTIME, CLOCK_REALTIME_ALARM),
        rt + 3 * H
    );
    assert_similar(
        usec_shift_clock(mn + 4 * H, CLOCK_MONOTONIC, CLOCK_REALTIME_ALARM),
        rt + 4 * H,
    );
    assert_similar(
        usec_shift_clock(mn + 5 * H, CLOCK_MONOTONIC, CLOCK_BOOTTIME),
        bt + 5 * H,
    );
    assert_eq!(
        usec_shift_clock(mn + 6 * H, CLOCK_MONOTONIC, CLOCK_MONOTONIC),
        mn + 6 * H
    );
    assert_similar(
        usec_shift_clock(bt + 7 * H, CLOCK_BOOTTIME, CLOCK_MONOTONIC),
        mn + 7 * H,
    );
    assert_similar(
        usec_shift_clock(bt + 8 * H, CLOCK_BOOTTIME, CLOCK_REALTIME_ALARM),
        rt + 8 * H,
    );
    assert_eq!(
        usec_shift_clock(bt + 9 * H, CLOCK_BOOTTIME, CLOCK_BOOTTIME),
        bt + 9 * H
    );
    if mn > USEC_PER_MINUTE {
        let (a, b) = (30 * USEC_PER_SEC, 50 * USEC_PER_SEC);
        assert_similar(
            usec_shift_clock(rt - a, CLOCK_REALTIME_ALARM, CLOCK_MONOTONIC),
            mn - a,
        );
        assert_similar(
            usec_shift_clock(rt - b, CLOCK_REALTIME, CLOCK_BOOTTIME),
            bt - b,
        );
    }
}

#[test]
fn test_map_clock_usec() {
    let there_and_back = |x| {
        let y = map_clock_usec(x, libc::CLOCK_REALTIME, libc::CLOCK_MONOTONIC);
        (
            y,
            map_clock_usec(y, libc::CLOCK_MONOTONIC, libc::CLOCK_REALTIME),
        )
    };
    let nowr = now(libc::CLOCK_REALTIME);
    for x in [nowr, nowr + USEC_PER_WEEK, nowr - USEC_PER_WEEK] {
        let (y, z) = there_and_back(x);
        // The machine may not be up for long enough to express a week ago.
        if y != 0 {
            assert!(z.abs_diff(x) < USEC_PER_HOUR);
        }
    }
}

#[test]
fn test_in_utc_timezone() {
    in_child(|| {
        with_timezone("UTC", || {
            assert!(in_utc_timezone());
            assert_eq!(get_tzname(false).as_deref(), Some("UTC"));
            assert_eq!(get_tzname(true).as_deref(), Some("UTC"));
        });
        with_timezone("CET-1CEST,M3.5.0,M10.5.0/3", || {
            assert!(!in_utc_timezone());
            assert_eq!(get_tzname(false).as_deref(), Some("CET"));
            assert_eq!(get_tzname(true).as_deref(), Some("CEST"));
        });
    });
}

#[test]
fn test_parse_calendar_date() {
    assert_eq!(
        parse_calendar_date("2000-01-01"),
        Ok(946_684_800 * USEC_PER_SEC)
    );
    assert_eq!(parse_calendar_date("1970-01-01"), Ok(0));
    assert_eq!(
        parse_calendar_date("2000-02-29"),
        Ok(951_782_400 * USEC_PER_SEC)
    );
    for bad in [
        "2023-02-29",
        "2023-04-31",
        "2023-13-01",
        "2023-00-01",
        "",
        "not-a-date",
        "2023-06-15T00:00:00",
        "2023/06/15",
        "06-15-2023",
    ] {
        assert_eq!(parse_calendar_date(bad), Err(Errno::EINVAL), "{bad}");
    }
    assert_eq!(parse_calendar_date("1960-03-25"), Err(Errno::ERANGE));
}

#[test]
fn test_parse_birth_date() {
    for (text, expected) in [
        ("2000-06-15", (100, 5, 15)),
        ("1960-03-25", (60, 2, 25)),
        ("1969-12-31", (69, 11, 31)),
    ] {
        let tm = parse_birth_date(text).unwrap();
        assert_eq!((tm.tm_year, tm.tm_mon, tm.tm_mday), expected);
        assert!(birth_date_is_set(&tm));
    }
    assert!(!birth_date_is_set(&birth_date_unset()));
    for bad in [
        "2023-02-29",
        "2023-04-31",
        "",
        "not-a-date",
        "2023-06-15T00:00:00",
    ] {
        assert!(matches!(parse_birth_date(bad), Err(Errno::EINVAL)), "{bad}");
    }
}

#[test]
fn test_jiffies() {
    let hz = sysconf_clock_ticks_cached();
    assert_eq!(jiffies_to_usec(0), 0);
    assert_eq!(jiffies_to_usec(hz as u32), USEC_PER_SEC);
    assert_eq!(usec_to_jiffies(USEC_PER_SEC), hz as u32);
    assert_eq!(usec_to_jiffies(1), 1);
}

#[test]
fn test_sleep_and_timers() {
    let before = now(libc::CLOCK_MONOTONIC);
    assert_eq!(usleep_safe(0), Ok(()));
    assert_eq!(usleep_safe(2 * USEC_PER_MSEC), Ok(()));
    assert!(now(libc::CLOCK_MONOTONIC) - before >= 2 * USEC_PER_MSEC);
    assert!(time_change_fd().is_ok());
    assert!(clock_supported(libc::CLOCK_MONOTONIC));
    assert!(!clock_supported(1000));
}

#[test]
fn test_stored_times() {
    let tv = timeval_store(1_500_000);
    assert_eq!((tv.tv_sec, tv.tv_usec), (1, 500_000));
    assert_eq!(timeval_load(&tv), 1_500_000);
    assert_eq!(timeval_load(&timeval_store(USEC_INFINITY)), USEC_INFINITY);
}

#[test]
fn test_timestamp_styles() {
    for style in [
        TimestampStyle::Pretty,
        TimestampStyle::Us,
        TimestampStyle::Utc,
        TimestampStyle::UsUtc,
        TimestampStyle::Unix,
    ] {
        assert_eq!(
            timestamp_style_from_string(timestamp_style_to_string(style).unwrap()),
            Some(style)
        );
    }
    assert_eq!(timestamp_style_from_string("µs"), Some(TimestampStyle::Us));
    assert_eq!(
        timestamp_style_from_string("μs+utc"),
        Some(TimestampStyle::UsUtc)
    );
    assert_eq!(timestamp_style_from_string("date"), None);
}

/// `src/test/test-date.c`. Other tests change the time zone.
#[test]
fn test_date() {
    in_child(|| {
        fn passes(p: &str) {
            let t = parse_timestamp(p).unwrap_or_else(|e| panic!("{p}: {e}"));
            let text = format_timestamp_style(t, TimestampStyle::Us).unwrap();
            assert_eq!(parse_timestamp(&text), Ok(t), "{p}: {text}");
            assert!(format_timestamp_relative(t).is_some());
        }
        let fails = |p: &str| assert!(parse_timestamp(p).is_err(), "{p}");

        for p in [
            "17:41",
            "18:42:44",
            "18:42:44.0",
            "18:42:44.999999999999",
            "12-10-02 12:13:14",
            "12-10-2 12:13:14",
            "12-10-03 12:13",
            "2012-12-30 18:42",
            "2012-10-02",
            "Mar 12 12:01:01",
            "Mar 12 12:01:01.687197",
            "Tue 2012-10-02",
            "yesterday",
            "today",
            "tomorrow",
        ] {
            passes(p);
            passes(&format!("{p} UTC"));
        }

        let have_seoul = std::path::Path::new("/usr/share/zoneinfo/Asia/Seoul").exists();
        for p in [
            "16:20 UTC",
            "16:20 Asia/Seoul",
            "tomorrow Asia/Seoul",
            "2012-12-30 18:42 Asia/Seoul",
            "now",
            "+2d",
            "+2y 4d",
            "5months ago",
            "@1395716396",
        ] {
            if !p.contains("Seoul") || have_seoul {
                passes(p);
                fails(&format!("{p} UTC"));
            }
        }

        assert!(parse_timestamp("1970-1-1 UTC").is_ok());
        passes("1970-1-1 00:00:01 UTC");
        for p in [
            "1969-12-31 UTC",
            "-1000y",
            "today UTC UTC",
            "now Asia/Seoul",
            "+2d Asia/Seoul",
            "@1395716396 Asia/Seoul",
        ] {
            fails(p);
        }

        passes("9999-12-30 23:59:59 UTC");
        fails("9999-12-31 00:00:00 UTC");
        fails("10000-01-01 00:00:00 UTC");
    });
}
