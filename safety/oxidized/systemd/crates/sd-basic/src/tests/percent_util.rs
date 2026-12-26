use super::*;

#[test]
fn parse_percent_vectors() {
    assert_eq!(parse_percent(""), Err(Errno::EINVAL));
    assert_eq!(parse_percent("foo"), Err(Errno::EINVAL));
    assert_eq!(parse_percent("0"), Err(Errno::EINVAL));
    assert_eq!(parse_percent("0.1"), Err(Errno::EINVAL));
    assert_eq!(parse_percent("50"), Err(Errno::EINVAL));
    assert_eq!(parse_percent("100"), Err(Errno::EINVAL));
    assert_eq!(parse_percent("-1"), Err(Errno::EINVAL));
    assert_eq!(parse_percent("0%"), Ok(0));
    assert_eq!(parse_percent("55%"), Ok(55));
    assert_eq!(parse_percent("100%"), Ok(100));
    assert_eq!(parse_percent("-7%"), Err(Errno::ERANGE));
    assert_eq!(parse_percent("107%"), Err(Errno::ERANGE));
    assert_eq!(parse_percent("%"), Err(Errno::EINVAL));
    assert_eq!(parse_percent("%%"), Err(Errno::EINVAL));
    assert_eq!(parse_percent("%1"), Err(Errno::EINVAL));
    assert_eq!(parse_percent("1%%"), Err(Errno::EINVAL));
    assert_eq!(parse_percent("3.2%"), Err(Errno::EINVAL));
}

#[test]
fn parse_percent_unbounded_vectors() {
    assert_eq!(parse_percent_unbounded("101%"), Ok(101));
    assert_eq!(parse_percent_unbounded("400%"), Ok(400));
}

#[test]
fn parse_permille_vectors() {
    assert_eq!(parse_permille(""), Err(Errno::EINVAL));
    assert_eq!(parse_permille("foo"), Err(Errno::EINVAL));
    assert_eq!(parse_permille("0"), Err(Errno::EINVAL));
    assert_eq!(parse_permille("50"), Err(Errno::EINVAL));
    assert_eq!(parse_permille("100"), Err(Errno::EINVAL));
    assert_eq!(parse_permille("-1"), Err(Errno::EINVAL));
    assert_eq!(parse_permille("0.1"), Err(Errno::EINVAL));
    assert_eq!(parse_permille("5%"), Ok(50));
    assert_eq!(parse_permille("5.5%"), Ok(55));
    assert_eq!(parse_permille("5.12%"), Err(Errno::EINVAL));
    assert_eq!(parse_permille("0‰"), Ok(0));
    assert_eq!(parse_permille("555‰"), Ok(555));
    assert_eq!(parse_permille("1000‰"), Ok(1000));
    assert_eq!(parse_permille("-7‰"), Err(Errno::ERANGE));
    assert_eq!(parse_permille("1007‰"), Err(Errno::ERANGE));
    assert_eq!(parse_permille("‰"), Err(Errno::EINVAL));
    assert_eq!(parse_permille("‰‰"), Err(Errno::EINVAL));
    assert_eq!(parse_permille("‰1"), Err(Errno::EINVAL));
    assert_eq!(parse_permille("1‰‰"), Err(Errno::EINVAL));
    assert_eq!(parse_permille("3.2‰"), Err(Errno::EINVAL));
    assert_eq!(parse_permille("0.1‰"), Err(Errno::EINVAL));
    assert_eq!(parse_permille("0%"), Ok(0));
    assert_eq!(parse_permille("55%"), Ok(550));
    assert_eq!(parse_permille("55.5%"), Ok(555));
    assert_eq!(parse_permille("100%"), Ok(1000));
    assert_eq!(parse_permille("-7%"), Err(Errno::ERANGE));
    assert_eq!(parse_permille("107%"), Err(Errno::ERANGE));
    assert_eq!(parse_permille("%"), Err(Errno::EINVAL));
    assert_eq!(parse_permille("%%"), Err(Errno::EINVAL));
    assert_eq!(parse_permille("%1"), Err(Errno::EINVAL));
    assert_eq!(parse_permille("1%%"), Err(Errno::EINVAL));
    assert_eq!(parse_permille("3.21%"), Err(Errno::EINVAL));
    assert_eq!(parse_permille("0.1%"), Ok(1));
}

