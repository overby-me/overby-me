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
        ("http://:80/", "No host part in the URL"),
        ("http://a b/", "Bad hostname"),
        ("http://a%20b/", "Bad hostname"),
        ("http://+1/", "Bad hostname"),
        ("http://a../", "Bad hostname"),
        ("http://a%00/", "Bad hostname"),
        ("http://%ff/", "Bad hostname"),
        ("http://[::x]/", "Bad IPv6 address"),
        ("http://[::1%]/", "Bad IPv6 address"),
        ("http:a", "Unsupported URL scheme"),
        (
            "http:////a",
            "Unsupported number of slashes following scheme",
        ),
        ("ftp://a/", "Unsupported URL scheme"),
        ("http://a\n/", "Malformed input to a URL function"),
    ] {
        assert_eq!(
            Url::parse(s).unwrap_err(),
            format!("URL rejected: {message}")
        );
    }
}

/// The other spellings are found with the tests of curl.
#[test]
fn hosts() {
    for (s, host) in [
        ("http:/a", "a"),
        ("http:///a", "a"),
        ("http://%61%2e", "a."),
        ("http://@a", "a"),
        ("http://16843009", "1.1.1.1"),
        ("http://0x7f.1", "127.0.0.1"),
        ("http://0177.0.0.1.", "127.0.0.1"),
        ("http://1.2.3.256", "1.2.3.256"),
        ("http://4294967296", "4294967296"),
        ("http://[FE80:0::1%25eth0]", "fe80::1%eth0"),
        ("http://[::1.2.3.4]", "::1.2.3.4"),
        ("http://[::1]:", "::1"),
        ("http://b\u{fc}cher.example", "xn--bcher-kva.example"),
        ("http://b%C3%BCcher.example", "xn--bcher-kva.example"),
    ] {
        let url = Url::parse(s);
        assert_eq!(url.as_ref().map(|u| u.host.as_str()), Ok(host), "{s}");
        assert_eq!(url.unwrap().credentials, None);
    }
}

/// What a server sends, in pieces of `size` bytes
fn receive(data: &[u8], size: usize) -> Result<Option<Response>, String> {
    let (mut input, mut headers) = (Vec::new(), HeaderSize::default());
    let mut answer: Option<(Response, Answer)> = None;
    for piece in data.chunks(size) {
        input.extend_from_slice(piece);
        if answer.is_none()
            && let Some(r) = parse_head(&mut input, &mut headers)?
            && r.status >= 200
        {
            let a = Answer::new(&r)?;
            answer = Some((r, a));
        }
        if let Some((r, a)) = &mut answer
            && a.parse(r, &mut None, &mut input)?
        {
            break;
        }
        assert!(input.len() <= RESPONSE_HEAD_MAX + size);
    }
    Ok(answer.map(|(r, _)| r))
}

#[test]
fn answers_in_pieces() {
    let chunked =
        b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
        3;x=y\r\nabc\r\nA\r\n0123456789\r\n0\r\nTrailer: x\r\n\r\nrest";
    for size in 1..chunked.len() {
        let r = receive(chunked, size).unwrap().unwrap();
        assert_eq!((r.status, r.body.as_slice()), (200, &b"abc0123456789"[..]));
    }
}

#[test]
fn lines_without_an_end_do_not_fill_the_memory() {
    let head = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
    for start in ["", "1;x=", "0\r\nTrailer: "] {
        let data = format!("{head}{start}{}", "0".repeat(1 << 20));
        assert!(receive(data.as_bytes(), 16384).is_err(), "{start:?}");
    }
    let data = format!("HTTP/1.1 200 OK\r\nA: {}", "0".repeat(1 << 20));
    assert!(receive(data.as_bytes(), 16384).is_err());
}

/// The first byte says in how large pieces it comes.
#[test]
#[ignore = "takes long"]
fn fuzz_http_answer() {
    fuzz_harness::Target::without_corpus("fuzz-http-answer")
        .seeds([
            &b"\x08HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3;x=y\r\nabc\r\n0\r\nTrailer: x\r\n\r\n"[..],
            b"\xffHTTP/1.1 202 Accepted\nContent-Length: 4\nConnection: close, x\n\nOK.\nmore",
            b"\x40HTTP/1.0 413 Too large\r\n\r\nUntil the end",
        ])
        .run(|data| {
            if let Some((size, data)) = data.split_first() {
                let _ = receive(data, usize::from(*size) + 1);
            }
        });
}

