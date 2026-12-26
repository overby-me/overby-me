use super::*;

fn sides(fp: LoadAvg) -> (u64, u64) {
    (loadavg_int_side(fp), loadavg_decimal_side(fp))
}

#[test]
fn parse_boolean_vectors() {
    assert_eq!(parse_boolean("1"), Ok(true));
    assert_eq!(parse_boolean("y"), Ok(true));
    assert_eq!(parse_boolean("Y"), Ok(true));
    assert_eq!(parse_boolean("yes"), Ok(true));
    assert_eq!(parse_boolean("YES"), Ok(true));
    assert_eq!(parse_boolean("true"), Ok(true));
    assert_eq!(parse_boolean("TRUE"), Ok(true));
    assert_eq!(parse_boolean("on"), Ok(true));
    assert_eq!(parse_boolean("ON"), Ok(true));
    assert_eq!(parse_boolean("0"), Ok(false));
    assert_eq!(parse_boolean("n"), Ok(false));
    assert_eq!(parse_boolean("N"), Ok(false));
    assert_eq!(parse_boolean("no"), Ok(false));
    assert_eq!(parse_boolean("NO"), Ok(false));
    assert_eq!(parse_boolean("false"), Ok(false));
    assert_eq!(parse_boolean("FALSE"), Ok(false));
    assert_eq!(parse_boolean("off"), Ok(false));
    assert_eq!(parse_boolean("OFF"), Ok(false));
    assert!(parse_boolean("garbage").is_err());
    assert!(parse_boolean("").is_err());
    assert!(parse_boolean("full").is_err());
}

#[test]
fn parse_pid_wants_a_positive_number() {
    assert_eq!(parse_pid("100"), Ok(100));
    assert_eq!(parse_pid("0x7FFFFFFF"), Ok(2147483647));
    assert_eq!(parse_pid("0"), Err(Errno::ERANGE));
    assert_eq!(parse_pid("-100"), Err(Errno::ERANGE));
    assert_eq!(parse_pid("0xFFFFFFFFFFFFFFFFF"), Err(Errno::ERANGE));
    assert_eq!(parse_pid("junk"), Err(Errno::EINVAL));
    assert_eq!(parse_pid(""), Err(Errno::EINVAL));
}

#[test]
fn parse_mode_is_octal_without_sign() {
    assert!(parse_mode("-1").is_err());
    assert!(parse_mode("+1").is_err());
    assert!(parse_mode("").is_err());
    assert!(parse_mode("888").is_err());
    assert!(parse_mode("77777").is_err());
    assert_eq!(parse_mode("544"), Ok(0o544));
    assert_eq!(parse_mode("0544"), Ok(0o544));
    assert_eq!(parse_mode("00544"), Ok(0o544));
    assert_eq!(parse_mode("777"), Ok(0o777));
    assert_eq!(parse_mode("0777"), Ok(0o777));
    assert_eq!(parse_mode("00777"), Ok(0o777));
    assert_eq!(parse_mode("7777"), Ok(0o7777));
    assert_eq!(parse_mode("07777"), Ok(0o7777));
    assert_eq!(parse_mode("007777"), Ok(0o7777));
    assert_eq!(parse_mode("0"), Ok(0));
    assert_eq!(parse_mode(" 1"), Ok(1));
}

