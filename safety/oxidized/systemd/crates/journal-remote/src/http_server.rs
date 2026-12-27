//! What systemd uses of libmicrohttpd: an HTTP/1.1 server, on an event loop. The order of headers, the pages
//! for bad requests and the messages in the log are libmicrohttpd's.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read as _;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::rc::Rc;

use rustls::ServerConnection;
use rustls::pki_types::CertificateDer;
use sd_basic::errno::{errno_is_accept_again, errno_is_resource};
use sd_basic::fd_util::fd_nonblock;
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC, Usec, now};
use sd_basic::{Errno, Result, log_debug, log_info};
use sd_event::{Enabled, EventLoop, Fired, HasEventLoop, SourceId};

use crate::http_request::{
    BodyLength, CHUNK_LINE_TOO_BIG, CHUNK_TOO_LARGE, CHUNKED_MALFORMED, FOOTER_TOO_BIG, Framing,
    HEADER_TOO_BIG, HeaderLine, REQUEST_TOO_BIG, Request, RequestError, Version,
    method_is_standard, next_header, no_space_status, parse_request_line, redirect_page,
};
use crate::http_transport::{Progress, Transport};
use crate::tls::ServerTls;

/// `MHD_MAX_CONNECTIONS_DEFAULT`
const MAX_CONNECTIONS: usize = libc::FD_SETSIZE - 5;
/// `MHD_POOL_SIZE_DEFAULT`
pub const DEFAULT_MEMORY_LIMIT: usize = 32 * 1024;
/// What a header costs in addition to its text.
const HEADER_OVERHEAD: usize = 56;
/// How much of a body is collected before it is sent.
const OUTPUT_SIZE: usize = 32 * 1024;
/// How often a connection reads or writes before it is the turn of the others.
const IO_BUDGET: u32 = 16;
/// How long to wait for others to give back what there is not enough of.
const ACCEPT_RETRY_USEC: Usec = USEC_PER_SEC;

/// `microhttpd_logger()`
fn mhd_log(message: &str) {
    log_info!("microhttpd: {message}");
}

pub struct DaemonOptions {
    pub tls: Option<ServerTls>,
    /// `MHD_OPTION_STRICT_FOR_CLIENT`
    pub strict: bool,
    /// How large the headers of a request may be, roughly.
    pub memory_limit: usize,
}

/// What a body that is written step by step has to say.
pub enum Read {
    /// Not empty
    Data(Vec<u8>),
    End,
    /// The connection is closed without the end of the body, so that the client knows.
    Error,
    /// Call again when the descriptor is ready, or at this point in CLOCK_MONOTONIC.
    Wait {
        fd: RawFd,
        events: u32,
        until: Usec,
    },
}

pub trait BodyReader {
    /// At most `max` bytes.
    fn read(&mut self, max: usize) -> Read;
}

pub enum Body {
    Bytes(Vec<u8>),
    File(File, u64),
    /// Of unknown length
    Reader(Box<dyn BodyReader>),
}

impl Body {
    fn length(&self) -> Option<u64> {
        match self {
            Self::Bytes(b) => Some(b.len() as u64),
            Self::File(_, size) => Some(*size),
            Self::Reader(_) => None,
        }
    }
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: Body,
}

pub enum Action {
    /// `MHD_YES` without a response: go on receiving
    Continue,
    Respond(Response),
    /// `MHD_NO`: close the connection
    Close,
}

/// The connection that a request came in on.
pub struct Peer<'a> {
    pub fd: BorrowedFd<'a>,
    pub tls: Option<&'a ServerTls>,
    /// Empty if the client did not send any.
    pub certificates: &'a [CertificateDer<'static>],
}

/// The application, which is the state of the event loop.
pub trait HttpHandler: HasEventLoop + 'static {
    /// What it wants to remember about a request. Dropped when the response has been sent.
    type Context;

    fn http_server(&mut self) -> &mut HttpServer<Self>;

    /// Called when the headers have arrived, then for each piece of the body, and once more at the end; `data`
    /// is empty the first and the last time. A response in between closes the connection, as in libmicrohttpd.
    fn http_request(
        &mut self,
        peer: &Peer<'_>,
        request: &Request,
        data: &[u8],
        context: &mut Option<Self::Context>,
    ) -> Action;
}