/// Otherwise a server could make us keep everything it sends.
#[test]
fn lines_between_chunks_are_not_endless() {
    let mut response = Response::default();
    response
        .headers
        .push(("Transfer-Encoding".into(), "chunked".into()));
    let mut answer = Answer::new(&response).unwrap();
    let mut input = b"5\r\nhello\r\n1;".to_vec();
    assert_eq!(
        answer.parse(&mut response, &mut None, &mut input),
        Ok(false)
    );
    assert_eq!(response.body, b"hello");
    input.resize(input.len() + RESPONSE_HEAD_MAX, b'x');
    assert!(answer.parse(&mut response, &mut None, &mut input).is_err());
}

/// Those before the answer proper count as well, and so do trailers. The messages are those of curl 8.23.
#[test]
fn headers_are_not_endless() {
    let mut size = HeaderSize::default();
    let early = b"HTTP/1.1 103 Early\r\na: b\r\n\r\n";
    for _ in 0..RESPONSE_HEADERS_MAX {
        let r = parse_head(&mut early.to_vec(), &mut size).unwrap();
        assert_eq!(r.unwrap().status, 103);
    }
    let r = parse_head(&mut early.to_vec(), &mut size);
    assert_eq!(r.unwrap_err(), "Too many response headers, 5000 is max");

    let line = |n: usize| [b"a: ", &vec![b'x'; n - 5][..], b"\r\n"].concat();
    let long = [
        &b"HTTP/1.1 200 OK\r\n"[..],
        &line(RESPONSE_LINE_MAX).repeat(3),
    ]
    .concat();
    let too_large = "Too large response headers: 307214 > 307200";
    let r = parse_head(&mut long.clone(), &mut HeaderSize::default());
    assert_eq!(r.unwrap_err(), too_large);
    let mut long = [b"HTTP/1.1 200 OK\r\n", &line(RESPONSE_LINE_MAX + 1)[..]].concat();
    let too_large = "A response header is longer than 102399";
    let r = parse_head(&mut long, &mut HeaderSize::default());
    assert_eq!(r.unwrap_err(), too_large);
    // Byte by byte
    let (mut input, mut size) = (Vec::new(), HeaderSize::default());
    let mut bytes = long.iter();
    let e = loop {
        input.push(*bytes.next().unwrap());
        if let Err(e) = parse_head(&mut input, &mut size) {
            break e;
        }
    };
    assert_eq!(e, too_large);
}

fn chunks(data: &[u8]) -> Result<(bool, Vec<u8>), String> {
    let mut response = Response::default();
    let chunked = ("Transfer-Encoding".into(), "chunked".into());
    response.headers.push(chunked);
    let mut results = [data.len(), 1].map(|n| {
        let mut answer = Answer::new(&response).unwrap();
        let mut response = Response::default();
        let mut input = Vec::new();
        let mut r = Ok(false);
        for part in data.chunks(n) {
            input.extend_from_slice(part);
            r = answer.parse(&mut response, &mut None, &mut input);
            if r != Ok(false) {
                break;
            }
        }
        r.map(|complete| (complete, response.body))
    });
    // It makes no difference how it arrives.
    assert_eq!(results[0], results[1]);
    std::mem::replace(&mut results[0], Ok((false, Vec::new())))
}

#[test]
fn bodies_in_chunks() {
    let good = |data: &str, body: &str| {
        let expected = Ok((true, body.as_bytes().to_vec()));
        assert_eq!(chunks(data.as_bytes()), expected, "{data:?}");
    };
    good("0\r\n\r\n", "");
    good("5\r\nhello\r\n0\r\n\r\n", "hello");
    good("5;a=b\nhello\n00000000000000001\r\n!\r\n0\n\n", "hello!");
    good("2 \r\n\r\n\r\n0\r\na: b\r\nc: d\r\n\r\n", "\r\n");
    let line = |n| format!("0\r\na: {}\r\n\r\n", "x".repeat(n));
    good(&line(4090), "");
    assert_eq!(chunks(b"5\r\nabc"), Ok((false, b"abc".to_vec())));

    let bad = |data: &str, message: &str| {
        assert_eq!(chunks(data.as_bytes()).unwrap_err(), message, "{data:?}");
    };
    bad(";", "chunk hex-length char not a hex digit: 0x3b");
    bad("000000000000000001", "chunk hex-length longer than 17");
    bad(
        "ffffffffffffffff\r\n",
        "invalid chunk size: 'ffffffffffffffff'",
    );
    bad("2\r\nabc", "Malformed encoding found in chunked-encoding");
    bad("0\r\na\rb", "Malformed encoding found in chunked-encoding");
    bad(&line(4091), "Out of memory in chunked-encoding");
    let endless = format!("0\r\n{}", "a: b\r\n".repeat(5001));
    bad(&endless, "Too many response headers, 5000 is max");
}
