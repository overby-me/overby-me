use super::*;

fn parse(s: &str) -> Result<Range> {
    Range::parse(Some(s))
}

#[test]
fn ranges() {
    assert_eq!(Range::parse(None), Ok(Range::default()));
    // Units we do not know are ignored, as HTTP wants it.
    assert_eq!(parse("bytes=0-5"), Ok(Range::default()));

    let entries = |cursor: Option<&str>, n_skip, n_entries| {
        Ok(Range {
            cursor: cursor.map(str::to_owned),
            n_skip,
            n_entries,
            ..Range::default()
        })
    };
    assert_eq!(parse("entries=s=1;i=2"), entries(Some("s=1;i=2"), 0, None));
    assert_eq!(
        parse("entries= s=1 x:5:10"),
        entries(Some("s=1"), 5, Some(10))
    );
    assert_eq!(parse("entries=:-20:10"), entries(None, -20, Some(10)));
    assert_eq!(parse("entries=:-1:"), entries(None, -1, None));
    assert_eq!(parse("entries=:7"), entries(None, 0, Some(7)));
    assert_eq!(parse("entries="), entries(None, 0, None));
    assert_eq!(parse("entries=:-9223372036854775808:1"), Err(Errno::ERANGE));
    assert_eq!(parse("entries=::1"), Err(Errno::EINVAL));
    assert_eq!(parse("entries=:0"), Err(Errno::EINVAL));
    assert_eq!(parse("entries=:x"), Err(Errno::EINVAL));

    let time = |since, until, n_skip, n_entries| {
        Ok(Range {
            cursor: None,
            since,
            until,
            n_skip,
            n_entries,
        })
    };
    assert_eq!(parse("realtime=5:"), time(Some(5_000_000), None, 0, None));
    assert_eq!(parse("realtime=:7"), time(None, Some(7_000_000), 0, None));
    assert_eq!(
        parse("realtime=5:7:-1:3"),
        time(Some(5_000_000), Some(7_000_000), -1, Some(3))
    );
    assert_eq!(parse("realtime=7:5"), Err(Errno::EINVAL));
    assert_eq!(parse("realtime=7"), Err(Errno::EINVAL));
}

#[test]
fn fields_and_boots_as_text() {
    let mut out = Vec::new();
    output_field(&mut out, OutputMode::Short, b"A=b=c").unwrap();
    output_field(&mut out, OutputMode::Json, b"A=b\"c").unwrap();
    assert_eq!(
        output_field(&mut out, OutputMode::Json, b"A"),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "b=c\n{ \"A\" : \"b\\\"c\" }\n"
    );

    let mut out = Vec::new();
    output_boot(
        &mut out,
        &LogId {
            id: Id128::NULL,
            first_usec: 1,
            last_usec: 2,
        },
        -3,
    )
    .unwrap();
    let expected = "\x1e{\"index\":-3,\"boot_id\":\"00000000000000000000000000000000\",\"first_entry\":1,\"last_entry\":2}\n";
    assert_eq!(String::from_utf8(out).unwrap(), expected);
}
