use super::*;

#[test]
fn relative_urls() {
    let base = Url::parse("http://u:p@a:81/b/c/d;p?q").unwrap();
    let join = |l: &str| base.join(l).map(|u| u.without_credentials());
    // Those of RFC 3986, 5.4
    for (location, expected) in [
        ("g", "http://a:81/b/c/g"),
        ("./g", "http://a:81/b/c/g"),
        ("g/", "http://a:81/b/c/g/"),
        ("/g", "http://a:81/g"),
        ("//g", "http://g/"),
        ("?y", "http://a:81/b/c/d;p?y"),
        ("g?y", "http://a:81/b/c/g?y"),
        ("#s", "http://a:81/b/c/d;p?q"),
        ("g#s", "http://a:81/b/c/g"),
        (";x", "http://a:81/b/c/;x"),
        (".", "http://a:81/b/c/"),
        ("..", "http://a:81/b/"),
        ("../..", "http://a:81/"),
        ("../../../g", "http://a:81/g"),
        ("g/./h", "http://a:81/b/c/g/h"),
        ("g/../h", "http://a:81/b/c/h"),
        ("HTTPS://b:443/%2E%2e/x y?a b", "https://b/x%20y?a+b"),
    ] {
        assert_eq!(join(location).as_deref(), Ok(expected), "{location}");
    }
    assert!(join("g:h").is_err());
    assert_eq!(join("http:///x").as_deref(), Ok("http://x/"));
    let base = Url::parse("http://a/b?").unwrap();
    assert_eq!(base.join("#c").unwrap().target, "/b?");
    assert_eq!(base.join("g").unwrap().credentials, None);
}

#[test]
fn servers_are_the_same() {
    let same = |a: &str, b: &str| same_origin(&Url::parse(a).unwrap(), &Url::parse(b).unwrap());
    assert!(same("http://A/x", "http://a:80/y"));
    assert!(!same("http://a/", "https://a/"));
    assert!(!same("http://a/", "http://a:81/"));
    assert!(!same("http://a/", "http://a.b/"));
}

#[test]
fn dates() {
    assert_eq!(http_date(784_111_777), "Sun, 06 Nov 1994 08:49:37 GMT");
    assert_eq!(http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
}

#[test]
fn slow_transfers_end() {
    let options = Options {
        low_speed_limit: 30,
        low_speed_time: 60,
        ..Options::default()
    };
    let mut check = SpeedCheck::new();
    let start = check.start;
    let mut after = |seconds: u64, received| {
        check.is_too_slow(start + seconds * USEC_PER_SEC, received, &options)
    };
    for s in 1..=60 {
        assert!(!after(s, 0));
    }
    // Something came, which counts for five seconds.
    for s in 61..=66 {
        assert!(!after(s, 1000), "{s}");
    }
    let gives_up = (67..200).find(|s| after(*s, 1000));
    assert_eq!(gives_up, Some(126));
    assert!(!SpeedCheck::new().is_too_slow(u64::MAX / 2, 0, &Options::default()));
}

#[test]
fn files() {
    for (url, path) in [
        ("///a%20b?c#d", Some("/a b")),
        ("//localhost/a", Some("/a")),
        ("/a", Some("/a")),
        ("//example.com/a", None),
        ("a", None),
        ("///a%00", None),
    ] {
        assert_eq!(
            file_path(url).ok().as_deref(),
            path.map(str::as_bytes),
            "{url}"
        );
    }
}