#[test]
fn parse_permille_unbounded_vectors() {
    assert_eq!(parse_permille_unbounded("1001‰"), Ok(1001));
    assert_eq!(parse_permille_unbounded("4000‰"), Ok(4000));
    assert_eq!(parse_permille_unbounded("2147483647‰"), Ok(2147483647));
    assert_eq!(parse_permille_unbounded("2147483648‰"), Err(Errno::ERANGE));
    assert_eq!(parse_permille_unbounded("4294967295‰"), Err(Errno::ERANGE));
    assert_eq!(parse_permille_unbounded("4294967296‰"), Err(Errno::ERANGE));
    assert_eq!(parse_permille_unbounded("101%"), Ok(1010));
    assert_eq!(parse_permille_unbounded("400%"), Ok(4000));
    assert_eq!(parse_permille_unbounded("214748364.7%"), Ok(2147483647));
    assert_eq!(parse_permille_unbounded("214748364.8%"), Err(Errno::ERANGE));
    assert_eq!(parse_permille_unbounded("429496729.5%"), Err(Errno::ERANGE));
    assert_eq!(parse_permille_unbounded("429496729.6%"), Err(Errno::ERANGE));
}

#[test]
fn parse_permyriad_vectors() {
    assert_eq!(parse_permyriad(""), Err(Errno::EINVAL));
    assert_eq!(parse_permyriad("foo"), Err(Errno::EINVAL));
    assert_eq!(parse_permyriad("0"), Err(Errno::EINVAL));
    assert_eq!(parse_permyriad("50"), Err(Errno::EINVAL));
    assert_eq!(parse_permyriad("100"), Err(Errno::EINVAL));
    assert_eq!(parse_permyriad("-1"), Err(Errno::EINVAL));
    assert_eq!(parse_permyriad("0‱"), Ok(0));
    assert_eq!(parse_permyriad("555‱"), Ok(555));
    assert_eq!(parse_permyriad("1000‱"), Ok(1000));
    assert_eq!(parse_permyriad("-7‱"), Err(Errno::ERANGE));
    assert_eq!(parse_permyriad("10007‱"), Err(Errno::ERANGE));
    assert_eq!(parse_permyriad("‱"), Err(Errno::EINVAL));
    assert_eq!(parse_permyriad("‱‱"), Err(Errno::EINVAL));
    assert_eq!(parse_permyriad("‱1"), Err(Errno::EINVAL));
    assert_eq!(parse_permyriad("1‱‱"), Err(Errno::EINVAL));
    assert_eq!(parse_permyriad("3.2‱"), Err(Errno::EINVAL));
    assert_eq!(parse_permyriad("0‰"), Ok(0));
    assert_eq!(parse_permyriad("555.5‰"), Ok(5555));
    assert_eq!(parse_permyriad("1000.0‰"), Ok(10000));
    assert_eq!(parse_permyriad("-7‰"), Err(Errno::ERANGE));
    assert_eq!(parse_permyriad("1007‰"), Err(Errno::ERANGE));
    assert_eq!(parse_permyriad("‰"), Err(Errno::EINVAL));
    assert_eq!(parse_permyriad("‰‰"), Err(Errno::EINVAL));
    assert_eq!(parse_permyriad("‰1"), Err(Errno::EINVAL));
    assert_eq!(parse_permyriad("1‰‰"), Err(Errno::EINVAL));
    assert_eq!(parse_permyriad("3.22‰"), Err(Errno::EINVAL));
    assert_eq!(parse_permyriad("0%"), Ok(0));
    assert_eq!(parse_permyriad("55%"), Ok(5500));
    assert_eq!(parse_permyriad("55.5%"), Ok(5550));
    assert_eq!(parse_permyriad("55.50%"), Ok(5550));
    assert_eq!(parse_permyriad("55.53%"), Ok(5553));
    assert_eq!(parse_permyriad("100%"), Ok(10000));
    assert_eq!(parse_permyriad("-7%"), Err(Errno::ERANGE));
    assert_eq!(parse_permyriad("107%"), Err(Errno::ERANGE));
    assert_eq!(parse_permyriad("%"), Err(Errno::EINVAL));
    assert_eq!(parse_permyriad("%%"), Err(Errno::EINVAL));
    assert_eq!(parse_permyriad("%1"), Err(Errno::EINVAL));
    assert_eq!(parse_permyriad("1%%"), Err(Errno::EINVAL));
    assert_eq!(parse_permyriad("3.212%"), Err(Errno::EINVAL));
}

