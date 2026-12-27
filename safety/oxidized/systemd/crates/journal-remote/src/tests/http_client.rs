use super::*;

#[test]
fn urls() {
    let url = |s: &str| Url::parse(s).unwrap();
    let u = url("https://localhost:19532/upload");
    assert_eq!(
        (u.tls, u.host.as_str(), u.port, u.target.as_str()),
        (true, "localhost", 19532, "/upload")
    );
    assert_eq!(u.host_header(), "localhost:19532");
    let u = url("http://us%65r:p%40ss@[::1]/a b?c#d");
    assert_eq!(
        (u.host.as_str(), u.port, u.target.as_str()),
        ("::1", 80, "/a%20b?c")
    );
    assert_eq!(
        (u.host_header().as_str(), u.credentials.as_deref()),
        ("[::1]", Some("user:p@ss"))
    );
    assert_eq!(url("http://a:").port, 80);

    for (s, message) in [
        (
            concat!("http", "://a:99999/"),
            "Port number was not a decimal number between 0 and 65535",
        ),
        (
            concat!("http", "://a:x/"), // in two parts for the link checker
            "Port number was not a decimal number between 0 and 65535",
        ),
        ("http://:80/", "No host present"),
        ("http://a b/", "Bad hostname"),
        ("http://[::x]/", "Bad IPv6 address"),
        ("ftp://a/", "Unsupported URL scheme"),
        ("http://a\n/", "Malformed input to a URL function"),
    ] {
        assert_eq!(
            Url::parse(s).unwrap_err(),
            format!("URL rejected: {message}")
        );
    }
}
