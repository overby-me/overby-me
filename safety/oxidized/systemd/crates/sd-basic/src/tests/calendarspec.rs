use super::*;
use crate::time::{
    TimestampStyle, USEC_INFINITY, USEC_PER_HOUR, format_timestamp_style, now, parse_timestamp,
};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The local time zone is a property of the process.
fn local_timezone() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Upstream fixes the directory of the zone files, which a build sandbox may not have.
fn needs_missing_zone_file(expression: &str) -> bool {
    let missing = expression.rsplit_once(" ").is_some_and(|(_, z)| {
        z.starts_with(|c: char| c.is_ascii_alphabetic()) && z.contains('/') && !timezone_is_valid(z)
    });
    if missing {
        eprintln!("no zone file, skipping {expression:?}");
    }
    missing
}

#[test]
fn a_timestamp_is_a_calendar_event() {
    let _lock = local_timezone();
    let x = now(libc::CLOCK_REALTIME);
    let c =
        calendar_spec_from_string(&format_timestamp_style(x, TimestampStyle::Us).unwrap()).unwrap();
    assert_eq!(parse_timestamp(&c.to_string()), Ok(x));
}

#[test]
fn hourly_bug_4031() {
    let _lock = local_timezone();
    let c = calendar_spec_from_string("hourly").unwrap();
    let n = now(libc::CLOCK_REALTIME);
    let u = calendar_spec_next_usec(&c, n).unwrap();
    let w = calendar_spec_next_usec(&c, u).unwrap();
    assert!(n < u && u <= n + USEC_PER_HOUR);
    assert!(u < w && w <= u + USEC_PER_HOUR);
}

#[test]
fn expressions_are_normalized() {
    let _lock = local_timezone();
    for (input, output) in [
        ("Sat,Thu,Mon-Wed,Sat-Sun", "Mon..Thu,Sat,Sun *-*-* 00:00:00"),
        (
            "Sat,Thu,Mon..Wed,Sat..Sun",
            "Mon..Thu,Sat,Sun *-*-* 00:00:00",
        ),
        ("Mon,Sun 12-*-* 2,1:23", "Mon,Sun 2012-*-* 01,02:23:00"),
        ("Wed *-1", "Wed *-*-01 00:00:00"),
        ("Wed-Wed,Wed *-1", "Wed *-*-01 00:00:00"),
        ("Wed..Wed,Wed *-1", "Wed *-*-01 00:00:00"),
        ("Wed, 17:48", "Wed *-*-* 17:48:00"),
        ("Wednesday,", "Wed *-*-* 00:00:00"),
        ("Wed-Sat,Tue 12-10-15 1:2:3", "Tue..Sat 2012-10-15 01:02:03"),
        (
            "Wed..Sat,Tue 12-10-15 1:2:3",
            "Tue..Sat 2012-10-15 01:02:03",
        ),
        ("*-*-7 0:0:0", "*-*-07 00:00:00"),
        ("10-15", "*-10-15 00:00:00"),
        ("monday *-12-* 17:00", "Mon *-12-* 17:00:00"),
        ("Mon,Fri *-*-3,1,2 *:30:45", "Mon,Fri *-*-01,02,03 *:30:45"),
        ("12,14,13,12:20,10,30", "*-*-* 12,13,14:10,20,30:00"),
        ("mon,fri *-1/2-1,3 *:30:45", "Mon,Fri *-01/2-01,03 *:30:45"),
        ("03-05 08:05:40", "*-03-05 08:05:40"),
        ("08:05:40", "*-*-* 08:05:40"),
        ("05:40", "*-*-* 05:40:00"),
        ("Sat,Sun 12-05 08:05:40", "Sat,Sun *-12-05 08:05:40"),
        ("Sat,Sun 08:05:40", "Sat,Sun *-*-* 08:05:40"),
        ("2003-03-05 05:40", "2003-03-05 05:40:00"),
        ("2003-03-05", "2003-03-05 00:00:00"),
        ("03-05", "*-03-05 00:00:00"),
        ("hourly", "*-*-* *:00:00"),
        ("daily", "*-*-* 00:00:00"),
        ("monthly", "*-*-01 00:00:00"),
        ("weekly", "Mon *-*-* 00:00:00"),
        ("minutely", "*-*-* *:*:00"),
        ("quarterly", "*-01,04,07,10-01 00:00:00"),
        ("semi-annually", "*-01,07-01 00:00:00"),
        ("annually", "*-01-01 00:00:00"),
        ("*:2/3", "*-*-* *:02/3:00"),
        ("2015-10-25 01:00:00 uTc", "2015-10-25 01:00:00 UTC"),
        (
            "2015-10-25 01:00:00 Asia/Vladivostok",
            "2015-10-25 01:00:00 Asia/Vladivostok",
        ),
        (
            "weekly Pacific/Auckland",
            "Mon *-*-* 00:00:00 Pacific/Auckland",
        ),
        ("2016-03-27 03:17:00.4200005", "2016-03-27 03:17:00.420001"),
        ("2016-03-27 03:17:00/0.42", "2016-03-27 03:17:00/0.420000"),
        ("9..11,13:00,30", "*-*-* 09..11,13:00,30:00"),
        ("1..3-1..3 1..3:1..3", "*-01..03-01..03 01..03:01..03:00"),
        ("00:00:1.125..2.125", "*-*-* 00:00:01.125000..02.125000"),
        ("00:00:1.0..3.8", "*-*-* 00:00:01..03"),
        ("00:00:01..03", "*-*-* 00:00:01..03"),
        ("00:00:01/2,02..03", "*-*-* 00:00:01/2,02..03"),
        ("*:4,30:0..3", "*-*-* *:04,30:00..03"),
        ("*:4,30:0/1", "*-*-* *:04,30:*"),
        ("*:4,30:0/1,3,5", "*-*-* *:04,30:*"),
        ("*-*~1 Utc", "*-*~01 00:00:00 UTC"),
        ("*-*~05,3 ", "*-*~03,05 00:00:00"),
        ("*-*~* 00:00:00", "*-*-* 00:00:00"),
        ("Monday", "Mon *-*-* 00:00:00"),
        ("Monday *-*-*", "Mon *-*-* 00:00:00"),
        ("*-*-*", "*-*-* 00:00:00"),
        ("*:*:*", "*-*-* *:*:*"),
        ("*:*", "*-*-* *:*:00"),
        ("12:*", "*-*-* 12:*:00"),
        ("*:30", "*-*-* *:30:00"),
        ("93..00-*-*", "1993..2000-*-* 00:00:00"),
        ("00..07-*-*", "2000..2007-*-* 00:00:00"),
        ("*:20..39/5", "*-*-* *:20..35/5:00"),
        ("00:00:20..40/1", "*-*-* 00:00:20..40"),
        ("*~03/1,03..05", "*-*~03/1,03..05 00:00:00"),
        ("@1493187147", "2017-04-26 06:12:27 UTC"),
        ("@1493187147 UTC", "2017-04-26 06:12:27 UTC"),
        ("@0", "1970-01-01 00:00:00 UTC"),
        ("@0 UTC", "1970-01-01 00:00:00 UTC"),
        ("*:05..05", "*-*-* *:05:00"),
        ("*:05..10/6", "*-*-* *:05:00"),
    ] {
        if needs_missing_zone_file(output) {
            continue;
        }
        let c = calendar_spec_from_string(input).unwrap_or_else(|e| panic!("{input}: {e}"));
        assert_eq!(c.to_string(), output, "{input}");
        assert_eq!(
            calendar_spec_from_string(output).unwrap().to_string(),
            output
        );
        let _ = calendar_spec_next_usec(&c, now(libc::CLOCK_REALTIME));
    }
}

