//! Ports of the formatting helpers in upstream's `src/basic/time-util.c`.

pub const USEC_INFINITY: u64 = u64::MAX;
const USEC_PER_SEC: u64 = 1_000_000;
const USEC_PER_MINUTE: u64 = 60 * USEC_PER_SEC;

const UNITS: &[(&str, u64)] = &[
    ("y", 31_557_600 * USEC_PER_SEC),
    ("month", 2_629_800 * USEC_PER_SEC),
    ("w", 7 * 24 * 60 * USEC_PER_MINUTE),
    ("d", 24 * 60 * USEC_PER_MINUTE),
    ("h", 60 * USEC_PER_MINUTE),
    ("min", USEC_PER_MINUTE),
    ("s", USEC_PER_SEC),
    ("ms", 1000),
    ("us", 1),
];

/// `format_timespan()`: render `t` microseconds, dropping what is below
/// `accuracy` once something has been printed. `systemctl show` uses an
/// accuracy of 0.
#[must_use]
pub fn format_timespan(mut t: u64, accuracy: u64) -> String {
    if t == USEC_INFINITY {
        return "infinity".to_owned();
    }
    if t == 0 {
        return "0".to_owned();
    }

    let decimals = |mut v: u64| {
        let mut n = 0i32;
        while v > 1 {
            v /= 10;
            n += 1;
        }
        n
    };

    let mut out = String::new();
    for &(suffix, unit) in UNITS {
        if t == 0 || (t < accuracy && !out.is_empty()) {
            break;
        }
        if t < unit {
            continue;
        }
        let (whole, mut rest) = (t / unit, t % unit);
        if !out.is_empty() {
            out.push(' ');
        }
        if t < USEC_PER_MINUTE && rest > 0 {
            let dropped = decimals(accuracy);
            let digits = decimals(unit) - dropped;
            rest /= 10u64.pow(dropped as u32);
            if digits > 0 {
                out.push_str(&format!(
                    "{whole}.{rest:0width$}{suffix}",
                    width = digits as usize
                ));
                return out;
            }
        }
        out.push_str(&format!("{whole}{suffix}"));
        t %= unit;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_upstream_renderings() {
        for (usec, expected) in [
            (0, "0"),
            (USEC_INFINITY, "infinity"),
            (100_000, "100ms"),
            (USEC_PER_SEC, "1s"),
            (1_500_000, "1.500000s"),
            (1_234, "1.234ms"),
            (90 * USEC_PER_SEC, "1min 30s"),
            (USEC_PER_MINUTE + 1, "1min 1us"),
            (86_400 * USEC_PER_SEC, "1d"),
        ] {
            assert_eq!(format_timespan(usec, 0), expected);
        }
    }

    #[test]
    fn accuracy_limits_the_decimals() {
        assert_eq!(format_timespan(1_234_567, 1000), "1.234s");
        assert_eq!(format_timespan(1_234_567, USEC_PER_SEC), "1s");
        assert_eq!(format_timespan(USEC_PER_MINUTE + 500, USEC_PER_SEC), "1min");
    }
}
