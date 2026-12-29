use super::*;

fn parse(line: &str, strict: bool) -> Result<Request, RequestError> {
    parse_request_line(line.as_bytes(), strict, 32 * 1024)
}

fn status(r: Result<Request, RequestError>) -> u16 {
    match r {
        Err(RequestError::Respond(status, _)) => status,
        Err(RequestError::Redirect(_)) => 301,
        Err(RequestError::Close(_)) => 0,
        Ok(_) => 200,
    }
}

#[test]
fn request_lines() {
    let r = parse(
        "GET /fields/_A%42?follow&a=b+c&=x&%5fY=%31&z= HTTP/1.1\r",
        false,
    )
    .unwrap();
    assert_eq!(
        (r.method.as_str(), r.url.as_str(), r.version),
        ("GET", "/fields/_AB", Version::Http11)
    );
    let argument =
        |k: &str, v: Option<&str>| (k.as_bytes().to_vec(), v.map(|v| v.as_bytes().to_vec()));
    let expected = [
        argument("follow", None),
        argument("a", Some("b c")),
        argument("", Some("x")),
        argument("_Y", Some("1")),
        argument("z", Some("")),
    ];
    assert_eq!(r.arguments, expected);

    assert_eq!(
        parse("GET / HTTP/1.0\r", true).unwrap().version,
        Version::Http10
    );
    assert_eq!(parse("GET  HTTP/1.1\r", true).unwrap().url, "");
    // A line without CR is for the lenient only, as are tabs.
    assert_eq!(status(parse("GET / HTTP/1.1", false)), 200);
    assert_eq!(status(parse("GET / HTTP/1.1", true)), 400);
    assert_eq!(status(parse("GET\t/\tHTTP/1.1\r", false)), 200);
    assert_eq!(status(parse("GET\t/\tHTTP/1.1\r", true)), 0);

    assert_eq!(
        parse("GET /a b\tc HTTP/1.1\r", false).unwrap_err(),
        RequestError::Redirect("/a%20b%09c".into())
    );
    assert_eq!(status(parse("GET /a b HTTP/1.1\r", true)), 400);

    for (line, expected) in [
        ("GET /", 400),
        ("GET / HTTP/2.0\r", 505),
        ("GET / HTTP/0.9\r", 505),
        ("GET / http/1.1\r", 400),
        ("GET /\r/ HTTP/1.1\r", 400),
        ("GET /%00 HTTP/1.1\r", 400),
        ("GET /%zz HTTP/1.1\r", 400),
        ("NOSUCH /", 0),
        ("nonsense", 0),
        (" GET / HTTP/1.1\r", 0),
        ("GET /\0 HTTP/1.1\r", 0),
    ] {
        assert_eq!(status(parse(line, false)), expected, "{line:?}");
    }
}

#[test]
fn header_lines() {
    let next = |input: &str, strict| {
        let mut input = input.as_bytes().to_vec();
        let r = next_header(&mut input, strict, false);
        (r, String::from_utf8(input).unwrap())
    };
    let header = |n: &str, v: &str| Ok(HeaderLine::Header((n.into(), v.into())));

    // Only the next line tells whether this one is complete.
    assert_eq!(next("A: b\r\n", true).0, Ok(HeaderLine::NeedMore));
    assert_eq!(
        next("A: b c \t\r\nB", true),
        (header("A", "b c"), "B".into())
    );
    assert_eq!(next("A:\nB", false), (header("A", ""), "B".into()));
    assert_eq!(
        next("A: b\r\n c\r\n\r\n", false),
        (header("A", "b   c"), "\r\n".into())
    );
    assert_eq!(next("\r\nbody", true), (Ok(HeaderLine::End), "body".into()));

    for (input, strict, message) in [
        (
            "A: b\r\n c\r\n\r\n",
            true,
            "Obsolete line folding is used in HTTP request header.",
        ),
        (
            "A: b\n\n",
            true,
            "Request HTTP header has bare LF character without preceding CR character.",
        ),
        (
            "A: b\rc\r\n\r\n",
            false,
            "Request HTTP header has bare CR character without following LF character.",
        ),
        (
            " A: b\r\n\r\n",
            false,
            "HTTP request has whitespace between the request line and the first header.",
        ),
        (
            "A : b\r\n\r\n",
            false,
            "HTTP request has whitespace before the first colon in header line.",
        ),
        (
            "A(: b\r\n\r\n",
            false,
            "HTTP request has invalid character in field name.",
        ),
        (
            ": b\r\n\r\n",
            false,
            "HTTP request header has empty header name.",
        ),
        (
            "Ab\r\n\r\n",
            false,
            "HTTP request header line has no colon character.",
        ),
        (
            "A: \0\r\n\r\n",
            false,
            "HTTP request has invalid character in header.",
        ),
    ] {
        let page = format!(
            "<html><head><title>Request broken</title></head><body>{message}</body></html>"
        );
        assert_eq!(next(input, strict).0, Err(RequestError::Respond(400, page)));
    }
}

