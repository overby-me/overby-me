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

/// What a server sends, in pieces of `size` bytes
fn receive(data: &[u8], size: usize) -> Result<Option<Response>, String> {
    let mut input = Vec::new();
    let mut answer: Option<(Response, Answer)> = None;
    for piece in data.chunks(size) {
        input.extend_from_slice(piece);
        if answer.is_none()
            && let Some(r) = parse_head(&mut input)?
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
