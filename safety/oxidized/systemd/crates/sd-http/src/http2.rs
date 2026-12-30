//! What systemd uses of libcurl and nghttp2: one request at a time over a connection with TLS, whose server prefers HTTP/2
//! (RFC 9113). The messages are theirs.

use sd_basic::log_debug;
use sd_basic::time::{Usec, now};

use crate::hpack::{self, Header};
use crate::http_client::{
    Body, Failure, HeaderSize, Receiver, Response, TRUNCATED, Upload, WriteFunction, make_room,
    poll, receive_error, timed_out,
};
use crate::http_transport::{Progress, Transport};

const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
const FRAME_HEADER: usize = 9;
/// `SETTINGS_MAX_FRAME_SIZE`, which nobody may lower. We leave ours at that.
const FRAME_MAX: usize = 16384;
const WINDOW_DEFAULT: i64 = 65535;
const WINDOW_MAX: i64 = 0x7fff_ffff;
/// The upper bit of a stream's number has no meaning.
const ID_MASK: u32 = 0x7fff_ffff;
/// How many settings a frame may have.
const SETTINGS_MAX: usize = 32;
/// How many parts more than one headers may have.
const CONTINUATIONS_MAX: usize = 8;
/// Whoever makes us answer without listening is not listened to either.
const OUTPUT_MAX: usize = 1024 * 1024;
/// How much the peer may send at once on a stream, and on the connection.
const STREAM_WINDOW: u32 = 65536;
const CONNECTION_WINDOW: u32 = 1000 * 1024 * 1024;
/// The first for a download, for which a small one takes a round trip each time it is full
const DOWNLOAD_WINDOW: u32 = 10 * 1024 * 1024;
/// How much of the body is asked for at once.
const UPLOAD_SIZE: usize = 64 * 1024;

const DATA: u8 = 0;
const HEADERS: u8 = 1;
const PRIORITY: u8 = 2;
const RST_STREAM: u8 = 3;
const SETTINGS: u8 = 4;
const PUSH_PROMISE: u8 = 5;
const PING: u8 = 6;
const GOAWAY: u8 = 7;
const WINDOW_UPDATE: u8 = 8;
const CONTINUATION: u8 = 9;

const END_STREAM: u8 = 1;
const ACK: u8 = 1;
const END_HEADERS: u8 = 4;
const PADDED: u8 = 8;
const WITH_PRIORITY: u8 = 0x20;

const NO_ERROR: u32 = 0;
const PROTOCOL_ERROR: u32 = 1;
const FLOW_CONTROL_ERROR: u32 = 3;
const FRAME_SIZE_ERROR: u32 = 6;
const STREAM_CLOSED: u32 = 5;
const REFUSED_STREAM: u32 = 7;
const COMPRESSION_ERROR: u32 = 9;
const ENHANCE_YOUR_CALM: u32 = 11;
const HTTP_1_1_REQUIRED: u32 = 13;

fn error_name(code: u32) -> &'static str {
    const NAMES: [&str; 14] = [
        "NO_ERROR",
        "PROTOCOL_ERROR",
        "INTERNAL_ERROR",
        "FLOW_CONTROL_ERROR",
        "SETTINGS_TIMEOUT",
        "STREAM_CLOSED",
        "FRAME_SIZE_ERROR",
        "REFUSED_STREAM",
        "CANCEL",
        "COMPRESSION_ERROR",
        "CONNECT_ERROR",
        "ENHANCE_YOUR_CALM",
        "INADEQUATE_SECURITY",
        "HTTP_1_1_REQUIRED",
    ];
    NAMES.get(code as usize).copied().unwrap_or("unknown")
}

/// The end of the connection: what we tell the peer, and the user.
struct ConnectionError {
    /// `NO_ERROR` if the peer does not have to know.
    code: u32,
    debug: &'static str,
    message: Option<String>,
}

fn broken(code: u32, debug: &'static str) -> ConnectionError {
    ConnectionError {
        code,
        debug,
        message: None,
    }
}

const SHUTDOWN: &str = "shutdown\0";

const PROTOCOL: &str = "-505: Protocol error";
const FLOW_CONTROL: &str = "-524: Flow control error";
const MESSAGING: &str = "-532: Violation in HTTP messaging rule";

struct Frame {
    kind: u8,
    flags: u8,
    stream: u32,
    payload: Vec<u8>,
}

impl Frame {
    fn has(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }

    /// What libcurl says about it. Mostly `print_frame()` of nghttp2.
    fn invalid(&self, error: &str) -> String {
        let bit = |f| u8::from(self.has(f));
        let n = self.payload.len();
        let what = match self.kind {
            DATA => format!("DATA, len={n}, eos={}, padlen=0", bit(END_STREAM)),
            HEADERS => format!(
                "HEADERS, len={n}, hend={}, eos={}",
                bit(END_HEADERS),
                bit(END_STREAM)
            ),
            PUSH_PROMISE => format!("PUSH_PROMISE, len={n}, hend={}", bit(END_HEADERS)),
            SETTINGS => format!("SETTINGS, len={n}"),
            PING => format!("PING, len={n}, ack={}", bit(ACK)),
            GOAWAY => {
                let code = self.payload.get(4..).and_then(|p| p.first_chunk());
                let reason = self.payload.get(8..).unwrap_or_default();
                format!(
                    "GOAWAY, error={}, reason='{}', last_stream={}",
                    u32::from_be_bytes(code.copied().unwrap_or_default()),
                    String::from_utf8_lossy(reason),
                    self.number() & ID_MASK
                )
            }
            _ => format!("WINDOW_UPDATE, incr={}", self.number() & ID_MASK),
        };
        format!(
            "[HTTP2] [{}] received invalid frame: FRAME[{what}], error {error}",
            self.stream
        )
    }

    /// Only a mistake that names a stream is told to the user in full.
    fn refuse(&self, code: u32, error: &str, debug: &'static str) -> ConnectionError {
        ConnectionError {
            message: (self.stream != 0).then(|| self.invalid(error)),
            ..broken(code, debug)
        }
    }

    fn has_size(&self, ok: bool) -> Result<(), ConnectionError> {
        ok.then_some(()).ok_or(broken(FRAME_SIZE_ERROR, ""))
    }

    /// Without padding
    fn content(&self) -> Result<&[u8], ConnectionError> {
        if !self.has(PADDED) {
            return Ok(&self.payload);
        }
        let bad = |debug| broken(PROTOCOL_ERROR, debug);
        let data = self.kind == DATA;
        let (n, rest) = self.payload.split_first().ok_or(bad(if data {
            "DATA: insufficient padding space"
        } else {
            "HEADERS: insufficient padding space"
        }))?;
        let length = rest.len().checked_sub(usize::from(*n));
        length.map(|n| &rest[..n]).ok_or(bad(if data {
            "DATA: invalid padding"
        } else {
            "HEADERS: invalid padding"
        }))
    }

    fn number(&self) -> u32 {
        let b = self.payload.first_chunk().copied().unwrap_or_default();
        u32::from_be_bytes(b)
    }
}

/// A request and its answer.
struct Stream<'a> {
    id: u32,
    receiver: Option<&'a dyn Receiver>,
    send_window: i64,
    /// Nothing has come yet, and the connection was there before. Then it may be a dead one.
    silent: bool,
    /// The peer has said something about it.
    opened: bool,
    response: Option<Response>,
    received: u64,
    header_size: HeaderSize,
    /// The peer has nothing more to say, or does not want to.
    ended: bool,
    reset: Option<u32>,
    failed: Option<String>,
    /// The peer has not looked at the request, so that it can be sent again.
    ignored: bool,
}

impl Stream<'_> {
    /// Tells the receiver what curl would, in the form of HTTP/1. The status is that of the answer if these are trailers.
    fn give_head(&mut self, status: u16, r: &Response) {
        let Some(receiver) = self.receiver else {
            return;
        };
        let line = |(name, value): &(String, String)| format!("{name}: {value}\r\n");
        let ok = if r.status == 0 {
            let mut headers = r.headers.iter();
            headers.all(|h| receiver.trailer(status, line(h).as_bytes()))
        } else {
            let headers: String = r.headers.iter().map(line).collect();
            let lines = format!("HTTP/2 {status} \r\n{headers}\r\n");
            receiver.head(status, lines.as_bytes())
        };
        if !ok {
            self.failed = Some("Failure writing output to destination, passed 0 returned 0".into());
        }
    }

    /// How much of an answer the peer has announced.
    fn length(&self) -> Option<u64> {
        let r = self.response.as_ref()?;
        if matches!(r.status, 204 | 304) {
            return Some(0);
        }
        r.header("content-length")?.parse().ok()
    }
}