#[test]
fn the_next_elapse_is_found() {
    let _lock = local_timezone();
    for (input, tz, after, expect) in [
        ("2016-03-27 03:17:00", "", 12345, 1459048620000000),
        (
            "2016-03-27 03:17:00",
            "Europe/Berlin",
            12345,
            1459041420000000,
        ),
        (
            "2016-03-27 03:17:00",
            "Europe/Helsinki",
            12345,
            USEC_INFINITY,
        ),
        ("2016-03-27 03:17:00 UTC", "", 12345, 1459048620000000),
        ("2016-03-27 03:17:00 UTC", "", 12345, 1459048620000000),
        (
            "2016-03-27 03:17:00 UTC",
            "Europe/Berlin",
            12345,
            1459048620000000,
        ),
        (
            "2016-03-27 03:17:00 UTC",
            "Europe/Helsinki",
            12345,
            1459048620000000,
        ),
        (
            "2016-03-27 03:17:00.420000001 UTC",
            "Europe/Helsinki",
            12345,
            1459048620420000,
        ),
        (
            "2016-03-27 03:17:00.4200005 UTC",
            "Europe/Helsinki",
            12345,
            1459048620420001,
        ),
        (
            "2015-11-13 09:11:23.42",
            "Europe/Helsinki",
            12345,
            1447398683420000,
        ),
        (
            "2015-11-13 09:11:23.42/1.77",
            "Europe/Helsinki",
            1447398683420000,
            1447398685190000,
        ),
        (
            "2015-11-13 09:11:23.42/1.77",
            "Europe/Helsinki",
            1447398683419999,
            1447398683420000,
        ),
        (
            "Sun 16:00:00",
            "Europe/Berlin",
            1456041600123456,
            1456066800000000,
        ),
        ("*-04-31", "", 12345, USEC_INFINITY),
        ("2016-02~01 UTC", "", 12345, 1456704000000000),
        ("Mon 2017-05~01..07 UTC", "", 12345, 1496016000000000),
        ("Mon 2017-05~07/1 UTC", "", 12345, 1496016000000000),
        (
            "*-*-01/5 04:00:00 UTC",
            "",
            1646010000000000,
            1646107200000000,
        ),
        (
            "*-01/7-01 04:00:00 UTC",
            "",
            1664607600000000,
            1672545600000000,
        ),
        (
            "2017-08-06 9,11,13,15,17:00 UTC",
            "",
            1502029800000000,
            1502031600000000,
        ),
        (
            "2017-08-06 9..17/2:00 UTC",
            "",
            1502029800000000,
            1502031600000000,
        ),
        (
            "2016-12-* 3..21/6:00 UTC",
            "",
            1482613200000001,
            1482634800000000,
        ),
        (
            "2017-09-24 03:30:00 Pacific/Auckland",
            "",
            12345,
            1506177000000000,
        ),
        (
            "2017-09-24 02:30:00 Pacific/Auckland",
            "",
            12345,
            USEC_INFINITY,
        ),
        (
            "2017-04-02 02:30:00 Pacific/Auckland",
            "",
            12345,
            1491053400000000,
        ),
        (
            "2017-04-02 02:30:00 Pacific/Auckland",
            "",
            1491053400000000,
            USEC_INFINITY,
        ),
        (
            "2017-04-02 03:30:00 Pacific/Auckland",
            "",
            12345,
            1491060600000000,
        ),
        (
            "2017-09-09 20:42:00 Pacific/Auckland",
            "",
            12345,
            1504946520000000,
        ),
        (
            "2017-09-09 20:42:00 Pacific/Auckland",
            "Europe/Helsinki",
            12345,
            1504946520000000,
        ),
        (
            "Sun *-*-* 01:00:00 Europe/Dublin",
            "",
            1616412478000000,
            1617494400000000,
        ),
        (
            "Sun *-*-* 01:00:00 Europe/Dublin",
            "IST",
            1616412478000000,
            1617494400000000,
        ),
        (
            "hourly",
            "IST-1GMT-0,M10.5.0/1,M3.5.0/1",
            1743292800000000,
            1743296400000000,
        ),
        (
            "*-*-1/11 23:00:00 UTC",
            "",
            1763938800000000,
            1764630000000000,
        ),
    ] {
        if needs_missing_zone_file(input) {
            continue;
        }
        // An empty string stands for UTC, as does an unset variable in a build sandbox.
        let zone = if tz.is_empty() || tz.contains(',') {
            tz.to_owned()
        } else {
            format!(":{tz}")
        };
        let next = with_timezone(&zone, || {
            calendar_spec_next_usec(&calendar_spec_from_string(input)?, after)
        });
        let expect = if expect == USEC_INFINITY {
            Err(Errno::ENOENT)
        } else {
            Ok(expect)
        };
        assert_eq!(next, expect, "{input:?} in {tz:?} after {after}");
    }
}

