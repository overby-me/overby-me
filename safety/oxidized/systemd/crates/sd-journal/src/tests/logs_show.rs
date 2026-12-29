use super::*;

const PLAIN: OutputFlags = OutputFlags::empty();

fn multiline(prefix: usize, n_columns: usize, flags: OutputFlags, message: &str) -> (String, bool) {
    let mut out = Vec::new();
    let ellipsized = print_multiline(
        &mut out,
        prefix,
        n_columns,
        flags,
        LOG_INFO,
        false,
        message.as_bytes(),
        Some([0, 0]),
    );
    (String::from_utf8(out).unwrap(), ellipsized)
}

#[test]
fn further_lines_are_indented() {
    assert_eq!(
        multiline(3, 80, PLAIN, "a\nb"),
        ("a\n   b\n".to_owned(), false)
    );
    assert_eq!(multiline(3, 80, PLAIN, ""), ("\n".to_owned(), false));
}

#[test]
fn the_third_line_says_that_there_is_more() {
    assert_eq!(
        multiline(1, 80, PLAIN, "a\nb\nc\nd\ne"),
        ("a\n b\n c...\n".to_owned(), true)
    );
    let (all, ellipsized) = multiline(1, 80, OutputFlags::FULL_WIDTH, "a\nb\nc\nd\ne");
    assert_eq!((all.as_str(), ellipsized), ("a\n b\n c\n d\n e\n", false));
}

#[test]
fn without_room_there_are_only_dots() {
    assert_eq!(
        multiline(10, 12, PLAIN, "hello world"),
        ("...\n".to_owned(), true)
    );
}

#[test]
fn printf_stops_at_nul() {
    assert_eq!(
        multiline(0, 80, OutputFlags::SHOW_ALL, "ab\0c\nd"),
        ("ab\nd\n".to_owned(), false)
    );
}

/// The values of fields are a part of it.
#[test]
fn catalog_texts_are_bytes() {
    let mut out = Vec::new();
    print_catalog_text(&mut out, b"\n Subject: \xff\n\nText \n\n");
    let shade = if is_locale_utf8() {
        "\u{2591}\u{2591}"
    } else {
        "--"
    }
    .as_bytes();
    assert_eq!(
        out,
        [shade, b" Subject: \xff\n", shade, b" \n", shade, b" Text\n"].concat()
    );
}

fn realtime(mode: OutputMode, usec: Usec) -> Result<String> {
    let mut out = Vec::new();
    let n = output_timestamp_realtime(&mut out, mode, OutputFlags::UTC, usec)?;
    assert_eq!(n, out.len());
    Ok(String::from_utf8(out).unwrap())
}

#[test]
fn realtime_timestamps() {
    const T: Usec = 1_700_000_000_123_456;
    for (mode, expected) in [
        (OutputMode::Short, "Nov 14 22:13:20"),
        (OutputMode::ShortPrecise, "Nov 14 22:13:20.123456"),
        (OutputMode::ShortIso, "2023-11-14T22:13:20+00:00"),
        (
            OutputMode::ShortIsoPrecise,
            "2023-11-14T22:13:20.123456+00:00",
        ),
        (OutputMode::ShortUnix, "1700000000.123456"),
        (OutputMode::ShortFull, "Tue 2023-11-14 22:13:20 UTC"),
        (OutputMode::WithUnit, "Tue 2023-11-14 22:13:20 UTC"),
    ] {
        assert_eq!(realtime(mode, T).as_deref(), Ok(expected));
    }
    assert_eq!(realtime(OutputMode::Short, 0), Err(Errno::EINVAL));
    assert_eq!(
        realtime(OutputMode::Short, USEC_INFINITY),
        Err(Errno::EINVAL)
    );
}

#[test]
fn monotonic_timestamps() {
    let (boot, other) = (Id128::from_bytes([1; 16]), Id128::from_bytes([2; 16]));
    let show = |mode, previous: DualTimestamp, previous_boot| {
        let ts = DualTimestamp {
            realtime: 9_000_000,
            monotonic: 5_000_001,
        };
        let mut out = Vec::new();
        let n = output_timestamp_monotonic(&mut out, mode, &ts, boot, &previous, previous_boot)
            .unwrap();
        assert_eq!(n, out.len());
        String::from_utf8(out).unwrap()
    };
    let previous = DualTimestamp {
        realtime: 8_000_000,
        monotonic: 2_000_000,
    };
    assert_eq!(
        show(OutputMode::ShortMonotonic, previous, boot),
        "[    5.000001]"
    );
    assert_eq!(
        show(OutputMode::ShortDelta, previous, boot),
        "[    5.000001 <    3.000001 >]"
    );
    assert_eq!(
        show(OutputMode::ShortDelta, previous, other),
        "[    5.000001 <    1.000000*>]"
    );
    let none = DualTimestamp::default();
    assert_eq!(
        show(OutputMode::ShortDelta, none, Id128::NULL),
        "[    5.000001                ]"
    );
}

fn escape(p: &[u8], flags: OutputFlags) -> String {
    let mut out = Vec::new();
    json_escape(&mut out, p, flags).unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn json_escape_vectors() {
    assert_eq!(escape(b"a\"b\\c\nd\te", PLAIN), r#""a\"b\\c\nd\u0009e""#);
    assert_eq!(escape(b"\x01\xff", PLAIN), "[ 1, 255 ]");
    assert_eq!(escape(b"\x01", OutputFlags::SHOW_ALL), r#""\u0001""#);
    assert_eq!(escape(b"\x01", OutputFlags::SKIP_UNPRINTABLE), "null");
    assert_eq!(escape(&[b'x'; JSON_THRESHOLD], PLAIN), "null");
}

#[test]
fn fields_that_come_twice_are_arrays() {
    let mut h = IndexMap::new();
    for data in [
        &b"A=1"[..],
        b"A=2",
        b"B=\x01",
        b"_BOOT_ID=x",
        b"a=b",
        b"nothing",
    ] {
        update_json_data_split(&mut h, PLAIN, None, data);
    }
    assert_eq!(h.len(), 2);
    assert_eq!(h["A"], [Value::from("1"), Value::from("2")]);
    assert_eq!(h["B"], [byte_array(&[1])]);
}
