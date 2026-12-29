//! The messages are those of curl 8.23 with nghttp2 1.70.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;

use sd_basic::time::{USEC_PER_SEC, usec_add};

use super::*;

fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    put_frame(&mut out, kind, flags, stream, payload);
    out
}

fn headers(l: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, value) in l {
        hpack::encode(&mut out, name, value);
    }
    out
}

fn answer(status: &str) -> Vec<u8> {
    headers(&[(":status", status), ("x-a", "b")])
}

/// What a client sends.
struct Peer {
    socket: UnixStream,
    preface: bool,
    /// Of which stream
    ended: u32,
    body: Vec<u8>,
    /// Those that mean trouble, with what they say.
    complaints: Vec<(u8, u32, Vec<u8>)>,
}

impl Peer {
    fn send(&mut self, frames: &[Vec<u8>]) {
        self.socket.write_all(&frames.concat()).unwrap();
    }

    /// The next frame, unless the client has hung up.
    fn next(&mut self) -> Option<(u8, u32, usize)> {
        if !self.preface {
            let mut start = [0; PREFACE.len()];
            self.socket.read_exact(&mut start).unwrap();
            assert_eq!(start, *PREFACE);
            self.preface = true;
        }
        let mut h = [0; FRAME_HEADER];
        self.socket.read_exact(&mut h).ok()?;
        let mut payload = vec![0; u32::from_be_bytes([0, h[0], h[1], h[2]]) as usize];
        self.socket.read_exact(&mut payload).unwrap();
        let stream = u32::from_be_bytes([h[5], h[6], h[7], h[8]]);
        let n = payload.len();
        if h[4] & END_STREAM != 0 && matches!(h[3], DATA | HEADERS) {
            self.ended = stream;
        }
        match h[3] {
            DATA => self.body.extend(payload),
            RST_STREAM | GOAWAY => self.complaints.push((h[3], stream, payload)),
            _ => {}
        }
        Some((h[3], stream, n))
    }

    fn whole_request(&mut self, stream: u32) {
        while self.ended != stream {
            self.next().unwrap();
        }
    }
}

type Reply = Result<Response, String>;

/// Sends requests with these bodies one after the other to `server`, which says afterwards what it did not like.
fn run(
    bodies: &[&[u8]],
    server: impl FnOnce(&mut Peer) + Send + 'static,
) -> (Vec<Reply>, Vec<(u8, u32, Vec<u8>)>) {
    let (ours, theirs) = UnixStream::pair().unwrap();
    ours.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        let mut peer = Peer {
            socket: theirs,
            preface: false,
            ended: 0,
            body: Vec::new(),
            complaints: Vec::new(),
        };
        server(&mut peer);
        while peer.next().is_some() {}
        peer.complaints
    });
    let mut transport = Transport::new(ours.into());
    let mut session = Session::new();
    let request = [(":method".to_owned(), "POST".to_owned())];
    let start = now(libc::CLOCK_MONOTONIC);
    let deadline = usec_add(start, 20 * USEC_PER_SEC);
    let mut replies = Vec::new();
    for (i, body) in bodies.iter().enumerate() {
        let mut parts: Vec<&[u8]> = body.chunks(UPLOAD_SIZE).rev().collect();
        let mut more = |_| {
            parts
                .pop()
                .map_or(Upload::End, |p| Upload::Data(p.to_vec()))
        };
        let mut body = Body::Upload(&mut more);
        let r = session.exchange(&mut transport, &request, i > 0, &mut body, start, deadline);
        replies.push(match r {
            Ok((r, _)) => Ok(r),
            Err(Failure::Error(e)) => Err(e),
            Err(_) => Err("again".into()),
        });
        if i + 1 < bodies.len() {
            assert!(session.is_alive(&mut transport));
        }
    }
    session.close(transport);
    (replies, server.join().unwrap())
}

fn goodbye() -> (u8, u32, Vec<u8>) {
    let payload = [&[0; 8], SHUTDOWN.as_bytes()].concat();
    (GOAWAY, 0, payload)
}