struct Daemon {
    listen: OwnedFd,
    options: DaemonOptions,
}

/// All daemons of a program, and their connections.
pub struct HttpServer<M: HttpHandler> {
    listeners: Vec<SourceId>,
    connections: HashMap<u64, Connection<M>>,
    next_id: u64,
}

impl<M: HttpHandler> Default for HttpServer<M> {
    fn default() -> Self {
        Self {
            listeners: Vec::new(),
            connections: HashMap::new(),
            next_id: 0,
        }
    }
}

/// Starts answering requests to the listening socket.
pub fn start_daemon<M: HttpHandler>(m: &mut M, listen: OwnedFd, options: DaemonOptions) -> Result {
    fd_nonblock(listen.as_fd(), true)?;
    let fd = listen.as_raw_fd();
    let daemon = Rc::new(Daemon { listen, options });
    let handler = Rc::new(move |m: &mut M, id, _| {
        accept_connections(m, id, &daemon);
        Ok(())
    });
    let id = m.event_loop().add_io(fd, libc::EPOLLIN as u32, handler)?;
    m.event_loop().set_description(id, "http-listen");
    m.http_server().listeners.push(id);
    Ok(())
}

fn accept_connections<M: HttpHandler>(m: &mut M, source: SourceId, daemon: &Rc<Daemon>) {
    // One iteration each, so that the connections get their turn.
    if m.http_server().connections.len() >= MAX_CONNECTIONS {
        let _ = m.event_loop().set_enabled(source, Enabled::Off);
        return;
    }
    let flags = libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
    let null = std::ptr::null_mut();
    // SAFETY: without room for an address none is stored.
    let fd = unsafe { libc::accept4(daemon.listen.as_raw_fd(), null, null.cast(), flags) };
    // SAFETY: the new descriptor is owned by nobody else.
    let socket = Errno::result(fd).map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
    let socket = match socket {
        Ok(s) => s,
        Err(e) if errno_is_accept_again(e) => return,
        Err(e) => {
            mhd_log(&format!("Error accepting connection: {}", e.desc()));
            if errno_is_resource(e) {
                let _ = m.event_loop().set_enabled(source, Enabled::Off);
                let retry = Rc::new(|m: &mut M, id, _| {
                    m.event_loop().remove(id);
                    enable_listeners(m);
                    Ok(())
                });
                let _ = m.event_loop().add_time_relative(
                    libc::CLOCK_MONOTONIC,
                    ACCEPT_RETRY_USEC,
                    0,
                    retry,
                );
            }
            return;
        }
    };
    let _ = nix::sys::socket::setsockopt(&socket, nix::sys::socket::sockopt::TcpNoDelay, &true);

    let transport = match &daemon.options.tls {
        Some(tls) => match ServerConnection::new(tls.config.clone()) {
            Ok(c) => Transport::server(socket, c),
            Err(e) => return mhd_log(&format!("Failed to initialise TLS session: {e}")),
        },
        None => Transport::new(socket),
    };

    let id = m.http_server().next_id;
    m.http_server().next_id += 1;
    let handler = Rc::new(move |m: &mut M, _, _: Fired| {
        dispatch_connection(m, id);
        Ok(())
    });
    let Ok(source) = m
        .event_loop()
        .add_io(transport.raw_fd(), libc::EPOLLIN as u32, handler)
    else {
        return;
    };
    m.event_loop().set_description(source, "http-connection");
    let connection = Connection::new(daemon.clone(), transport, source);
    m.http_server().connections.insert(id, connection);
}

fn enable_listeners<M: HttpHandler>(m: &mut M) {
    for id in m.http_server().listeners.clone() {
        let _ = m.event_loop().set_enabled(id, Enabled::On);
    }
}