/// What nghttp2 lets through of the headers of an answer, or of what comes after its body. The status is 0 if there is none. If one of
/// them is wrong it is returned.
fn parse_headers(headers: Vec<Header>, answer: Option<&Response>) -> Result<Response, Header> {
    let mut r = Response::default();
    let mut regular = false;
    let mut length_known = answer.is_some_and(|a| a.header("content-length").is_some());
    for (name, value) in headers {
        let text = |b| String::from_utf8_lossy(b).into_owned();
        let digits = !value.is_empty() && value.iter().all(u8::is_ascii_digit);
        let ok = match &name[..] {
            b":status" => {
                let first = answer.is_none() && !regular && r.status == 0;
                r.status = text(&value).parse().unwrap_or(0);
                first && digits && value.len() == 3 && r.status >= 100 && r.status != 101
            }
            b"content-length" => match answer.map_or(r.status, |a| a.status) {
                100..=199 => false,
                204 => value == b"0",
                _ => {
                    let n = digits.then(|| text(&value).parse::<i64>().ok());
                    !std::mem::replace(&mut length_known, true) && n.flatten().is_some()
                }
            },
            b"connection" | b"keep-alive" | b"proxy-connection" | b"transfer-encoding"
            | b"upgrade" => false,
            b"te" => value.eq_ignore_ascii_case(b"trailers"),
            [b':', ..] => false,
            n => !n.iter().any(u8::is_ascii_uppercase),
        };
        if !ok {
            return Err((name, value));
        }
        if name.starts_with(b":") {
            continue;
        }
        regular = true;
        // What is not even a header is left out, but is no reason to give up.
        let token = |c: &u8| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(c);
        let bad = |c: &u8| c.is_ascii_control() && *c != b'\t';
        if !name.is_empty() && name.iter().all(token) && !value.iter().any(bad) {
            r.headers.push((text(&name), text(&value)));
        }
    }
    Ok(r)
}

/// A connection, whose first frames are waiting to be sent.
pub struct Session {
    decoder: hpack::Decoder,
    input: Vec<u8>,
    output: Vec<u8>,
    next_id: u32,
    send_window: i64,
    peer_window: i64,
    peer_frame_max: usize,
    /// The first frame of headers that are not complete, and how many have come after it.
    headers: Option<(Frame, usize)>,
    /// No further requests
    going_away: bool,
    /// The peer knows already that it is over.
    dead: bool,
}

fn put_frame(out: &mut Vec<u8>, kind: u8, flags: u8, stream: u32, payload: &[u8]) {
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
    out.extend_from_slice(&[kind, flags]);
    out.extend_from_slice(&stream.to_be_bytes());
    out.extend_from_slice(payload);
}

impl Session {
    pub fn new() -> Self {
        let mut output = PREFACE.to_vec();
        // The names of the settings are MAX_CONCURRENT_STREAMS, INITIAL_WINDOW_SIZE and ENABLE_PUSH.
        let settings: Vec<u8> = [(3u16, 100u32), (4, STREAM_WINDOW), (2, 0)]
            .iter()
            .flat_map(|(name, value)| [&name.to_be_bytes()[..], &value.to_be_bytes()].concat())
            .collect();
        put_frame(&mut output, SETTINGS, 0, 0, &settings);
        let more = CONNECTION_WINDOW - WINDOW_DEFAULT as u32;
        put_frame(&mut output, WINDOW_UPDATE, 0, 0, &more.to_be_bytes());
        Self {
            decoder: hpack::Decoder::default(),
            input: Vec::new(),
            output,
            next_id: 1,
            send_window: WINDOW_DEFAULT,
            peer_window: WINDOW_DEFAULT,
            peer_frame_max: FRAME_MAX,
            headers: None,
            going_away: false,
            dead: false,
        }
    }

    /// Whether the connection can be used for another request. Looks at what the peer has said in the meantime.
    pub fn is_alive(&mut self, t: &mut Transport) -> bool {
        loop {
            match t.read(&mut self.input) {
                Ok(Progress::Done) => {
                    if self.process(&mut None, &mut None).is_err() {
                        return false;
                    }
                }
                Ok(Progress::Blocked) => return !self.going_away && self.next_id < 1 << 30,
                Ok(Progress::End) | Err(_) => return false,
            }
        }
    }

    fn go_away(&mut self, code: u32, debug: &str) {
        self.dead = true;
        let payload = [&[0; 4], &code.to_be_bytes(), debug.as_bytes()].concat();
        put_frame(&mut self.output, GOAWAY, 0, 0, &payload);
    }

    /// Says goodbye.
    pub fn close(mut self, mut t: Transport) {
        if !self.dead {
            self.go_away(NO_ERROR, SHUTDOWN);
            let _ = t.write(&mut self.output);
        }
        t.shutdown();
    }