/// The error for one answer to a whole request, and what the server heard of it.
fn error(frames: Vec<Vec<u8>>) -> (String, Vec<(u8, u32, Vec<u8>)>) {
    let (mut r, complaints) = run(&[b"x"], move |p| {
        p.whole_request(1);
        p.send(&frames);
    });
    (r.remove(0).unwrap_err(), complaints)
}

#[test]
fn first_words() {
    let s = Session::new();
    let mut expected = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
    expected.extend(b"\0\0\x12\x04\0\0\0\0\0\0\x03\0\0\0\x64\0\x04\0\x01\0\0\0\x02\0\0\0\0");
    expected.extend(b"\0\0\x04\x08\0\0\0\0\0\x3e\x7f\0\x01");
    assert_eq!(s.output, expected);
}

#[test]
fn two_requests() {
    let large: Vec<u8> = (0..1_000_000u32).map(|i| (i % 251) as u8).collect();
    let expected = large.clone();
    let (r, complaints) = run(&[&large, b"small"], move |p| {
        // Few bytes at first, and more only for what has come.
        p.send(&[frame(SETTINGS, 0, 0, b"\0\x04\0\0\0\x07")]);
        while p.ended != 1 {
            if let (DATA, 1, n @ 1..) = p.next().unwrap() {
                let more = |n: usize| (n as u32).to_be_bytes();
                p.send(&[
                    frame(WINDOW_UPDATE, 0, 1, &more(if n == 7 { 100_000 } else { n })),
                    frame(WINDOW_UPDATE, 0, 0, &more(n)),
                ]);
            }
        }
        assert!(p.body == expected);
        p.body.clear();
        p.send(&[
            frame(PING, 0, 0, b"12345678"),
            frame(99, 0, 0, b"whatever"),
            frame(HEADERS, END_HEADERS, 1, &headers(&[(":status", "103")])),
            frame(HEADERS, END_HEADERS, 1, &answer("202")),
            frame(DATA, PADDED, 1, b"\x02OK\0\0"),
            frame(DATA, END_STREAM, 1, b"\n"),
        ]);
        p.send(&[frame(SETTINGS, 0, 0, b"\0\x04\0\0\xff\xff")]);
        p.whole_request(3);
        assert_eq!(p.body, b"small");
        let head = answer("500");
        p.send(&[
            frame(HEADERS, 0, 3, &head[..3]),
            frame(CONTINUATION, 0, 3, &head[3..5]),
            frame(CONTINUATION, END_HEADERS, 3, &head[5..]),
            frame(DATA, 0, 3, b"no"),
            frame(
                HEADERS,
                END_HEADERS | END_STREAM,
                3,
                &headers(&[("x-t", "1")]),
            ),
        ]);
    });
    let [Ok(first), Ok(second)] = &r[..] else {
        panic!("{r:?}")
    };
    assert_eq!((first.status, &first.body[..]), (202, &b"OK\n"[..]));
    assert_eq!(first.header("X-A"), Some("b"));
    assert_eq!((second.status, &second.body[..]), (500, &b"no"[..]));
    assert_eq!(complaints, [goodbye()]);
}

#[test]
fn nobody_wants_the_rest() {
    let large = vec![0; 1_000_000];
    let (r, complaints) = run(&[&large], |p| {
        while p.next().is_some_and(|(kind, ..)| kind != DATA) {}
        p.send(&[
            frame(HEADERS, END_HEADERS, 1, &answer("413")),
            frame(DATA, END_STREAM, 1, b"too large"),
        ]);
    });
    assert_eq!(r[0].as_ref().unwrap().body, b"too large");
    let reset = (RST_STREAM, 1, STREAM_CLOSED.to_be_bytes().to_vec());
    assert_eq!(complaints, [reset, goodbye()]);
}