fn dispatch_connection<M: HttpHandler>(m: &mut M, id: u64) {
    let Some(mut c) = m.http_server().connections.remove(&id) else {
        return;
    };
    for source in c.waiting.drain(..) {
        m.event_loop().remove(source);
    }

    let next = c.run(m);
    let r = match next {
        Next::Poll(events) => m.event_loop().set_io_events(c.source, events),
        Next::Wait { fd, events, until } => {
            let r = m.event_loop().set_io_events(c.source, 0);
            r.and_then(|()| wait_for_body(m.event_loop(), id, fd, events, until))
                .map(|w| c.waiting = w)
        }
        Next::Close => Err(Errno::ESHUTDOWN),
    };
    match r {
        Ok(()) => {
            m.http_server().connections.insert(id, c);
        }
        Err(_) => {
            m.event_loop().remove(c.source);
            c.close();
            enable_listeners(m);
        }
    }
}

fn wait_for_body<M: HttpHandler>(
    event_loop: &mut EventLoop<M>,
    id: u64,
    fd: RawFd,
    events: u32,
    until: Usec,
) -> Result<Vec<SourceId>> {
    let handler = Rc::new(move |m: &mut M, _, _| {
        dispatch_connection(m, id);
        Ok(())
    });
    let mut sources = vec![event_loop.add_io(fd, events, handler.clone())?];
    if until != USEC_INFINITY {
        match event_loop.add_time(libc::CLOCK_MONOTONIC, until, 0, handler) {
            Ok(t) => sources.push(t),
            Err(e) => {
                event_loop.remove(sources[0]);
                return Err(e);
            }
        }
    }
    Ok(sources)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    RequestLine,
    Headers,
    Body,
    /// What comes after a chunked body.
    Footers,
    /// The request is complete.
    Received,
    Reply,
    /// The reply is complete.
    Sent,
}

/// What a connection waits for.
enum Next {
    Poll(u32),
    Wait { fd: RawFd, events: u32, until: Usec },
    Close,
}

enum Step {
    Again,
    Read,
    Wait { fd: RawFd, events: u32, until: Usec },
    Close,
}

struct Reply {
    /// `None` when it has been sent, or there is none.
    body: Option<Body>,
    /// How much of the body was written.
    position: u64,
    chunked: bool,
    keep_alive: bool,
}

struct Connection<M: HttpHandler> {
    daemon: Rc<Daemon>,
    transport: Transport,
    source: SourceId,
    /// For a body that is not ready.
    waiting: Vec<SourceId>,

    state: State,
    input: Vec<u8>,
    output: Vec<u8>,

    empty_lines: u32,
    request: Option<Rc<Request>>,
    headers_size: usize,
    n_headers: usize,
    framing: Framing,
    /// Of the body, or of the chunk.
    remaining: u64,
    in_chunk: bool,
    context: Option<M::Context>,
    /// There may be something left of the request, thus it is the last one.
    discard: bool,

    reply: Option<Reply>,
}

const NO_BODY: Framing = Framing {
    length: BodyLength::Known(0),
    must_close: false,
};

impl<M: HttpHandler> Connection<M> {
    fn new(daemon: Rc<Daemon>, transport: Transport, source: SourceId) -> Self {
        Self {
            daemon,
            transport,
            source,
            waiting: Vec::new(),
            state: State::RequestLine,
            input: Vec::new(),
            output: Vec::new(),
            empty_lines: 0,
            request: None,
            headers_size: 0,
            n_headers: 0,
            framing: NO_BODY,
            remaining: 0,
            in_chunk: false,
            context: None,
            discard: false,
            reply: None,
        }
    }

    /// Prepares for the next request.
    fn reset(&mut self) {
        self.state = State::RequestLine;
        (self.empty_lines, self.headers_size, self.n_headers) = (0, 0, 0);
        (self.request, self.context, self.reply) = (None, None, None);
        (self.framing, self.remaining, self.in_chunk) = (NO_BODY, 0, false);
    }

    fn close(mut self) {
        self.context = None;
        self.reply = None;
        self.transport.shutdown();
    }