#[test]
fn bad_expressions_are_refused() {
    let _lock = local_timezone();
    for (input, error) in [
        ("test", Errno::EINVAL),
        (" utc", Errno::EINVAL),
        ("    ", Errno::EINVAL),
        ("", Errno::EINVAL),
        ("7", Errno::EINVAL),
        ("121212:1:2", Errno::EINVAL),
        ("2000-03-05.23 00:00:00", Errno::EINVAL),
        ("2000-03-05 00:00.1:00", Errno::EINVAL),
        ("00:00:00/0.00000001", Errno::ERANGE),
        ("00:00:00.0..00.9", Errno::EINVAL),
        ("2016~11-22", Errno::EINVAL),
        ("*-*~5/5", Errno::EINVAL),
        ("Monday.. 12:00", Errno::EINVAL),
        ("Monday..", Errno::EINVAL),
        ("-00:+00/-5", Errno::EINVAL),
        ("00:+00/-5", Errno::EINVAL),
        ("2016- 11- 24 12: 30: 00", Errno::EINVAL),
        ("*~29", Errno::EINVAL),
        ("*~16..31", Errno::EINVAL),
        ("12..1/2-*", Errno::EINVAL),
        ("20/4:00", Errno::EINVAL),
        ("00:00/60", Errno::EINVAL),
        ("00:00:2300", Errno::ERANGE),
        ("00:00:18446744073709551615", Errno::ERANGE),
        ("@88588582097858858", Errno::ERANGE),
        ("*:4,30:*,5", Errno::EINVAL),
        ("*:4,30:5,*", Errno::EINVAL),
        ("*:4,30:*\n", Errno::EINVAL),
    ] {
        assert_eq!(calendar_spec_from_string(input), Err(error), "{input:?}");
    }
}

#[test]
fn a_weekday_that_conflicts_with_the_date_is_noticed() {
    let _lock = local_timezone();
    let conflict =
        |s: &str| calendar_spec_weekday_conflicts(&calendar_spec_from_string(s).unwrap());
    assert_eq!(conflict("Thu 2027-01-01"), Some(4));
    assert_eq!(conflict("Fri 2027-01-01"), None);
    assert_eq!(conflict("Thu *-*-*"), None);
    assert_eq!(conflict("Thu 2027-02-31"), None);
}