#[test]
fn parse_size_adds_terms_of_decreasing_unit_base_1024() {
    assert_eq!(parse_size("", 1024), Err(Errno::EINVAL));
    assert_eq!(parse_size("111", 1024), Ok(111));
    assert_eq!(parse_size("111.4", 1024), Ok(111));
    assert_eq!(parse_size(" 112 B", 1024), Ok(112));
    assert_eq!(parse_size(" 112.6 B", 1024), Ok(112));
    assert_eq!(parse_size("3.5 K", 1024), Ok(3 * 1024 + 512));
    assert_eq!(parse_size("3. K", 1024), Ok(3 * 1024));
    assert_eq!(parse_size("3.0 K", 1024), Ok(3 * 1024));
    assert_eq!(parse_size("3. 0 K", 1024), Err(Errno::EINVAL));
    assert_eq!(
        parse_size(" 4 M 11.5K", 1024),
        Ok(4 * 1024 * 1024 + 11 * 1024 + 512)
    );
    assert_eq!(parse_size("3B3.5G", 1024), Err(Errno::EINVAL));
    assert_eq!(
        parse_size("3.5G3B", 1024),
        Ok(3 * 1024 * 1024 * 1024 + 512 * 1024 * 1024 + 3)
    );
    assert_eq!(
        parse_size("3.5G 4B", 1024),
        Ok(3 * 1024 * 1024 * 1024 + 512 * 1024 * 1024 + 4)
    );
    assert_eq!(parse_size("3B3G4T", 1024), Err(Errno::EINVAL));
    assert_eq!(
        parse_size("4T3G3B", 1024),
        Ok((4 * 1024 + 3) * 1024 * 1024 * 1024 + 3)
    );
    assert_eq!(
        parse_size(" 4 T 3 G 3 B", 1024),
        Ok((4 * 1024 + 3) * 1024 * 1024 * 1024 + 3)
    );
    assert_eq!(
        parse_size("12P", 1024),
        Ok(12 * 1024 * 1024 * 1024 * 1024 * 1024)
    );
    assert_eq!(parse_size("12P12P", 1024), Err(Errno::EINVAL));
    assert_eq!(
        parse_size("3E 2P", 1024),
        Ok((3 * 1024 + 2) * 1024 * 1024 * 1024 * 1024 * 1024)
    );
    assert_eq!(parse_size("12X", 1024), Err(Errno::EINVAL));
    assert_eq!(parse_size("12.5X", 1024), Err(Errno::EINVAL));
    assert_eq!(parse_size("12.5e3", 1024), Err(Errno::EINVAL));
    assert_eq!(parse_size("1024E", 1024), Err(Errno::ERANGE));
    assert_eq!(parse_size("-1", 1024), Err(Errno::ERANGE));
    assert_eq!(parse_size("-1024E", 1024), Err(Errno::ERANGE));
    assert_eq!(parse_size("-1024P", 1024), Err(Errno::ERANGE));
    assert_eq!(parse_size("-10B 20K", 1024), Err(Errno::ERANGE));
}

#[test]
fn parse_size_adds_terms_of_decreasing_unit_base_1000() {
    assert_eq!(parse_size("", 1000), Err(Errno::EINVAL));
    assert_eq!(parse_size("111", 1000), Ok(111));
    assert_eq!(parse_size("111.4", 1000), Ok(111));
    assert_eq!(parse_size(" 112 B", 1000), Ok(112));
    assert_eq!(parse_size(" 112.6 B", 1000), Ok(112));
    assert_eq!(parse_size("3.5 K", 1000), Ok(3 * 1000 + 500));
    assert_eq!(parse_size("3. K", 1000), Ok(3 * 1000));
    assert_eq!(parse_size("3.0 K", 1000), Ok(3 * 1000));
    assert_eq!(parse_size("3. 0 K", 1000), Err(Errno::EINVAL));
    assert_eq!(
        parse_size(" 4 M 11.5K", 1000),
        Ok(4 * 1000 * 1000 + 11 * 1000 + 500)
    );
    assert_eq!(parse_size("3B3.5G", 1000), Err(Errno::EINVAL));
    assert_eq!(
        parse_size("3.5G3B", 1000),
        Ok(3 * 1000 * 1000 * 1000 + 500 * 1000 * 1000 + 3)
    );
    assert_eq!(
        parse_size("3.5G 4B", 1000),
        Ok(3 * 1000 * 1000 * 1000 + 500 * 1000 * 1000 + 4)
    );
    assert_eq!(parse_size("3B3G4T", 1000), Err(Errno::EINVAL));
    assert_eq!(
        parse_size("4T3G3B", 1000),
        Ok((4 * 1000 + 3) * 1000 * 1000 * 1000 + 3)
    );
    assert_eq!(
        parse_size(" 4 T 3 G 3 B", 1000),
        Ok((4 * 1000 + 3) * 1000 * 1000 * 1000 + 3)
    );
    assert_eq!(
        parse_size("12P", 1000),
        Ok(12 * 1000 * 1000 * 1000 * 1000 * 1000)
    );
    assert_eq!(parse_size("12P12P", 1000), Err(Errno::EINVAL));
    assert_eq!(
        parse_size("3E 2P", 1000),
        Ok((3 * 1000 + 2) * 1000 * 1000 * 1000 * 1000 * 1000)
    );
    assert_eq!(parse_size("12X", 1000), Err(Errno::EINVAL));
    assert_eq!(parse_size("12.5X", 1000), Err(Errno::EINVAL));
    assert_eq!(parse_size("12.5e3", 1000), Err(Errno::EINVAL));
    assert_eq!(parse_size("1000E", 1000), Err(Errno::ERANGE));
    assert_eq!(parse_size("-1", 1000), Err(Errno::ERANGE));
    assert_eq!(parse_size("-1000E", 1000), Err(Errno::ERANGE));
    assert_eq!(parse_size("-1000P", 1000), Err(Errno::ERANGE));
    assert_eq!(parse_size("-10B 20K", 1000), Err(Errno::ERANGE));
}