#[test]
fn parse_permyriad_unbounded_vectors() {
    assert_eq!(parse_permyriad_unbounded("1001‱"), Ok(1001));
    assert_eq!(parse_permyriad_unbounded("4000‱"), Ok(4000));
    assert_eq!(parse_permyriad_unbounded("2147483647‱"), Ok(2147483647));
    assert_eq!(parse_permyriad_unbounded("2147483648‱"), Err(Errno::ERANGE));
    assert_eq!(parse_permyriad_unbounded("4294967295‱"), Err(Errno::ERANGE));
    assert_eq!(parse_permyriad_unbounded("4294967296‱"), Err(Errno::ERANGE));
    assert_eq!(parse_permyriad_unbounded("101‰"), Ok(1010));
    assert_eq!(parse_permyriad_unbounded("400‰"), Ok(4000));
    assert_eq!(parse_permyriad_unbounded("214748364.7‰"), Ok(2147483647));
    assert_eq!(
        parse_permyriad_unbounded("214748364.8‰"),
        Err(Errno::ERANGE)
    );
    assert_eq!(
        parse_permyriad_unbounded("429496729.5‰"),
        Err(Errno::ERANGE)
    );
    assert_eq!(
        parse_permyriad_unbounded("429496729.6‰"),
        Err(Errno::ERANGE)
    );
    assert_eq!(parse_permyriad_unbounded("99%"), Ok(9900));
    assert_eq!(parse_permyriad_unbounded("40%"), Ok(4000));
    assert_eq!(parse_permyriad_unbounded("21474836.47%"), Ok(2147483647));
    assert_eq!(
        parse_permyriad_unbounded("21474836.48%"),
        Err(Errno::ERANGE)
    );
    assert_eq!(
        parse_permyriad_unbounded("42949672.95%"),
        Err(Errno::ERANGE)
    );
    assert_eq!(
        parse_permyriad_unbounded("42949672.96%"),
        Err(Errno::ERANGE)
    );
}

#[test]
fn scale_vectors() {
    assert_eq!(uint32_scale_from_percent(0), 0);
    assert_eq!(uint32_scale_from_percent(50), u32::MAX / 2 + 1);
    assert_eq!(uint32_scale_from_percent(100), u32::MAX);
    assert_eq!(uint32_scale_from_permille(0), 0);
    assert_eq!(uint32_scale_from_permille(500), u32::MAX / 2 + 1);
    assert_eq!(uint32_scale_from_permille(1000), u32::MAX);
    assert_eq!(uint32_scale_from_permyriad(0), 0);
    assert_eq!(uint32_scale_from_permyriad(5000), u32::MAX / 2 + 1);
    assert_eq!(uint32_scale_from_permyriad(10000), u32::MAX);
    for percent in 0..=100 {
        assert_eq!(
            uint32_scale_to_percent(uint32_scale_from_percent(percent)),
            percent
        );
    }
    for permille in 0..=1000 {
        assert_eq!(
            uint32_scale_to_permille(uint32_scale_from_permille(permille)),
            permille
        );
    }
    for permyriad in 0..=10000 {
        assert_eq!(
            uint32_scale_to_permyriad(uint32_scale_from_permyriad(permyriad)),
            permyriad
        );
    }
}