    /// Does what can be done without waiting.
    fn run(&mut self, m: &mut M) -> Next {
        let mut budget = IO_BUDGET;
        loop {
            if !self.output.is_empty() || !self.transport.flushed() {
                if budget == 0 {
                    return Next::Poll(libc::EPOLLOUT as u32);
                }
                budget -= 1;
                match self.transport.write(&mut self.output) {
                    Ok(Progress::Done) => {}
                    Ok(_) => return Next::Poll(self.transport.events(libc::EPOLLOUT as u32)),
                    Err(e) => {
                        log_debug!("Failed to send HTTP response: {e}");
                        return Next::Close;
                    }
                }
            }
            match self.step(m) {
                Step::Again => {}
                Step::Wait { fd, events, until } => return Next::Wait { fd, events, until },
                Step::Close => return Next::Close,
                Step::Read => {
                    if budget == 0 {
                        return Next::Poll(libc::EPOLLIN as u32);
                    }
                    budget -= 1;
                    match self.transport.read(&mut self.input) {
                        Ok(Progress::Done) => {}
                        Ok(Progress::Blocked) => {
                            return Next::Poll(self.transport.events(libc::EPOLLIN as u32));
                        }
                        Ok(Progress::End) => {
                            if self.state != State::RequestLine || !self.input.is_empty() {
                                mhd_log(
                                    "Connection was closed by remote side with incomplete request.",
                                );
                            }
                            return Next::Close;
                        }
                        Err(e) => {
                            if self.transport.is_handshaking() {
                                mhd_log(&format!(
                                    "Error: received handshake message out of context: {e}"
                                ));
                            } else if self.state != State::RequestLine {
                                mhd_log(&format!(
                                    "Connection socket is closed when reading request due to the error: {e}"
                                ));
                            }
                            return Next::Close;
                        }
                    }
                }
            }
        }
    }

    /// One transition of the state machine, `MHD_connection_handle_idle()`.
    fn step(&mut self, m: &mut M) -> Step {
        let r = match self.state {
            State::RequestLine => self.receive_request_line(),
            State::Headers => self.receive_headers(m),
            State::Body => self.receive_body(m),
            State::Footers => self.receive_footers(),
            State::Received => Ok(match self.call(m, &[]) {
                Action::Respond(r) => self.start_reply(r),
                // Nothing would ever happen again.
                Action::Continue | Action::Close => {
                    close_with("Application reported internal error, closing connection.")
                }
            }),
            State::Reply => Ok(self.send_body()),
            State::Sent => {
                if !self.reply.as_ref().is_some_and(|r| r.keep_alive) {
                    return Step::Close;
                }
                self.reset();
                Ok(Step::Again)
            }
        };
        r.unwrap_or_else(|e| self.refuse(e))
    }

    fn strict(&self) -> bool {
        self.daemon.options.strict
    }

    fn receive_request_line(&mut self) -> std::result::Result<Step, RequestError> {
        let limit = self.daemon.options.memory_limit;
        let lf = self
            .input
            .iter()
            .position(|c| *c == b'\n')
            .filter(|lf| *lf < limit);
        let Some(lf) = lf else {
            if self.input.len() < limit {
                return Ok(Step::Read);
            }
            let method = self.input.split(|c| *c == b' ').next().unwrap_or_default();
            return Err(if method_is_standard(method) {
                RequestError::Respond(414, REQUEST_TOO_BIG.into())
            } else {
                RequestError::Close(
                    "No space left in the read buffer when receiving the initial part of the request line.",
                )
            });
        };

        let empty = lf == 0 && !self.strict() || lf == 1 && self.input[0] == b'\r';
        if empty {
            self.input.drain(..=lf);
            self.empty_lines += 1;
            if self.empty_lines > if self.strict() { 1 } else { 1024 } {
                return Err(RequestError::Close(
                    "Too many meaningless extra empty lines received before the request",
                ));
            }
            return Ok(Step::Again);
        }

        let line: Vec<u8> = self.input.drain(..=lf).take(lf).collect();
        self.request = Some(Rc::new(parse_request_line(&line, self.strict(), limit)?));
        self.headers_size = 0;
        self.state = State::Headers;
        Ok(Step::Again)
    }