#[test]
fn parse_range_takes_one_number_or_two() {
    assert_eq!(parse_range("111"), Ok((111, 111)));
    assert_eq!(parse_range("111-123"), Ok((111, 123)));
    assert_eq!(parse_range("123-111"), Ok((123, 111)));
    assert_eq!(parse_range("123-123"), Ok((123, 123)));
    assert_eq!(parse_range("0"), Ok((0, 0)));
    assert_eq!(parse_range("0-15"), Ok((0, 15)));
    assert_eq!(parse_range("15-0"), Ok((15, 0)));
    assert_eq!(parse_range("128-65535"), Ok((128, 65535)));
    assert_eq!(parse_range("1024-4294967295"), Ok((1024, 4294967295)));
    assert_eq!(parse_range(" 111"), Ok((111, 111)));
    assert_eq!(parse_range(" 111-123"), Ok((111, 123)));
    assert_eq!(parse_range("111- 123"), Ok((111, 123)));
    assert_eq!(parse_range("\t111-\t123"), Ok((111, 123)));
    assert_eq!(parse_range(" \t 111- \t 123"), Ok((111, 123)));
    assert_eq!(parse_range("111garbage"), Err(Errno::EINVAL));
    assert_eq!(parse_range("garbage111"), Err(Errno::EINVAL));
    assert_eq!(parse_range("garbage"), Err(Errno::EINVAL));
    assert_eq!(parse_range("111-123garbage"), Err(Errno::EINVAL));
    assert_eq!(parse_range("111garbage-123"), Err(Errno::EINVAL));
    assert_eq!(parse_range(""), Err(Errno::EINVAL));
    assert_eq!(parse_range("111--123"), Err(Errno::ERANGE));
    assert_eq!(parse_range("-123"), Err(Errno::EINVAL));
    assert_eq!(parse_range("-111-123"), Err(Errno::EINVAL));
    assert_eq!(parse_range("111-123-"), Err(Errno::EINVAL));
    assert_eq!(parse_range("111.4-123"), Err(Errno::EINVAL));
    assert_eq!(parse_range("111-123.4"), Err(Errno::EINVAL));
    assert_eq!(parse_range("111,4-123"), Err(Errno::EINVAL));
    assert_eq!(parse_range("111-123,4"), Err(Errno::EINVAL));
    assert_eq!(parse_range("111-"), Err(Errno::EINVAL));
    assert_eq!(parse_range("111-123-"), Err(Errno::EINVAL));
    assert_eq!(parse_range("111--"), Err(Errno::EINVAL));
    assert_eq!(parse_range("111- "), Err(Errno::EINVAL));
    assert_eq!(parse_range("111 123"), Err(Errno::EINVAL));
    assert_eq!(parse_range("111\t123"), Err(Errno::EINVAL));
    assert_eq!(parse_range("111 \t 123"), Err(Errno::EINVAL));
    assert_eq!(parse_range("111 "), Err(Errno::EINVAL));
    assert_eq!(parse_range("111-123 "), Err(Errno::EINVAL));
    assert_eq!(parse_range("111 -123"), Err(Errno::EINVAL));
    assert_eq!(parse_range("111 -123 "), Err(Errno::EINVAL));
    assert_eq!(parse_range("111\t-123\t"), Err(Errno::EINVAL));
    assert_eq!(parse_range("111 \t -123 \t "), Err(Errno::EINVAL));
    assert_eq!(parse_range("0-18446744073709551616"), Err(Errno::ERANGE));
}