    /// Takes one frame off the input.
    fn next_frame(&mut self) -> Result<Option<Frame>, ConnectionError> {
        let Some(h) = self.input.first_chunk::<FRAME_HEADER>().copied() else {
            return Ok(None);
        };
        let length = u32::from_be_bytes([0, h[0], h[1], h[2]]) as usize;
        if length > FRAME_MAX {
            return Err(broken(FRAME_SIZE_ERROR, "too large frame size"));
        }
        if self.input.len() < FRAME_HEADER + length {
            return Ok(None);
        }
        let rest = self.input.split_off(FRAME_HEADER + length);
        let payload = std::mem::replace(&mut self.input, rest).split_off(FRAME_HEADER);
        Ok(Some(Frame {
            kind: h[3],
            flags: h[4],
            stream: u32::from_be_bytes([h[5] & 0x7f, h[6], h[7], h[8]]),
            payload,
        }))
    }

    /// Whether nobody has used the stream yet. The peer cannot begin one.
    fn is_idle(&self, stream: u32) -> bool {
        stream >= self.next_id || stream.is_multiple_of(2)
    }

    /// All frames of the input.
    fn process(
        &mut self,
        s: &mut Option<&mut Stream<'_>>,
        write: &mut Option<WriteFunction<'_>>,
    ) -> Result<(), ConnectionError> {
        while let Some(f) = self.next_frame()? {
            if self.headers.is_some() {
                self.on_continuation(&f, s)?;
                continue;
            }
            // About the connection, not about one stream.
            let general = |debug| match f.stream {
                0 => Ok(()),
                _ => Err(f.refuse(PROTOCOL_ERROR, PROTOCOL, debug)),
            };
            match f.kind {
                DATA => self.on_data(&f, s, write)?,
                HEADERS => {
                    let mut content = f.content()?;
                    if f.has(WITH_PRIORITY) {
                        content = content.get(5..).ok_or(broken(FRAME_SIZE_ERROR, ""))?;
                    }
                    if f.stream == 0 {
                        return Err(broken(PROTOCOL_ERROR, "request HEADERS: stream_id == 0"));
                    }
                    if self.is_idle(f.stream) {
                        let debug = "request HEADERS: client received request";
                        return Err(broken(PROTOCOL_ERROR, debug));
                    }
                    let f = Frame {
                        payload: content.to_vec(),
                        ..f
                    };
                    if f.has(END_HEADERS) {
                        self.on_headers(&f, s)?;
                    } else {
                        self.headers = Some((f, 0));
                    }
                }
                PRIORITY => f.has_size(f.payload.len() == 5)?,
                RST_STREAM => {
                    f.has_size(f.payload.len() == 4)?;
                    if f.stream == 0 {
                        return Err(broken(PROTOCOL_ERROR, "RST_STREAM: stream_id == 0"));
                    }
                    if self.is_idle(f.stream) {
                        return Err(broken(PROTOCOL_ERROR, "RST_STREAM: stream in idle"));
                    }
                    if let Some(s) = s.as_mut().filter(|s| s.id == f.stream) {
                        s.reset = Some(f.number());
                    }
                }
                SETTINGS => {
                    f.has_size(f.payload.len().is_multiple_of(6))?;
                    f.has_size(!f.has(ACK) || f.payload.is_empty())?;
                    general("SETTINGS: stream_id != 0")?;
                    self.on_settings(&f, s)?;
                }
                PUSH_PROMISE => {
                    let debug = "PUSH_PROMISE: push disabled";
                    return Err(f.refuse(PROTOCOL_ERROR, PROTOCOL, debug));
                }
                PING => {
                    f.has_size(f.payload.len() == 8)?;
                    general("PING: stream_id != 0")?;
                    if !f.has(ACK) {
                        put_frame(&mut self.output, PING, ACK, 0, &f.payload);
                    }
                }
                GOAWAY => {
                    f.has_size(f.payload.len() >= 8)?;
                    general("GOAWAY: stream_id != 0")?;
                    self.going_away = true;
                    let last = f.number() & ID_MASK;
                    log_debug!("received GOAWAY, last_stream={last}");
                    if let Some(s) = s.as_mut().filter(|s| s.id > last) {
                        s.ignored = true;
                    }
                }
                WINDOW_UPDATE => {
                    f.has_size(f.payload.len() == 4)?;
                    self.on_window_update(&f, s)?;
                }
                CONTINUATION => {
                    return Err(broken(PROTOCOL_ERROR, "CONTINUATION: unexpected"));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// The headers go on, and nothing else may come before their end.
    fn on_continuation(
        &mut self,
        f: &Frame,
        s: &mut Option<&mut Stream<'_>>,
    ) -> Result<(), ConnectionError> {
        let Some((mut h, count)) = self.headers.take() else {
            return Ok(());
        };
        if f.kind != CONTINUATION || f.stream != h.stream {
            let debug = "unexpected non-CONTINUATION frame or stream_id is invalid";
            return Err(broken(PROTOCOL_ERROR, debug));
        }
        if count == CONTINUATIONS_MAX {
            return Err(ConnectionError {
                message: Some(
                    "nghttp2 recv error -905: Too many CONTINUATION frames following a HEADER frame"
                        .into(),
                ),
                ..broken(NO_ERROR, "")
            });
        }
        h.payload.extend_from_slice(&f.payload);
        h.flags |= f.flags & END_HEADERS;
        if h.has(END_HEADERS) {
            self.on_headers(&h, s)
        } else {
            self.headers = Some((h, count + 1));
            Ok(())
        }
    }

    fn reset(&mut self, stream: u32, code: u32) {
        put_frame(&mut self.output, RST_STREAM, 0, stream, &code.to_be_bytes());
    }

    fn on_settings(
        &mut self,
        f: &Frame,
        s: &mut Option<&mut Stream<'_>>,
    ) -> Result<(), ConnectionError> {
        if f.has(ACK) {
            return Ok(());
        }
        if f.payload.len() / 6 > SETTINGS_MAX {
            let debug = "SETTINGS: too many setting entries";
            return Err(broken(ENHANCE_YOUR_CALM, debug));
        }
        for [a, b, value @ ..] in f.payload.as_chunks::<6>().0 {
            let value = u32::from_be_bytes(*value);
            match u16::from_be_bytes([*a, *b]) {
                2 if value != 0 => {
                    return Err(broken(
                        PROTOCOL_ERROR,
                        "SETTINGS: server attempted to enable push",
                    ));
                }
                4 => {
                    let window = i64::from(value);
                    if window > WINDOW_MAX {
                        return Err(broken(
                            FLOW_CONTROL_ERROR,
                            "SETTINGS: too large SETTINGS_INITIAL_WINDOW_SIZE",
                        ));
                    }
                    // Also for the stream that is there, whose window can become negative by this.
                    if let Some(s) = s {
                        s.send_window += window - self.peer_window;
                    }
                    self.peer_window = window;
                }
                5 => {
                    let size = value as usize;
                    if !(FRAME_MAX..1 << 24).contains(&size) {
                        return Err(broken(
                            PROTOCOL_ERROR,
                            "SETTINGS: invalid SETTINGS_MAX_FRAME_SIZE",
                        ));
                    }
                    self.peer_frame_max = size;
                }
                _ => {}
            }
        }
        put_frame(&mut self.output, SETTINGS, ACK, 0, &[]);
        Ok(())
    }

    fn on_window_update(
        &mut self,
        f: &Frame,
        s: &mut Option<&mut Stream<'_>>,
    ) -> Result<(), ConnectionError> {
        let more = f.number() & ID_MASK;
        if more == 0 {
            let debug = "WINDOW_UPDATE: window_size_increment == 0";
            return Err(f.refuse(PROTOCOL_ERROR, PROTOCOL, debug));
        }
        let window = match s.as_mut().filter(|s| s.id == f.stream) {
            Some(s) => &mut s.send_window,
            None if f.stream == 0 => &mut self.send_window,
            None if self.is_idle(f.stream) => {
                return Err(broken(PROTOCOL_ERROR, "WINDOW_UPDATE to idle stream"));
            }
            None => return Ok(()),
        };
        *window += i64::from(more);
        if *window > WINDOW_MAX {
            let debug = "WINDOW_UPDATE: window size overflow";
            return Err(f.refuse(FLOW_CONTROL_ERROR, FLOW_CONTROL, debug));
        }
        Ok(())
    }

    /// Something is wrong with an answer, but not with the connection.
    fn fail_stream(&mut self, s: &mut Stream<'_>, message: String) {
        self.reset(s.id, PROTOCOL_ERROR);
        s.reset = Some(PROTOCOL_ERROR);
        s.failed = Some(message);
    }

    fn on_headers(
        &mut self,
        f: &Frame,
        s: &mut Option<&mut Stream<'_>>,
    ) -> Result<(), ConnectionError> {
        // Also for a stream that nobody is interested in anymore, or the next ones would be wrong.
        let mut size = HeaderSize::default();
        if let Some(s) = s.as_ref().filter(|s| s.id == f.stream) {
            size = s.header_size;
        }
        let mut headers = Vec::new();
        let r = self.decoder.decode(&f.payload, |(name, value)| {
            // As long as curl's version of it, which looks like HTTP/1.
            let punctuation = if name == b":status" { 3 } else { 4 };
            size.add_header(name.len() + value.len() + punctuation)?;
            headers.push((name, value));
            Ok(())
        });
        let r = r.ok_or(broken(COMPRESSION_ERROR, ""))?;
        r.and_then(|()| size.add_line(2))
            .map_err(|message| ConnectionError {
                message: Some(message),
                ..broken(NO_ERROR, "")
            })?;
        let Some(s) = s
            .as_mut()
            .filter(|s| s.id == f.stream && !s.ended && s.failed.is_none())
        else {
            return Ok(());
        };
        s.opened = true;
        s.header_size = size;
        let mut head = match parse_headers(headers, s.response.as_ref()) {
            Ok(head) => head,
            Err((name, value)) => {
                let e = format!(
                    "Invalid HTTP header field was received: frame type: 1, stream: {}, name: [{}], value: [{}]",
                    s.id,
                    String::from_utf8_lossy(&name),
                    String::from_utf8_lossy(&value)
                );
                self.fail_stream(s, e);
                return Ok(());
            }
        };
        let end = f.has(END_STREAM);
        let status = s.response.as_ref().map_or(head.status, |r| r.status);
        if head.status != 0 || s.response.is_some() {
            s.give_head(status, &head);
        }
        match (&mut s.response, head.status) {
            (None, 100..=199) if !end => return Ok(()),
            (None, 200..) => s.response = Some(head),
            (Some(r), _) if end => r.headers.append(&mut head.headers),
            _ => {
                self.fail_stream(s, f.invalid(MESSAGING));
                return Ok(());
            }
        }
        if end {
            self.end_stream(s, f);
        }
        Ok(())
    }

    fn end_stream(&mut self, s: &mut Stream<'_>, f: &Frame) {
        s.ended = true;
        if s.length().is_some_and(|n| n != s.received) {
            self.fail_stream(s, f.invalid(MESSAGING));
        }
    }

    fn on_data(
        &mut self,
        f: &Frame,
        s: &mut Option<&mut Stream<'_>>,
        write: &mut Option<WriteFunction<'_>>,
    ) -> Result<(), ConnectionError> {
        if f.stream == 0 {
            return Err(broken(PROTOCOL_ERROR, "DATA: stream_id == 0"));
        }
        if self.is_idle(f.stream) {
            return Err(broken(PROTOCOL_ERROR, "DATA: stream in idle"));
        }
        // Padding counts as well.
        let length = (f.payload.len() as u32).to_be_bytes();
        if !f.payload.is_empty() {
            put_frame(&mut self.output, WINDOW_UPDATE, 0, 0, &length);
        }
        let Some(s) = s
            .as_mut()
            .filter(|s| s.id == f.stream && !s.ended && s.failed.is_none())
        else {
            return Ok(());
        };
        if !s.opened {
            return Err(broken(PROTOCOL_ERROR, "DATA: stream not opened"));
        }
        let data = f.content()?;
        s.received += data.len() as u64;
        let too_much = s.length().is_some_and(|n| s.received > n);
        let Some(r) = s.response.as_mut().filter(|_| !too_much) else {
            self.fail_stream(s, f.invalid(PROTOCOL));
            return Ok(());
        };
        let kept = match s.receiver {
            None => r.keep(write, data),
            Some(receiver) => {
                let mut give = |d: &[u8]| receiver.data(d);
                let write: WriteFunction<'_> = &mut give;
                // Nobody wants what comes with a redirect.
                match r.location() {
                    Some(_) if receiver.follows() => Ok(()),
                    _ => r.keep(&mut Some(write), data),
                }
            }
        };
        if let Err(e) = kept {
            s.failed = Some(e);
        } else if f.has(END_STREAM) {
            self.end_stream(s, f);
        } else if !f.payload.is_empty() {
            put_frame(&mut self.output, WINDOW_UPDATE, 0, s.id, &length);
        }
        Ok(())
    }

    /// Queues the request itself.
    fn send_headers(&mut self, headers: &[(String, String)], end: bool) -> u32 {
        let id = self.next_id;
        self.next_id += 2;
        let mut block = Vec::new();
        for (name, value) in headers {
            hpack::encode(&mut block, name, value);
        }
        let n = block.len().div_ceil(self.peer_frame_max).max(1);
        for i in 0..n {
            let part = &block[i * self.peer_frame_max..];
            let part = &part[..part.len().min(self.peer_frame_max)];
            let kind = if i == 0 { HEADERS } else { CONTINUATION };
            let mut flags = if i + 1 == n { END_HEADERS } else { 0 };
            if i == 0 && end {
                flags |= END_STREAM;
            }
            put_frame(&mut self.output, kind, flags, id, part);
        }
        id
    }

    /// Queues as much of `data` as the peer takes now, the last of it with a mark. Whether that was all.
    fn send_data(&mut self, s: &mut Stream<'_>, data: &mut Vec<u8>, last: bool) -> bool {
        loop {
            let window = self.send_window.min(s.send_window).max(0);
            let n = data
                .len()
                .min(self.peer_frame_max.min(FRAME_MAX))
                .min(usize::try_from(window).unwrap_or(usize::MAX));
            let end = last && n == data.len();
            if n == 0 && !end {
                return data.is_empty();
            }
            let rest = data.split_off(n);
            let part = std::mem::replace(data, rest);
            put_frame(
                &mut self.output,
                DATA,
                u8::from(end) * END_STREAM,
                s.id,
                &part,
            );
            self.send_window -= n as i64;
            s.send_window -= n as i64;
            if end {
                return true;
            }
        }
    }

    /// One request and its answer, and whether the connection can be used again.
    pub(crate) async fn perform(
        &mut self,
        t: &mut Transport,
        headers: &[(String, String)],
        reused: bool,
        body: &mut Body<'_>,
        start: Usec,
        deadline: Usec,
    ) -> Result<(Response, bool), Failure> {
        let empty = matches!(body, Body::Data([], _) | Body::Get(_));
        let receiver = match body {
            Body::Get(receiver) => Some(*receiver),
            _ => None,
        };
        let id = self.send_headers(headers, empty);
        if receiver.is_some() {
            let more = (DOWNLOAD_WINDOW - STREAM_WINDOW).to_be_bytes();
            put_frame(&mut self.output, WINDOW_UPDATE, 0, id, &more);
        }
        let mut s = Stream {
            id,
            receiver,
            send_window: self.peer_window,
            silent: reused,
            opened: false,
            response: None,
            received: 0,
            header_size: HeaderSize::default(),
            ended: false,
            reset: None,
            failed: None,
            ignored: false,
        };
        let mut upload = UploadState {
            done: empty,
            ..Default::default()
        };
        let r = self
            .transfer(t, &mut s, body, &mut upload, start, deadline)
            .await;
        let closed = s.ended && upload.done && !upload.aborted || s.reset.is_some() || s.ignored;
        if !closed && !self.dead {
            self.reset(s.id, STREAM_CLOSED);
        }
        r.map(|()| (s.response.unwrap_or_default(), !self.going_away))
    }

    async fn transfer(
        &mut self,
        t: &mut Transport,
        s: &mut Stream<'_>,
        body: &mut Body<'_>,
        upload: &mut UploadState,
        start: Usec,
        deadline: Usec,
    ) -> Result<(), Failure> {
        loop {
            // Everything that is there comes before our next word, which a server that is gone would answer with a reset.
            let mut end = false;
            while !end && self.output.len() < OUTPUT_MAX && now(libc::CLOCK_MONOTONIC) < deadline {
                match t.read(&mut self.input) {
                    Ok(Progress::Blocked) => break,
                    Ok(Progress::Done) => {
                        s.silent = false;
                        let mut write: Option<WriteFunction<'_>> = match body {
                            Body::Data(_, write) => Some(write),
                            Body::Upload(_) | Body::Get(_) => None,
                        };
                        if let Err(e) = self.process(&mut Some(s), &mut write) {
                            return Err(Failure::Error(self.fail(t, e)));
                        }
                        upload.waits = false;
                        judge(s, upload)?;
                        make_room(body).await?;
                    }
                    Ok(Progress::End) if !s.silent => end = true,
                    Err(e) if !s.silent => return Err(Failure::Error(receive_error(&e))),
                    Ok(Progress::End) | Err(_) => return Err(upload.again(Failure::Stale)),
                }
            }

            if !upload.done && self.output.is_empty() && t.flushed() {
                self.fill(s, body, upload)?;
            }
            let blocked = match t.write(&mut self.output) {
                Ok(p) => p == Progress::Blocked,
                // Reading tells more about the reason.
                Err(e) => {
                    log_debug!("Failed to send: {e}");
                    self.output.clear();
                    upload.done = true;
                    false
                }
            };
            if s.ended && upload.done && !blocked {
                return Ok(());
            }
            if end {
                return Err(Failure::Error(if t.is_truncated() {
                    TRUNCATED.into()
                } else {
                    "Error in the HTTP2 framing layer".into()
                }));
            }

            let ready = if now(libc::CLOCK_MONOTONIC) >= deadline {
                false
            } else if !blocked && !upload.done && !upload.waits {
                true
            } else {
                let mut events = 0;
                if self.output.len() < OUTPUT_MAX {
                    events |= libc::EPOLLIN;
                }
                if blocked {
                    events |= libc::EPOLLOUT;
                }
                poll(t, t.events(events as u32) as i16, deadline).await
            };
            if !ready {
                let e = timed_out(start, s.received, s.length());
                return Err(Failure::Error(e));
            }
        }
    }

    /// Tells the peer what it did, and returns what to tell the user.
    fn fail(&mut self, t: &mut Transport, e: ConnectionError) -> String {
        if e.code != NO_ERROR {
            self.go_away(e.code, e.debug);
            let _ = t.write(&mut self.output);
        }
        e.message.unwrap_or_else(|| {
            let name = error_name(e.code);
            format!(
                "nghttp2 shuts down connection with error {}: {name}",
                e.code
            )
        })
    }

    /// Gets more of the body and queues it.
    fn fill(
        &mut self,
        stream: &mut Stream<'_>,
        body: &mut Body<'_>,
        upload: &mut UploadState,
    ) -> Result<(), Failure> {
        // As much as there is room for: only at the end do we know that it was that, and the server may be done before.
        while upload.data.len() < UPLOAD_SIZE && !upload.last {
            match body {
                Body::Data(data, _) => (upload.data, upload.last) = (data.to_vec(), true),
                Body::Get(_) => upload.last = true,
                Body::Upload(body) => {
                    upload.started = true;
                    match body(UPLOAD_SIZE - upload.data.len()) {
                        Upload::Data(d) => upload.data.extend(d),
                        Upload::Chunks(c) => upload.data.extend(c.concat()),
                        Upload::End => upload.last = true,
                        Upload::Abort => {
                            return Err(Failure::Error("operation aborted by callback".into()));
                        }
                    }
                }
            }
        }

        let all = self.send_data(stream, &mut upload.data, upload.last);
        upload.done = all && upload.last;
        // Until the peer lets us send more.
        upload.waits = !all && self.output.is_empty();
        Ok(())
    }
}

/// Whether what has come so far ends the exchange.
fn judge(s: &mut Stream<'_>, upload: &mut UploadState) -> Result<(), Failure> {
    if let Some(e) = s.failed.take() {
        return Err(Failure::Error(e));
    }
    if !upload.done && s.response.as_ref().is_some_and(|r| r.status >= 300) {
        log_debug!("HTTP error before end of send, stop sending");
        (upload.done, upload.aborted) = (true, true);
    }
    if s.response.is_some() && s.reset == Some(NO_ERROR) {
        // It has all that it needs.
        (s.ended, upload.done) = (true, true);
    }
    // Once both sides are done a reset means nothing anymore.
    if s.ended && (s.reset.is_none() || upload.done && !upload.aborted) {
        return Ok(());
    }
    if s.ignored || s.reset == Some(REFUSED_STREAM) {
        return Err(upload.again(Failure::Stale));
    }
    match s.reset {
        None => Ok(()),
        Some(NO_ERROR) => Err(Failure::Error(format!(
            "HTTP/2 stream {} was closed cleanly, but before getting all response header fields, treated as error",
            s.id
        ))),
        Some(HTTP_1_1_REQUIRED) => Err(upload.again(Failure::Http1Required)),
        Some(code) => Err(Failure::Error(format!(
            "HTTP/2 stream {} reset by server (error 0x{code:x} {})",
            s.id,
            error_name(code)
        ))),
    }
}

/// The body on its way out.
#[derive(Default)]
struct UploadState {
    data: Vec<u8>,
    /// There is nothing after `data`.
    last: bool,
    /// Somebody was asked for a part that he does not give twice.
    started: bool,
    /// All of it is queued, or the server does not want the rest.
    done: bool,
    aborted: bool,
    /// For a larger window
    waits: bool,
}

impl UploadState {
    /// The request did not arrive. `how` says how to send it again, if that is possible.
    fn again(&self, how: Failure) -> Failure {
        if self.started {
            Failure::Error("necessary data rewind was not possible".into())
        } else {
            how
        }
    }
}

#[cfg(test)]
impl Session {
    fn exchange(
        &mut self,
        t: &mut Transport,
        headers: &[(String, String)],
        reused: bool,
        body: &mut Body<'_>,
        start: Usec,
        deadline: Usec,
    ) -> Result<(Response, bool), Failure> {
        crate::wait::block_on(self.perform(t, headers, reused, body, start, deadline))
    }
}

#[cfg(test)]
#[path = "tests/http2.rs"]
mod tests;