#[test]
fn the_server_gives_up() {
    let reset = |code: u32| vec![frame(RST_STREAM, 0, 1, &code.to_be_bytes())];
    let message = |frames| {
        let (message, complaints) = error(frames);
        assert_eq!(complaints, [goodbye()], "{message}");
        message
    };
    assert_eq!(
        message(reset(2)),
        "HTTP/2 stream 1 reset by server (error 0x2 INTERNAL_ERROR)"
    );
    assert_eq!(
        message(reset(NO_ERROR)),
        "HTTP/2 stream 1 was closed cleanly, but before getting all response header fields, treated as error"
    );
    // Whoever gave us the body does not give it twice.
    let rewind = "necessary data rewind was not possible";
    assert_eq!(message(reset(REFUSED_STREAM)), rewind);
    assert_eq!(message(reset(HTTP_1_1_REQUIRED)), rewind);
    assert_eq!(message(vec![frame(GOAWAY, 0, 0, &[0; 8])]), rewind);

    let (r, _) = run(&[b"x"], |p| {
        p.whole_request(1);
        p.socket.shutdown(std::net::Shutdown::Write).unwrap();
    });
    assert_eq!(
        r[0].as_ref().unwrap_err(),
        "Error in the HTTP2 framing layer"
    );
}

/// Something is wrong with one answer.
#[test]
fn bad_answers() {
    const ALL: u8 = END_HEADERS | END_STREAM;
    let check = |frames, expected: &str| {
        let (message, complaints) = error(frames);
        assert_eq!(message, expected);
        let reset = (RST_STREAM, 1, PROTOCOL_ERROR.to_be_bytes().to_vec());
        assert_eq!(complaints, [reset, goodbye()]);
    };
    for (l, name, value) in [
        (&[(":status", "2x2")][..], ":status", "2x2"),
        (&[(":status", "101")], ":status", "101"),
        (&[("a", "b"), (":status", "200")], ":status", "200"),
        (&[(":status", "200"), (":status", "200")], ":status", "200"),
        (&[(":status", "200"), (":x", "y")], ":x", "y"),
        (&[(":status", "200"), ("X-A", "y")], "X-A", "y"),
        (&[(":status", "200"), ("upgrade", "h3")], "upgrade", "h3"),
        (
            &[(":status", "204"), ("content-length", "5")],
            "content-length",
            "5",
        ),
        (
            &[(":status", "200"), ("content-length", "+5")],
            "content-length",
            "+5",
        ),
    ] {
        check(
            vec![frame(HEADERS, ALL, 1, &headers(l))],
            &format!(
                "Invalid HTTP header field was received: frame type: 1, stream: 1, name: [{name}], value: [{value}]"
            ),
        );
    }
    let invalid =
        |frame, error| format!("[HTTP2] [1] received invalid frame: FRAME[{frame}], error {error}");
    check(
        vec![frame(HEADERS, ALL, 1, &headers(&[("a", "b")]))],
        &invalid("HEADERS, len=5, hend=1, eos=1", MESSAGING),
    );
    let two = headers(&[(":status", "200"), ("content-length", "2")]);
    check(
        vec![
            frame(HEADERS, END_HEADERS, 1, &two),
            frame(DATA, END_STREAM, 1, b"x"),
        ],
        &invalid("DATA, len=1, eos=1, padlen=0", MESSAGING),
    );
    check(
        vec![
            frame(HEADERS, END_HEADERS, 1, &two),
            frame(DATA, 0, 1, b"xyz"),
        ],
        &invalid("DATA, len=3, eos=0, padlen=0", PROTOCOL),
    );
}