#[test]
fn safe_atou_bounded_includes_the_bounds() {
    assert_eq!(safe_atou_bounded("12345", 12, 20000), Ok(12345));
    assert_eq!(safe_atou_bounded("12", 12, 20000), Ok(12));
    assert_eq!(safe_atou_bounded("20000", 12, 20000), Ok(20000));
    assert_eq!(safe_atou_bounded("-1", 12, 20000), Err(Errno::ERANGE));
    assert_eq!(safe_atou_bounded("11", 12, 20000), Err(Errno::ERANGE));
    assert_eq!(safe_atou_bounded("20001", 12, 20000), Err(Errno::ERANGE));
}

#[test]
fn safe_atou16_vectors() {
    assert_eq!(safe_atou16("12345"), Ok(12345));
    assert_eq!(safe_atou16("  12345"), Ok(12345));
    assert_eq!(safe_atou16("+12345"), Ok(12345));
    assert_eq!(safe_atou16("  +12345"), Ok(12345));
    assert_eq!(safe_atou16("123456"), Err(Errno::ERANGE));
    assert_eq!(safe_atou16("-1"), Err(Errno::ERANGE));
    assert_eq!(safe_atou16("  -1"), Err(Errno::ERANGE));
    assert_eq!(safe_atou16("junk"), Err(Errno::EINVAL));
    assert_eq!(safe_atou16("123x"), Err(Errno::EINVAL));
    assert_eq!(safe_atou16("12.3"), Err(Errno::EINVAL));
    assert_eq!(safe_atou16(""), Err(Errno::EINVAL));
}

#[test]
fn safe_atoi16_vectors() {
    assert_eq!(safe_atoi16("-12345"), Ok(-12345));
    assert_eq!(safe_atoi16("  -12345"), Ok(-12345));
    assert_eq!(safe_atoi16("+12345"), Ok(12345));
    assert_eq!(safe_atoi16("  +12345"), Ok(12345));
    assert_eq!(safe_atoi16("32767"), Ok(32767));
    assert_eq!(safe_atoi16("  32767"), Ok(32767));
    assert_eq!(safe_atoi16("0o11"), Ok(9));
    assert_eq!(safe_atoi16("0B110"), Ok(6));
    assert_eq!(safe_atoi16("36536"), Err(Errno::ERANGE));
    assert_eq!(safe_atoi16("-32769"), Err(Errno::ERANGE));
    assert_eq!(safe_atoi16("junk"), Err(Errno::EINVAL));
    assert_eq!(safe_atoi16("123x"), Err(Errno::EINVAL));
    assert_eq!(safe_atoi16("12.3"), Err(Errno::EINVAL));
    assert_eq!(safe_atoi16(""), Err(Errno::EINVAL));
}