    /// How much of the memory for headers is in use, at the least.
    fn memory_used(&self) -> usize {
        let target = self.request.as_ref().map_or(0, |r| r.target_length);
        target + self.headers_size + self.n_headers * HEADER_OVERHEAD + self.input.len()
    }

    fn receive_headers(&mut self, m: &mut M) -> std::result::Result<Step, RequestError> {
        let before = self.input.len();
        let strict = self.strict();
        let line = next_header(&mut self.input, strict, false)?;
        self.headers_size += before - self.input.len();
        match line {
            HeaderLine::Header(h) => {
                self.n_headers += 1;
                if let Some(r) = self.request.as_mut().and_then(Rc::get_mut) {
                    r.add_header(h);
                }
                let used = self.memory_used() - self.input.len();
                if used > self.daemon.options.memory_limit {
                    Err(self.headers_too_big())
                } else {
                    Ok(Step::Again)
                }
            }
            HeaderLine::NeedMore if self.memory_used() > self.daemon.options.memory_limit => {
                Err(self.headers_too_big())
            }
            HeaderLine::NeedMore => Ok(Step::Read),
            HeaderLine::End => self.headers_received(m),
        }
    }

    fn headers_too_big(&self) -> RequestError {
        let target = self.request.as_ref().map_or(0, |r| r.target_length);
        RequestError::Respond(
            no_space_status(self.headers_size + self.input.len(), target),
            HEADER_TOO_BIG.into(),
        )
    }

    fn headers_received(&mut self, m: &mut M) -> std::result::Result<Step, RequestError> {
        let Some(request) = self.request.clone() else {
            return Ok(Step::Close);
        };
        self.framing = request.framing(self.strict())?;
        self.remaining = match self.framing.length {
            BodyLength::Known(n) => n,
            BodyLength::Chunked => 0,
        };

        match self.call(m, &[]) {
            Action::Continue => {}
            Action::Respond(r) => {
                // Before we have seen the body, which now will not be read.
                self.discard = true;
                return Ok(self.start_reply(r));
            }
            Action::Close => {
                return Ok(close_with(
                    "Application reported internal error, closing connection.",
                ));
            }
        }

        if self.framing.length == BodyLength::Known(0) {
            self.state = State::Received;
            return Ok(Step::Again);
        }
        self.state = State::Body;
        if request.expects_continue() && self.input.is_empty() {
            self.output
                .extend_from_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
        }
        Ok(Step::Again)
    }

    fn call(&mut self, m: &mut M, data: &[u8]) -> Action {
        let Some(request) = &self.request else {
            return Action::Close;
        };
        let peer = Peer {
            fd: self.transport.fd(),
            tls: self.daemon.options.tls.as_ref(),
            certificates: self.transport.peer_certificates(),
        };
        m.http_request(&peer, request, data, &mut self.context)
    }

    /// Hands `n` bytes of the input over.
    fn deliver(&mut self, m: &mut M, n: usize) -> Step {
        let data: Vec<u8> = self.input.drain(..n).collect();
        self.remaining -= n as u64;
        match self.call(m, &data) {
            Action::Continue => Step::Again,
            Action::Respond(_) | Action::Close => {
                close_with("Application reported internal error, closing connection.")
            }
        }
    }

    /// `process_request_body()`
    fn receive_body(&mut self, m: &mut M) -> std::result::Result<Step, RequestError> {
        let limit = self.daemon.options.memory_limit;
        if self.framing.length == BodyLength::Chunked && self.remaining == 0 {
            return self.receive_chunk_header(limit);
        }
        if self.remaining == 0 {
            self.state = State::Received;
            return Ok(Step::Again);
        }
        if self.input.is_empty() {
            return Ok(Step::Read);
        }
        let n =
            usize::try_from(self.remaining).map_or(self.input.len(), |r| r.min(self.input.len()));
        // What is compressed can only be decompressed in the pieces it was compressed in. libmicrohttpd does not
        // care, with the effect that large chunks sometimes fail.
        let encoded = self
            .request
            .as_ref()
            .is_some_and(|r| r.header("Content-Encoding").is_some());
        if encoded && (n as u64) < self.remaining && self.input.len() < limit {
            return Ok(Step::Read);
        }
        Ok(self.deliver(m, n))
    }