/// Something is wrong with the server.
#[test]
fn bad_frames() {
    for (f, code, debug) in [
        (frame(DATA, 0, 1, b"x"), 1, "DATA: stream not opened"),
        (frame(DATA, 0, 3, b"x"), 1, "DATA: stream in idle"),
        (frame(HEADERS, 4, 1, b"\xff\xff\xff"), 9, ""),
        (
            frame(HEADERS, 4 | PADDED, 1, b"\x09x"),
            1,
            "HEADERS: invalid padding",
        ),
        (
            frame(HEADERS, 4, 0, b""),
            1,
            "request HEADERS: stream_id == 0",
        ),
        (frame(SETTINGS, 0, 0, b"x"), 6, ""),
        (
            frame(SETTINGS, 0, 0, b"\0\x04\x80\0\0\0"),
            3,
            "SETTINGS: too large SETTINGS_INITIAL_WINDOW_SIZE",
        ),
        (
            frame(SETTINGS, 0, 0, b"\0\x05\0\0\0\x01"),
            1,
            "SETTINGS: invalid SETTINGS_MAX_FRAME_SIZE",
        ),
        (
            frame(SETTINGS, 0, 0, &[0; 33 * 6]),
            11,
            "SETTINGS: too many setting entries",
        ),
        (
            frame(CONTINUATION, 0, 1, b""),
            1,
            "CONTINUATION: unexpected",
        ),
        (
            frame(DATA, 0, 1, &[0; FRAME_MAX + 1]),
            6,
            "too large frame size",
        ),
        (
            [frame(HEADERS, 0, 1, b""), frame(PING, 0, 0, &[0; 8])].concat(),
            1,
            "unexpected non-CONTINUATION frame or stream_id is invalid",
        ),
    ] {
        let (message, complaints) = error(vec![f]);
        assert_eq!(
            message,
            format!(
                "nghttp2 shuts down connection with error {code}: {}",
                error_name(code)
            )
        );
        let payload = [&[0; 4], &code.to_be_bytes(), debug.as_bytes()].concat();
        assert_eq!(complaints, [(GOAWAY, 0, payload)]);
    }

    let invalid =
        |frame, error| format!("[HTTP2] [1] received invalid frame: FRAME[{frame}], error {error}");
    let max = 0x7fff_ffffu32.to_be_bytes();
    let (message, _) = error(vec![frame(WINDOW_UPDATE, 0, 1, &max)]);
    let expected = invalid("WINDOW_UPDATE, incr=2147483647", FLOW_CONTROL);
    assert_eq!(message, expected);
    let (message, _) = error(vec![frame(PUSH_PROMISE, 4, 1, b"\0\0\0\x02")]);
    assert_eq!(message, invalid("PUSH_PROMISE, len=4, hend=1", PROTOCOL));

    let mut many = vec![frame(HEADERS, 0, 1, &answer("202"))];
    many.extend((0..100).map(|_| frame(CONTINUATION, 0, 1, b"")));
    let (message, complaints) = error(many);
    assert_eq!(
        message,
        "nghttp2 recv error -905: Too many CONTINUATION frames following a HEADER frame"
    );
    let reset = (RST_STREAM, 1, STREAM_CLOSED.to_be_bytes().to_vec());
    assert_eq!(complaints, [reset, goodbye()]);
}

/// Neither are they endless if they come in many answers, or if a few bytes stand for many.
#[test]
fn headers_are_not_endless() {
    let reset = (RST_STREAM, 1, STREAM_CLOSED.to_be_bytes().to_vec());
    let early = frame(HEADERS, END_HEADERS, 1, &answer("103"));
    let (message, complaints) = error(vec![early.repeat(3000)]);
    assert_eq!(message, "Too many response headers, 5000 is max");
    assert_eq!(complaints, [reset.clone(), goodbye()]);

    // Once for the table of the decoder, and again by its number
    let mut block = headers(&[(":status", "200")]);
    block.extend(b"\x40\x01a\x7f\x81\x1e");
    block.extend([b'v'; 3968]);
    block.extend([0xbe; 8000]);
    let (message, complaints) = error(vec![frame(HEADERS, END_HEADERS, 1, &block)]);
    let expected = "Too large response headers: 309907 > 307200";
    assert_eq!(message, expected);
    assert_eq!(complaints, [reset, goodbye()]);
}