#[test]
fn safe_atoux16_is_hexadecimal_with_and_without_prefix() {
    assert_eq!(safe_atoux16("1234"), Ok(0x1234));
    assert_eq!(safe_atoux16("abcd"), Ok(0xabcd));
    assert_eq!(safe_atoux16("  1234"), Ok(0x1234));
    assert_eq!(safe_atoux16("12345"), Err(Errno::ERANGE));
    assert_eq!(safe_atoux16("-1"), Err(Errno::ERANGE));
    assert_eq!(safe_atoux16("  -1"), Err(Errno::ERANGE));
    assert_eq!(safe_atoux16("0b1"), Ok(177));
    assert_eq!(safe_atoux16("0o70"), Err(Errno::EINVAL));
    assert_eq!(safe_atoux16("junk"), Err(Errno::EINVAL));
    assert_eq!(safe_atoux16("123x"), Err(Errno::EINVAL));
    assert_eq!(safe_atoux16("12.3"), Err(Errno::EINVAL));
    assert_eq!(safe_atoux16(""), Err(Errno::EINVAL));
}

#[test]
fn safe_atou64_vectors() {
    assert_eq!(safe_atou64("12345"), Ok(12345));
    assert_eq!(safe_atou64("  12345"), Ok(12345));
    assert_eq!(safe_atou64("0o11"), Ok(9));
    assert_eq!(safe_atou64("0b11"), Ok(3));
    assert_eq!(safe_atou64("18446744073709551617"), Err(Errno::ERANGE));
    assert_eq!(safe_atou64("-1"), Err(Errno::ERANGE));
    assert_eq!(safe_atou64("  -1"), Err(Errno::ERANGE));
    assert_eq!(safe_atou64("junk"), Err(Errno::EINVAL));
    assert_eq!(safe_atou64("123x"), Err(Errno::EINVAL));
    assert_eq!(safe_atou64("12.3"), Err(Errno::EINVAL));
    assert_eq!(safe_atou64(""), Err(Errno::EINVAL));
}

#[test]
fn safe_atoi64_vectors() {
    assert_eq!(safe_atoi64("12345"), Ok(12345));
    assert_eq!(safe_atoi64("  12345"), Ok(12345));
    assert_eq!(safe_atoi64("0x5"), Ok(5));
    assert_eq!(safe_atoi64("0o6"), Ok(6));
    assert_eq!(safe_atoi64("0B101"), Ok(5));
    assert_eq!(safe_atoi64("-12345"), Ok(-12345));
    assert_eq!(safe_atoi64("  -12345"), Ok(-12345));
    assert_eq!(safe_atoi64("32767"), Ok(32767));
    assert_eq!(safe_atoi64("  32767"), Ok(32767));
    assert_eq!(safe_atoi64("  0o20"), Ok(16));
    assert_eq!(safe_atoi64("  0b01010"), Ok(10));
    assert_eq!(safe_atoi64("9223372036854775813"), Err(Errno::ERANGE));
    assert_eq!(safe_atoi64("-9223372036854775813"), Err(Errno::ERANGE));
    assert_eq!(safe_atoi64("junk"), Err(Errno::EINVAL));
    assert_eq!(safe_atoi64("123x"), Err(Errno::EINVAL));
    assert_eq!(safe_atoi64("12.3"), Err(Errno::EINVAL));
    assert_eq!(safe_atoi64(""), Err(Errno::EINVAL));
}

#[test]
fn safe_atoux64_is_hexadecimal_with_and_without_prefix() {
    assert_eq!(safe_atoux64("12345"), Ok(0x12345));
    assert_eq!(safe_atoux64("  12345"), Ok(0x12345));
    assert_eq!(safe_atoux64("0x12345"), Ok(0x12345));
    assert_eq!(safe_atoux64("0b11011"), Ok(11603985));
    assert_eq!(safe_atoux64("+12345"), Ok(0x12345));
    assert_eq!(safe_atoux64("  +12345"), Ok(0x12345));
    assert_eq!(safe_atoux64("+0x12345"), Ok(0x12345));
    assert_eq!(safe_atoux64("+0b11011"), Ok(11603985));
    assert_eq!(safe_atoux64("0o11011"), Err(Errno::EINVAL));
    assert_eq!(safe_atoux64("18446744073709551617"), Err(Errno::ERANGE));
    assert_eq!(safe_atoux64("-1"), Err(Errno::ERANGE));
    assert_eq!(safe_atoux64("  -1"), Err(Errno::ERANGE));
    assert_eq!(safe_atoux64("junk"), Err(Errno::EINVAL));
    assert_eq!(safe_atoux64("123x"), Err(Errno::EINVAL));
    assert_eq!(safe_atoux64("12.3"), Err(Errno::EINVAL));
    assert_eq!(safe_atoux64(""), Err(Errno::EINVAL));
}