#[test]
fn where_the_body_ends() {
    let framing = |version, headers: &[(&str, &str)], strict| {
        let mut r = parse(&format!("POST / HTTP/{version}\r"), strict).unwrap();
        for (n, v) in headers {
            r.add_header((n.as_bytes().to_vec(), v.as_bytes().to_vec()));
        }
        r.framing(strict)
            .map(|f| (f.length, f.must_close))
            .map_err(|e| status(Err(e)))
    };
    let host = ("Host", "x");
    let length = ("Content-Length", "5");
    let chunked = ("transfer-encoding", "Chunked");
    use BodyLength::{Chunked, Known};

    assert_eq!(framing("1.1", &[host], true), Ok((Known(0), false)));
    assert_eq!(framing("1.1", &[host, length], true), Ok((Known(5), false)));
    assert_eq!(framing("1.1", &[host, chunked], true), Ok((Chunked, false)));
    assert_eq!(framing("1.0", &[], true), Ok((Known(0), false)));
    assert_eq!(framing("1.1", &[], true), Err(400));
    assert_eq!(framing("1.1", &[host, host], false), Err(400));
    assert_eq!(framing("1.1", &[host, chunked, chunked], true), Err(400));
    assert_eq!(
        framing("1.1", &[host, ("Transfer-Encoding", "gzip")], true),
        Err(501)
    );
    // Smuggled requests
    assert_eq!(framing("1.1", &[host, chunked, length], true), Err(400));
    assert_eq!(
        framing("1.1", &[host, chunked, length], false),
        Ok((Chunked, true))
    );
    assert_eq!(framing("1.0", &[chunked], true), Err(400));
    assert_eq!(framing("1.0", &[chunked], false), Ok((Chunked, true)));
    assert_eq!(framing("1.1", &[host, length, length], true), Err(400));
    assert_eq!(
        framing("1.1", &[host, length, length], false),
        Ok((Known(5), false))
    );
    assert_eq!(
        framing("1.1", &[host, length, ("Content-Length", "6")], false),
        Err(400)
    );

    for (value, expected) in [
        ("", 400),
        ("-1", 400),
        ("+1", 400),
        ("1x", 400),
        ("18446744073709551615", 413),
    ] {
        assert_eq!(
            framing("1.1", &[host, ("Content-Length", value)], false),
            Err(expected),
            "{value:?}"
        );
    }
}

#[test]
#[ignore = "takes long"]
fn fuzz_http_request() {
    fuzz_harness::Target::without_corpus("fuzz-http-request")
        .seeds([
            "POST /upload HTTP/1.1\r\nHost: a\r\nContent-Type: application/vnd.fdo.journal\r\nTransfer-Encoding: chunked\r\n\r\n",
            "GET /entries?boot&follow=%31&x HTTP/1.0\r\nRange: entries=s=1;i=2:-3:4\r\nAccept: text/plain\r\n folded\r\n\r\n",
            "PUT /a b\tc HTTP/1.1\nContent-Length: 18446744073709551616\nExpect: 100-continue\nConnection: close, x\n\n",
        ])
        .run(|data| {
            let end = data.iter().position(|b| *b == b'\n').unwrap_or(data.len());
            for strict in [false, true] {
                let Ok(mut request) = parse_request_line(&data[..end], strict, 32 * 1024) else {
                    continue;
                };
                let mut input = data[(end + 1).min(data.len())..].to_vec();
                while let Ok(HeaderLine::Header(header)) = next_header(&mut input, strict, false) {
                    request.add_header(header);
                }
                let _ = request.framing(strict);
                let _ = request.expects_continue();
                let _ = request.has_token("Connection", "close");
            }
        });
}
