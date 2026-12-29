use super::*;

#[test]
fn dates_of_http() {
    for s in [
        "Sun, 06 Nov 1994 08:49:37 GMT",
        "Sunday, 06-Nov-94 08:49:37 GMT",
        "Sun Nov  6 08:49:37 1994",
        "06 Nov 1994 08:49:37",
        "1994 Nov 6 08:49:37",
        "GMT 08:49:37 06-Nov-94 Sunday",
        "Sun, 06 Nov 1994 09:49:37 CET",
        "Sun, 06 Nov 1994 03:49:37 -0500",
        "19941106 08:49:37",
    ] {
        assert_eq!(parse(s), Some(784_111_777), "{s}");
    }
    assert_eq!(parse("1994.Nov.6"), Some(784_080_000));
    assert_eq!(parse("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
    assert_eq!(parse("Wed, 31 Dec 1969 23:59:59 GMT"), Some(0));
    for s in [
        "",
        "0",
        "waldo",
        "Nov 1994",
        "32 Nov 1994 25:00",
        "6 Nov 1500",
        "6 Nov 1994 x",
    ] {
        assert_eq!(parse(s), None, "{s}");
    }
}