/// Only the prefixes upstream strips itself or C17's strtoull() knows.
#[test]
fn binary_prefix_counts_once_and_without_sign() {
    assert_eq!(safe_atou_full("0b1", 0), Ok(1));
    assert_eq!(safe_atou_full("0b1", 2), Err(Errno::EINVAL));
    assert_eq!(safe_atou_full("0b0b1", 0), Err(Errno::EINVAL));
    assert_eq!(safe_atoi("0b1"), Ok(1));
    assert_eq!(safe_atoi("-0b1"), Err(Errno::EINVAL));
    assert_eq!(safe_atoi("-0x1"), Ok(-1));
    assert_eq!(safe_atoi("-011"), Ok(-9));
}

#[test]
fn flags_refuse_signs_zeroes_and_whitespace() {
    let one = |s, flags| safe_atou64_full(s, 10 | flags);
    assert_eq!(one("+1", SAFE_ATO_REFUSE_PLUS_MINUS), Err(Errno::EINVAL));
    assert_eq!(one("01", SAFE_ATO_REFUSE_LEADING_ZERO), Err(Errno::EINVAL));
    assert_eq!(one("0", SAFE_ATO_REFUSE_LEADING_ZERO), Ok(0));
    assert_eq!(
        one(" 1", SAFE_ATO_REFUSE_LEADING_WHITESPACE),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        one("", SAFE_ATO_REFUSE_LEADING_WHITESPACE),
        Err(Errno::EINVAL)
    );
}

#[test]
fn safe_atod_vectors() {
    assert_eq!(safe_atod("junk"), Err(Errno::EINVAL));
    assert!((safe_atod("0.2244").unwrap() - 0.2244).abs() < 0.000001);
    assert_eq!(safe_atod("0,5"), Err(Errno::EINVAL));
    assert_eq!(safe_atod(""), Err(Errno::EINVAL));
}

#[test]
fn parse_nice_checks_the_limits() {
    assert_eq!(parse_nice("0"), Ok(0));
    assert_eq!(parse_nice("+0"), Ok(0));
    assert_eq!(parse_nice("-1"), Ok(-1));
    assert_eq!(parse_nice("-2"), Ok(-2));
    assert_eq!(parse_nice("1"), Ok(1));
    assert_eq!(parse_nice("2"), Ok(2));
    assert_eq!(parse_nice("+1"), Ok(1));
    assert_eq!(parse_nice("+2"), Ok(2));
    assert_eq!(parse_nice("-20"), Ok(-20));
    assert_eq!(parse_nice("19"), Ok(19));
    assert_eq!(parse_nice("+19"), Ok(19));
    assert_eq!(parse_nice(""), Err(Errno::EINVAL));
    assert_eq!(parse_nice("-"), Err(Errno::EINVAL));
    assert_eq!(parse_nice("+"), Err(Errno::EINVAL));
    assert_eq!(parse_nice("xx"), Err(Errno::EINVAL));
    assert_eq!(parse_nice("-50"), Err(Errno::ERANGE));
    assert_eq!(parse_nice("50"), Err(Errno::ERANGE));
    assert_eq!(parse_nice("+50"), Err(Errno::ERANGE));
    assert_eq!(parse_nice("-21"), Err(Errno::ERANGE));
    assert_eq!(parse_nice("20"), Err(Errno::ERANGE));
    assert_eq!(parse_nice("+20"), Err(Errno::ERANGE));
}