/// A server that asks and asks but does not read does not fill our memory.
#[test]
fn floods() {
    let (ours, theirs) = UnixStream::pair().unwrap();
    ours.set_nonblocking(true).unwrap();
    theirs
        .set_write_timeout(Some(std::time::Duration::from_millis(900)))
        .unwrap();
    let flood = std::thread::spawn(move || {
        let pings = frame(PING, 0, 0, &[0; 8]).repeat(100_000);
        while (&theirs).write_all(&pings).is_ok() {}
    });
    let mut transport = Transport::new(ours.into());
    let mut session = Session::new();
    let start = now(libc::CLOCK_MONOTONIC);
    let deadline = usec_add(start, USEC_PER_SEC / 3);
    let mut write = |_: &[u8]| true;
    let mut body = Body::Data(b"x", &mut write);
    let r = session.exchange(&mut transport, &[], false, &mut body, start, deadline);
    assert!(matches!(r, Err(Failure::Error(e)) if e.contains("timed out")));
    assert!(session.output.len() < 2 * OUTPUT_MAX);
    flood.join().unwrap();
}

/// The time is up even if the server never stops to say something.
#[test]
fn chatter_does_not_stop_the_clock() {
    let (ours, theirs) = UnixStream::pair().unwrap();
    ours.set_nonblocking(true).unwrap();
    let chatter = std::thread::spawn(move || {
        let frames = frame(PRIORITY, 0, 1, &[0; 5]).repeat(5000);
        while (&theirs).write_all(&frames).is_ok() {}
    });
    let mut transport = Transport::new(ours.into());
    let mut session = Session::new();
    let start = now(libc::CLOCK_MONOTONIC);
    let deadline = usec_add(start, USEC_PER_SEC / 3);
    let mut write = |_: &[u8]| true;
    let mut body = Body::Data(b"x", &mut write);
    let r = session.exchange(&mut transport, &[], false, &mut body, start, deadline);
    assert!(matches!(r, Err(Failure::Error(e)) if e.contains("timed out")));
    drop(transport);
    chatter.join().unwrap();
}

/// What a server sends before it hangs up.
#[test]
#[ignore = "takes long"]
fn fuzz_http2_answer() {
    let head = answer("202");
    let seeds = [
        [
            frame(SETTINGS, 0, 0, b"\0\x04\0\0\xff\xff\0\x05\0\0\x40\0"),
            frame(WINDOW_UPDATE, 0, 0, b"\0\0\x10\0"),
            frame(HEADERS, END_HEADERS, 1, &answer("103")),
            frame(HEADERS, END_HEADERS, 1, &head),
            frame(DATA, PADDED, 1, b"\x02OK\0\0"),
            frame(DATA, END_STREAM, 1, b"\n"),
        ],
        [
            frame(PING, 0, 0, b"12345678"),
            frame(HEADERS, 0, 1, &head[..3]),
            frame(CONTINUATION, END_HEADERS, 1, &head[3..]),
            frame(PRIORITY, 0, 1, &[0; 5]),
            frame(RST_STREAM, 0, 1, &NO_ERROR.to_be_bytes()),
            frame(GOAWAY, 0, 0, &[0; 8]),
        ],
    ];
    fuzz_harness::Target::without_corpus("fuzz-http2-answer")
        .seeds(seeds.map(|frames| frames.concat()))
        .run(|data| {
            let (ours, mut theirs) = UnixStream::pair().unwrap();
            ours.set_nonblocking(true).unwrap();
            theirs.write_all(data).unwrap();
            theirs.shutdown(std::net::Shutdown::Write).unwrap();
            let mut transport = Transport::new(ours.into());
            let start = now(libc::CLOCK_MONOTONIC);
            let deadline = usec_add(start, 60 * USEC_PER_SEC);
            let mut write = |_: &[u8]| true;
            let mut body = Body::Data(b"x", &mut write);
            let _ = Session::new().exchange(&mut transport, &[], false, &mut body, start, deadline);
        });
}
