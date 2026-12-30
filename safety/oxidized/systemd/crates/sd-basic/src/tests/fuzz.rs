//! The targets of upstream's `src/fuzz` for this crate, see `fuzz-harness`.

use crate::bus_label::{bus_label_escape, bus_label_unescape};
use crate::calendarspec::{
    calendar_spec_from_string, calendar_spec_next_usec, calendar_spec_to_string,
    calendar_spec_valid,
};
use crate::env_file::{load_env_data, load_env_data_pairs};
use crate::hostname_setup::read_etc_hostname_stream;
use crate::log::fuzz_setup_logging;
use crate::pcre2_util::Pattern;
use crate::time::{
    TimestampStyle, USEC_PER_SEC, format_timestamp, format_timestamp_style, parse_nsec, parse_sec,
    parse_sec_def_infinity, parse_sec_fix_0, parse_time, parse_timestamp, timezone_is_valid,
};
use fuzz_harness::{Target, text};

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_calendarspec() {
    fuzz_setup_logging();
    Target::new("fuzz-calendarspec")
        .words([
            "Mon",
            "Sun",
            "*:0/15",
            "~1",
            "UTC",
            "2199",
            "1970",
            "Europe/Berlin",
        ])
        .run(|data| {
            let Ok(mut spec) = calendar_spec_from_string(&text(data)) else {
                return;
            };
            assert!(calendar_spec_valid(&spec));
            let p = calendar_spec_to_string(&spec);
            assert!(calendar_spec_valid(&calendar_spec_from_string(&p).unwrap()));

            let usecs = data.splitn(2, |b| *b == 0).nth(1).unwrap_or_default();
            let mut usec = parse_time(&text(usecs), 1).unwrap_or(0);
            // With a time zone each step forks.
            spec.timezone = None;
            for _ in 0..20 {
                let Ok(next) = calendar_spec_next_usec(&spec, usec) else {
                    break;
                };
                assert!(next > usec);
                usec = next;
                let _ = format_timestamp(usec);
            }
        });
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_env_file() {
    fuzz_setup_logging();
    Target::new("fuzz-env-file").run(|data| {
        let _ = load_env_data(data, "");
        let pairs = load_env_data_pairs(data, "").unwrap_or_default();
        assert!(pairs.len().is_multiple_of(2));
    });
}

#[test]
#[ignore = "takes long"]
fn fuzz_time_util() {
    fuzz_setup_logging();
    Target::without_corpus("fuzz-time-util")
        .seeds([
            "Thu 2015-06-18 02:47:01.123456 UTC",
            "2015-06-18T02:47:01Z",
            "2015-06-18 02:47:01 Europe/Berlin",
            "+3h30min 5.5s",
            "-1year 2month",
            "@1395716396.000001",
            "5 days ago",
            "yesterday",
            "infinity",
            "1y 12month 4w 3us 5ns 1.25ms",
        ])
        .run(|data| {
            let t = text(data);
            if let Ok(usec) = parse_timestamp(&t) {
                for style in [
                    TimestampStyle::Pretty,
                    TimestampStyle::UsUtc,
                    TimestampStyle::Unix,
                    TimestampStyle::Date,
                ] {
                    let _ = format_timestamp_style(usec, style);
                }
            }
            let _ = parse_sec(&t);
            let _ = parse_sec_fix_0(&t);
            let _ = parse_sec_def_infinity(&t);
            let _ = parse_time(&t, USEC_PER_SEC);
            let _ = parse_nsec(&t);
            let _ = timezone_is_valid(&t);
        });
}

#[test]
#[ignore = "takes long"]
fn fuzz_hostname_setup() {
    fuzz_setup_logging();
    Target::without_corpus("fuzz-hostname-setup")
        .seeds([
            "# comment\n\nfoo.example.com.\n",
            "host-????-$\n",
            "a\u{e4}\n",
        ])
        .run(|data| {
            let mut data = data;
            let _ = read_etc_hostname_stream(&mut data, true);
        });
}

#[test]
#[ignore = "takes long"]
fn fuzz_bus_label() {
    Target::without_corpus("fuzz-bus-label")
        .seeds(["foo_2eservice", "_", "_31_a_g0", "_c3_a4"])
        .run(|data| {
            let label = String::from_utf8_lossy(data);
            let _ = bus_label_escape(&bus_label_unescape(&label));
        });
}

/// A pattern, a zero byte and what it is searched in. The first byte says whether it is about characters.
#[test]
#[ignore = "takes long"]
fn fuzz_pattern() {
    fuzz_setup_logging();
    Target::without_corpus("fuzz-pattern")
        .seeds([
            &b"\0a+(b|c)*?d\\1\0aabcbd"[..],
            "\u{1}(?i)\\p{L}+\\X(*sr:é.)\0Éé한é.".as_bytes(),
            "\u{3}[[:^alpha:]\\w-[α-ω]]{2,}(?<=.)\\b\0a αβ\u{300}".as_bytes(),
            b"\x01(?<n>x)(?&n)(?(1)\\C|(*SKIP))$\0\xc3\xa9xx",
            b"\x02(?[\\d & [1-3] + !\\W])\\R|\\k<n>(?<n>\\N{U+e9})\0 1\r\n",
        ])
        .words([
            "(*UTF)",
            "(*UCP)",
            "(*SKIP)",
            "(*THEN)",
            "(*ACCEPT)",
            "(*asr:",
            "(?<=",
            "(?!",
            "(?>",
            "(?|",
            "(?R)",
            "(?(1)",
            "(?[",
            "\\p{",
            "\\X",
            "\\C",
            "\\K",
            "\\Q",
            "\\x{",
            "[[:alpha:]]",
            "{2,3}",
            "{0}",
        ])
        .max_len(1000)
        .run(|data| {
            let Some((first, data)) = data.split_first() else {
                return;
            };
            let (pattern, subject) = match data.iter().position(|c| *c == 0) {
                Some(n) => (&data[..n], &data[n + 1..]),
                None => (data, &b"a\xc3\xa9 1"[..]),
            };
            let start = ["", "(*UTF)", "(*UCP)", "(*UTF)(*UCP)"][usize::from(first & 3)];
            // Its limit for steps back is for ten times as long as a round should take.
            let pattern = [b"(*LIMIT_MATCH=100000)", start.as_bytes(), pattern].concat();
            let Ok(p) = Pattern::new(&pattern, first & 4 != 0) else {
                return;
            };
            if let Ok(Some(range)) = p.find(subject) {
                assert!(range.start <= range.end && range.end <= subject.len());
            }
        });
}