#[test]
fn parse_errno_takes_names_and_numbers() {
    assert_eq!(parse_errno("EILSEQ"), Ok(libc::EILSEQ));
    assert_eq!(parse_errno("EINVAL"), Ok(libc::EINVAL));
    assert_eq!(parse_errno("0"), Ok(0));
    assert_eq!(parse_errno("1"), Ok(1));
    assert_eq!(parse_errno("4095"), Ok(4095));
    assert_eq!(parse_errno("-1"), Err(Errno::ERANGE));
    assert_eq!(parse_errno("-3"), Err(Errno::ERANGE));
    assert_eq!(parse_errno("4096"), Err(Errno::ERANGE));
    assert_eq!(parse_errno(""), Err(Errno::EINVAL));
    assert_eq!(parse_errno("12.3"), Err(Errno::EINVAL));
    assert_eq!(parse_errno("123junk"), Err(Errno::EINVAL));
    assert_eq!(parse_errno("junk123"), Err(Errno::EINVAL));
    assert_eq!(parse_errno("255EILSEQ"), Err(Errno::EINVAL));
    assert_eq!(parse_errno("EINVAL12"), Err(Errno::EINVAL));
    assert_eq!(parse_errno("-EINVAL"), Err(Errno::EINVAL));
    assert_eq!(parse_errno("EINVALaaa"), Err(Errno::EINVAL));
}

#[test]
fn parse_fd_refuses_negative_numbers() {
    assert_eq!(parse_fd("0"), Ok(0));
    assert_eq!(parse_fd("1"), Ok(1));
    assert_eq!(parse_fd("-1"), Err(Errno::EBADF));
    assert_eq!(parse_fd("-3"), Err(Errno::EBADF));
    assert_eq!(parse_fd(""), Err(Errno::EINVAL));
    assert_eq!(parse_fd("12.3"), Err(Errno::EINVAL));
    assert_eq!(parse_fd("123junk"), Err(Errno::EINVAL));
    assert_eq!(parse_fd("junk123"), Err(Errno::EINVAL));
}

#[test]
fn parse_mtu_has_a_minimum_per_family() {
    assert_eq!(parse_mtu(libc::AF_UNSPEC, "1500"), Ok(1500));
    assert_eq!(parse_mtu(libc::AF_UNSPEC, "1400"), Ok(1400));
    assert_eq!(parse_mtu(libc::AF_UNSPEC, "65535"), Ok(65535));
    assert_eq!(parse_mtu(libc::AF_UNSPEC, "65536"), Ok(65536));
    assert_eq!(parse_mtu(libc::AF_UNSPEC, "4294967295"), Ok(4294967295));
    assert_eq!(parse_mtu(libc::AF_UNSPEC, "500"), Ok(500));
    assert_eq!(parse_mtu(libc::AF_UNSPEC, "1280"), Ok(1280));
    assert_eq!(parse_mtu(libc::AF_UNSPEC, "4294967296"), Err(Errno::ERANGE));
    assert_eq!(parse_mtu(libc::AF_UNSPEC, "68"), Ok(68));
    assert_eq!(parse_mtu(libc::AF_UNSPEC, "67"), Ok(67));
    assert_eq!(parse_mtu(libc::AF_UNSPEC, "0"), Ok(0));
    assert_eq!(parse_mtu(libc::AF_UNSPEC, ""), Err(Errno::EINVAL));
    assert_eq!(parse_mtu(libc::AF_INET, "1500"), Ok(1500));
    assert_eq!(parse_mtu(libc::AF_INET, "1400"), Ok(1400));
    assert_eq!(parse_mtu(libc::AF_INET, "65535"), Ok(65535));
    assert_eq!(parse_mtu(libc::AF_INET, "65536"), Ok(65536));
    assert_eq!(parse_mtu(libc::AF_INET, "4294967295"), Ok(4294967295));
    assert_eq!(parse_mtu(libc::AF_INET, "500"), Ok(500));
    assert_eq!(parse_mtu(libc::AF_INET, "1280"), Ok(1280));
    assert_eq!(parse_mtu(libc::AF_INET, "4294967296"), Err(Errno::ERANGE));
    assert_eq!(parse_mtu(libc::AF_INET, "68"), Ok(68));
    assert_eq!(parse_mtu(libc::AF_INET, "67"), Err(Errno::ERANGE));
    assert_eq!(parse_mtu(libc::AF_INET, "0"), Err(Errno::ERANGE));
    assert_eq!(parse_mtu(libc::AF_INET, ""), Err(Errno::EINVAL));
    assert_eq!(parse_mtu(libc::AF_INET6, "1280"), Ok(1280));
    assert_eq!(parse_mtu(libc::AF_INET6, "1279"), Err(Errno::ERANGE));
    assert_eq!(parse_mtu(libc::AF_INET6, "4294967296"), Err(Errno::ERANGE));
    assert_eq!(parse_mtu(libc::AF_INET6, "68"), Err(Errno::ERANGE));
    assert_eq!(parse_mtu(libc::AF_INET6, ""), Err(Errno::EINVAL));
}