    fn receive_chunk_header(&mut self, limit: usize) -> std::result::Result<Step, RequestError> {
        let malformed = || Err(RequestError::Respond(400, CHUNKED_MALFORMED.into()));
        if self.in_chunk {
            // The end of the previous one
            return match self.input[..] {
                [b'\r', b'\n', ..] => {
                    self.input.drain(..2);
                    self.in_chunk = false;
                    Ok(Step::Again)
                }
                [] | [b'\r'] => Ok(Step::Read),
                _ => malformed(),
            };
        }

        let digits = self
            .input
            .iter()
            .take_while(|c| c.is_ascii_hexdigit())
            .count();
        let size = std::str::from_utf8(&self.input[..digits])
            .ok()
            .and_then(|d| u64::from_str_radix(d, 16).ok());
        if digits > 0 && size.is_none() {
            return Err(RequestError::Respond(413, CHUNK_TOO_LARGE.into()));
        }
        let rest = &self.input[digits..];
        let blank = rest
            .iter()
            .take_while(|c| matches!(c, b' ' | b'\t'))
            .count();
        let line = match (rest.get(blank), blank) {
            (None, _) => None,
            (Some(b';'), _) => rest
                .iter()
                .position(|c| matches!(c, b'\r' | b'\n'))
                .filter(|i| *i + 1 < rest.len() || rest[*i] == b'\n'),
            (Some(b'\r'), 0) if rest.len() < 2 => None,
            (Some(b'\r'), 0) => Some(0),
            _ => return malformed(),
        };
        let Some(line) = line else {
            if self.input.len() >= limit {
                return Err(RequestError::Respond(413, CHUNK_LINE_TOO_BIG.into()));
            }
            return Ok(Step::Read);
        };
        let (Some(size), true) = (size, rest[line..].starts_with(b"\r\n")) else {
            return malformed();
        };
        self.input.drain(..digits + line + 2);
        if size == 0 {
            self.state = State::Footers;
        } else {
            (self.remaining, self.in_chunk) = (size, true);
        }
        Ok(Step::Again)
    }

    fn receive_footers(&mut self) -> std::result::Result<Step, RequestError> {
        let before = self.input.len();
        let strict = self.strict();
        let line = next_header(&mut self.input, strict, true)?;
        self.headers_size += before - self.input.len();
        self.n_headers += 1;
        match line {
            HeaderLine::End => {
                self.state = State::Received;
                Ok(Step::Again)
            }
            _ if self.memory_used() > self.daemon.options.memory_limit => {
                Err(RequestError::Respond(431, FOOTER_TOO_BIG.into()))
            }
            HeaderLine::Header(_) => Ok(Step::Again),
            HeaderLine::NeedMore => {
                self.n_headers -= 1;
                Ok(Step::Read)
            }
        }
    }

    /// `transmit_error_response_len()`
    fn refuse(&mut self, e: RequestError) -> Step {
        let (status, page, location) = match e {
            RequestError::Close(message) => return close_with(message),
            RequestError::Respond(status, page) => (status, page, None),
            RequestError::Redirect(url) => (301, redirect_page(), Some(url)),
        };
        mhd_log(&format!(
            "Error processing request (HTTP response code is {status} ('{page}')). Closing connection."
        ));
        self.discard = true;
        self.start_reply(Response {
            status,
            headers: location.map(|l| ("Location", l)).into_iter().collect(),
            body: Body::Bytes(page.into_bytes()),
        })
    }

    /// `keepalive_possible()`
    fn keep_alive(&self) -> bool {
        // Without a request we could not make sense of it.
        let Some(r) = &self.request else { return false };
        !self.discard
            && !self.framing.must_close
            && !r.has_token("Connection", "close")
            && (r.version >= Version::Http11 || r.has_token("Connection", "Keep-Alive"))
    }

