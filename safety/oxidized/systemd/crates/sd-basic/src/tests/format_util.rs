use super::*;

#[test]
fn test_format_bytes() {
    type F = FormatBytesFlag;
    let flags = [
        F::USE_IEC | F::BELOW_POINT,
        F::USE_IEC,
        F::USE_IEC | F::ALWAYS_POINT,
        F::BELOW_POINT,
        F::empty(),
        F::ALWAYS_POINT,
    ];
    const K: u64 = 1024;
    for (value, trailing_b, expected) in [
        (900, true, ["900B", "900B", "900B", "900B", "900B", "900B"]),
        (900, false, ["900", "900", "900", "900", "900", "900"]),
        (1023, true, ["1023B", "1023B", "1023B", "1K", "1K", "1.0K"]),
        (1023, false, ["1023", "1023", "1023", "1K", "1K", "1.0K"]),
        (1024, true, ["1K", "1K", "1.0K", "1K", "1K", "1.0K"]),
        (1024, false, ["1K", "1K", "1.0K", "1K", "1K", "1.0K"]),
        (1100, true, ["1K", "1K", "1.0K", "1.1K", "1K", "1.1K"]),
        (1500, true, ["1.4K", "1K", "1.4K", "1.5K", "1K", "1.5K"]),
        (
            3 * K.pow(2),
            true,
            ["3M", "3M", "3.0M", "3.1M", "3M", "3.1M"],
        ),
        (
            3 * K.pow(3),
            true,
            ["3G", "3G", "3.0G", "3.2G", "3G", "3.2G"],
        ),
        (
            3 * K.pow(4),
            true,
            ["3T", "3T", "3.0T", "3.2T", "3T", "3.2T"],
        ),
        (
            3 * K.pow(5),
            true,
            ["3P", "3P", "3.0P", "3.3P", "3P", "3.3P"],
        ),
        (
            3 * K.pow(6),
            true,
            ["3E", "3E", "3.0E", "3.4E", "3E", "3.4E"],
        ),
    ] {
        let extra = if trailing_b {
            F::TRAILING_B
        } else {
            F::empty()
        };
        for (flag, expected) in flags.iter().zip(expected) {
            assert_eq!(
                format_bytes_full(value, *flag | extra).as_deref(),
                Some(expected),
                "{value} {flag:?}"
            );
        }
    }
    assert_eq!(format_bytes_full(u64::MAX, F::empty()), None);
}