#[test]
fn parse_loadavg_fixed_point_wants_two_decimals() {
    assert_eq!(parse_loadavg_fixed_point("1.23").map(sides), Ok((1, 23)));
    assert_eq!(parse_loadavg_fixed_point("1.80").map(sides), Ok((1, 80)));
    assert_eq!(parse_loadavg_fixed_point("0.07").map(sides), Ok((0, 7)));
    assert_eq!(parse_loadavg_fixed_point("0.00").map(sides), Ok((0, 0)));
    assert_eq!(
        parse_loadavg_fixed_point("4096.57").map(sides),
        Ok((4096, 57))
    );
    assert_eq!(parse_loadavg_fixed_point("1.100"), Err(Errno::ERANGE));
    assert_eq!(parse_loadavg_fixed_point("4096.4096"), Err(Errno::ERANGE));
    assert_eq!(parse_loadavg_fixed_point("-4000.5"), Err(Errno::ERANGE));
    assert_eq!(
        parse_loadavg_fixed_point("18446744073709551615.5"),
        Err(Errno::ERANGE)
    );
    let max_side = u64::MAX >> LOADAVG_PRECISION_BITS;
    let buf = format!("{}.99", max_side);
    assert_eq!(
        parse_loadavg_fixed_point(&buf).map(sides),
        Ok((max_side, 99))
    );
    let buf = format!("{}.00", max_side + 1);
    assert_eq!(parse_loadavg_fixed_point(&buf), Err(Errno::ERANGE));
    let buf = format!("1.{}", max_side + 1);
    assert_eq!(parse_loadavg_fixed_point(&buf), Err(Errno::ERANGE));
    assert_eq!(parse_loadavg_fixed_point("foobar"), Err(Errno::EINVAL));
    assert_eq!(parse_loadavg_fixed_point("3333"), Err(Errno::EINVAL));
    assert_eq!(parse_loadavg_fixed_point("1.2.3"), Err(Errno::EINVAL));
    assert_eq!(parse_loadavg_fixed_point("."), Err(Errno::EINVAL));
    assert_eq!(parse_loadavg_fixed_point(""), Err(Errno::EINVAL));
}

#[test]
fn nft_identifiers_start_with_a_letter() {
    assert!(nft_identifier_valid("a"));
    assert!(nft_identifier_valid("abc"));
    assert!(nft_identifier_valid("a012/_\\."));
    assert!(!nft_identifier_valid(""));
    assert!(!nft_identifier_valid("1234"));
    assert!(!nft_identifier_valid("1xyz"));
    assert!(!nft_identifier_valid("abc?&*"));
    let long = "a".repeat(NFT_NAME_MAXLEN);
    assert!(nft_identifier_valid(&long[1..]));
    assert!(!nft_identifier_valid(&long));
}