    /// `build_header_response()`
    fn start_reply(&mut self, response: Response) -> Step {
        let length = response.body.length();
        let http11 = self
            .request
            .as_ref()
            .is_some_and(|r| r.version >= Version::Http11);
        let chunked = length.is_none() && http11;
        let mut keep_alive = self.keep_alive();
        if length.is_none() && !chunked {
            // Closing the connection is how the client finds out about the end.
            keep_alive = false;
        }

        let mut head = format!(
            "HTTP/1.1 {} {}\r\n",
            response.status,
            reason_phrase(response.status)
        );
        head.push_str(&format!("Date: {}\r\n", http_date()));
        if !keep_alive {
            head.push_str("Connection: close\r\n");
        } else if !http11 {
            head.push_str("Connection: Keep-Alive\r\n");
        }
        for (name, value) in &response.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        if chunked {
            head.push_str("Transfer-Encoding: chunked\r\n");
        } else if let Some(length) = length {
            head.push_str(&format!("Content-Length: {length}\r\n"));
        }
        head.push_str("\r\n");
        self.output.extend_from_slice(head.as_bytes());

        let head_only = self.request.as_ref().is_some_and(|r| r.method == "HEAD");
        self.reply = Some(Reply {
            body: (!head_only && length != Some(0)).then_some(response.body),
            position: 0,
            chunked,
            keep_alive,
        });
        self.state = State::Reply;
        Step::Again
    }

    fn send_body(&mut self) -> Step {
        let Some(reply) = &mut self.reply else {
            return Step::Close;
        };
        while self.output.len() < OUTPUT_SIZE {
            let data = match &mut reply.body {
                None => {
                    self.state = State::Sent;
                    return Step::Again;
                }
                Some(Body::Bytes(_)) => {
                    if let Some(Body::Bytes(b)) = reply.body.take() {
                        self.output.extend_from_slice(&b);
                    }
                    continue;
                }
                Some(Body::File(f, size)) => {
                    let mut data = Vec::new();
                    let left = *size - reply.position;
                    if f.take(left.min(OUTPUT_SIZE as u64))
                        .read_to_end(&mut data)
                        .is_err()
                        || data.is_empty()
                    {
                        return close_with(
                            "Closing connection (application reported error generating data).",
                        );
                    }
                    reply.position += data.len() as u64;
                    if reply.position >= *size {
                        reply.body = None;
                    }
                    data
                }
                Some(Body::Reader(r)) => match r.read(OUTPUT_SIZE) {
                    Read::Data(d) => d,
                    Read::End => {
                        reply.body = None;
                        if reply.chunked {
                            self.output.extend_from_slice(b"0\r\n\r\n");
                        }
                        continue;
                    }
                    Read::Error => {
                        return close_with(
                            "Closing connection (application error generating response).",
                        );
                    }
                    // What we have goes out first.
                    Read::Wait { .. } if !self.output.is_empty() => return Step::Again,
                    Read::Wait { fd, events, until } => return Step::Wait { fd, events, until },
                },
            };
            if reply.chunked {
                self.output
                    .extend_from_slice(format!("{:X}\r\n", data.len()).as_bytes());
            }
            self.output.extend_from_slice(&data);
            if reply.chunked {
                self.output.extend_from_slice(b"\r\n");
            }
        }
        Step::Again
    }
}

/// `connection_close_error()`
fn close_with(message: &str) -> Step {
    mhd_log(message);
    Step::Close
}

fn http_date() -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let now = (now(libc::CLOCK_REALTIME) / USEC_PER_SEC) as libc::time_t;
    // SAFETY: a plain structure, for which all zeroes is a valid time.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call.
    unsafe { libc::gmtime_r(&raw const now, &raw mut tm) };
    format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
        DAYS[tm.tm_wday as usize % 7],
        tm.tm_mday,
        MONTHS[tm.tm_mon as usize % 12],
        tm.tm_year + 1900,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// `MHD_get_reason_phrase_for()`, for what our servers answer with.
fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        301 => "Moved Permanently",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        406 => "Not Acceptable",
        411 => "Length Required",
        413 => "Content Too Large",
        414 => "URI Too Long",
        415 => "Unsupported Media Type",
        417 => "Expectation Failed",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => "Non-Standard Status",
    }
}

#[cfg(test)]
#[path = "tests/http_server.rs"]
mod tests;
