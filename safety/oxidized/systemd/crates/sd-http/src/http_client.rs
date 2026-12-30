//! Requests over HTTP/1.1 or HTTP/2, one at a time on a connection. [`Client`] waits until the server has answered, like `curl_easy_perform()`,
//! which is what systemd-journal-upload and systemd-report want. The messages are curl's.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6, ToSocketAddrs};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, PoisonError};

use rustls::ClientConnection;
use rustls::pki_types::ServerName;
use sd_basic::env_util::secure_getenv;
use sd_basic::hexdecoct::base64mem;
use sd_basic::socket_address::Sockaddr;
use sd_basic::time::{USEC_INFINITY, USEC_PER_MSEC, USEC_PER_SEC, Usec, now, usec_add};
use sd_basic::{Errno, log_debug};

use crate::http_proxy::{Proxy, ProxyKind, detect_proxy};
use crate::http_socks;
use crate::http_transport::{Progress, Transport, TransportError};
use crate::http2;
use crate::tls::{KeyPairError, ServerCertificateError, client_config};
use crate::url_host;
use crate::wait::{Wait, block_on, hand_over, poll_fds, wait_for};
use crate::x509::TrustStore;

const CONNECT_TIMEOUT_USEC: Usec = 300 * USEC_PER_SEC;
/// When to try the next address as well
const NEXT_ADDRESS_USEC: Usec = 200 * USEC_PER_MSEC;
/// How long to wait for the server to agree to a body before it is sent anyway.
const EXPECT_100_TIMEOUT_USEC: Usec = USEC_PER_SEC;
/// Smaller bodies of a known length are sent right away.
const EXPECT_100_THRESHOLD: usize = 1024 * 1024;
/// How much the body may write at once, `CURL_CHUNKED_MAXLEN` without the overhead.
const CHUNK_SIZE: usize = 64 * 1024 - 12;
const RESPONSE_HEAD_MAX: usize = 300 * 1024;
/// One line of a head, its end included
const RESPONSE_LINE_MAX: usize = 100 * 1024 - 1;
const RESPONSE_HEADERS_MAX: usize = 5000;
/// One line after a body in chunks, without its last byte. As much as fits into curl's buffer for it.
const TRAILER_MAX: usize = 4094;
/// How many digits the length of a chunk may have.
const CHUNK_DIGITS_MAX: usize = 17;
/// More of an answer than this nobody wants to see.
const ANSWER_MAX: usize = 16 * 1024;
/// How much of what comes with a redirect is read, to use the connection again
const REDIRECT_BODY_MAX: u64 = 1024 * 1024;
/// When the other side does not say that it is done.
pub(crate) const TRUNCATED: &str =
    "OpenSSL SSL_read: error:0A000126:SSL routines::unexpected eof while reading, errno 0";
/// How often a request is sent again that nobody has looked at.
const RETRIES_MAX: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Url {
    pub tls: bool,
    /// Without brackets
    pub host: String,
    pub port: u16,
    pub target: String,
    pub credentials: Option<String>,
}

impl Url {
    /// Of an `http://` or `https://` URL.
    pub fn parse(url: &str) -> Result<Self, String> {
        let error = |what: &str| Err(format!("URL rejected: {what}"));
        // Some have one slash, or three.
        let (scheme, rest) = url.split_once(':').unwrap_or_default();
        let without = rest.trim_start_matches('/');
        let rest = match rest.len() - without.len() {
            0 => return error("Unsupported URL scheme"),
            1..=3 => without,
            _ => return error("Unsupported number of slashes following scheme"),
        };
        let tls = if scheme.eq_ignore_ascii_case("https") {
            true
        } else if scheme.eq_ignore_ascii_case("http") {
            false
        } else {
            return error("Unsupported URL scheme");
        };
        if url.bytes().any(|c| c < 0x20 || c == 0x7f) {
            return error("Malformed input to a URL function");
        }
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, target) = rest.split_at(end);
        let target = target.split('#').next().unwrap_or_default();
        let target = if target.starts_with('/') {
            target.to_owned()
        } else {
            format!("/{target}")
        };

        let (credentials, authority) = match authority.split_once('@') {
            Some(("", a)) => (None, a),
            Some((c, a)) => (Some(percent_decode(c)), a),
            None => (None, authority),
        };
        let (host, port) = url_host::split(authority).map_err(|e| format!("URL rejected: {e}"))?;
        Ok(Self {
            tls,
            host,
            port: port.unwrap_or(if tls { 443 } else { 80 }),
            target: target.replace(' ', "%20"),
            credentials,
        })
    }

    /// What a `Location:` of this one leads to, after RFC 3986, with the few liberties that curl takes.
    pub(crate) fn join(&self, location: &str) -> Result<Self, String> {
        let scheme = if self.tls { "https" } else { "http" };
        let has_scheme = location.split_once(':').is_some_and(|(s, _)| {
            s.starts_with(|c: char| c.is_ascii_alphabetic())
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"+-.".contains(&c))
        });
        let encoded = encode_location(location);
        if has_scheme {
            return Self::parse(&encoded).map(Self::with_clean_path);
        }
        if encoded.starts_with("//") {
            return Self::parse(&format!("{scheme}:{encoded}")).map(Self::with_clean_path);
        }
        let encoded = encoded.split('#').next().unwrap_or_default();
        let path = self.target.split('?').next().unwrap_or_default();
        let target = match encoded.chars().next() {
            None => self.target.clone(),
            Some('/') => encoded.to_owned(),
            Some('?') => format!("{path}{encoded}"),
            Some(_) => {
                let directory = path.rfind('/').map_or("/", |n| &path[..=n]);
                format!("{directory}{encoded}")
            }
        };
        let next = Self {
            target,
            // They belong to the server, whoever asks for the next one decides about them.
            credentials: None,
            ..self.clone()
        };
        Ok(next.with_clean_path())
    }

    /// Without dots
    pub(crate) fn with_clean_path(mut self) -> Self {
        let (path, query) = match self.target.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (self.target.as_str(), None),
        };
        let mut parts: Vec<&str> = Vec::new();
        let mut segments = path.split('/').skip(1).peekable();
        while let Some(segment) = segments.next() {
            let is_last = segments.peek().is_none();
            match segment.to_ascii_lowercase().replace("%2e", ".").as_str() {
                "." => {
                    if is_last {
                        parts.push("");
                    }
                }
                ".." => {
                    parts.pop();
                    if is_last {
                        parts.push("");
                    }
                }
                _ => parts.push(segment),
            }
        }
        let mut target = format!("/{}", parts.join("/"));
        if let Some(q) = query {
            target.push('?');
            target.push_str(q);
        }
        self.target = target;
        self
    }

    /// For messages
    pub(crate) fn without_credentials(&self) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        format!("{scheme}://{}{}", self.host_header(), self.target)
    }

    /// The value of the Host: header.
    pub(crate) fn host_header(&self) -> String {
        let host = self.host.split('%').next().unwrap_or_default();
        let host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.to_owned()
        };
        if self.port == if self.tls { 443 } else { 80 } {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }
}

/// `urlencode_str()`: what must not be in a request. Spaces are `+` in a query, and escapes are in upper case.
pub(crate) fn encode_location(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_query = false;
    let mut escape = 0;
    for (n, c) in s.bytes().enumerate() {
        in_query |= c == b'?';
        if c == b'%' && s.as_bytes()[n + 1..].len() >= 2 {
            let is_escape = s.as_bytes()[n + 1..n + 3].iter().all(u8::is_ascii_hexdigit);
            escape = if is_escape { 3 } else { 0 };
        }
        match c {
            b' ' if in_query => out.push('+'),
            0..=b' ' | 0x7f.. => {
                let _ = write!(out, "%{c:02X}");
            }
            c if escape > 0 => out.push(char::from(c.to_ascii_uppercase())),
            c => out.push(char::from(c)),
        }
        escape = u32::saturating_sub(escape, 1);
    }
    out
}

pub(crate) fn percent_decode_bytes(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = s.as_bytes();
    while let [c, tail @ ..] = rest {
        let hex = tail
            .get(..2)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(v) if *c == b'%' => {
                out.push(v);
                rest = &tail[2..];
            }
            _ => {
                out.push(*c);
                rest = tail;
            }
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    String::from_utf8_lossy(&percent_decode_bytes(s)).into_owned()
}

/// Files in PEM format, read when a connection is made.
#[derive(Clone, Debug, Default)]
pub struct TlsFiles {
    /// Key and certificate
    pub client: Option<(String, String)>,
    /// Whose certificates to accept, `None` for everybody's.
    pub trust: Option<String>,
}

pub struct ClientOptions {
    pub user_agent: String,
    pub tls: TlsFiles,
    /// For the whole request
    pub timeout: Usec,
}

/// What the body has to say when it is asked for more.
pub enum Upload {
    Data(Vec<u8>),
    /// The same, in several chunks.
    Chunks(Vec<Vec<u8>>),
    End,
    /// `CURL_READFUNC_ABORT`
    Abort,
}

#[derive(Debug, Default)]
pub struct Response {
    pub status: u16,
    pub(crate) headers: Vec<(String, String)>,
    /// The lines they came from
    pub lines: Vec<u8>,
    /// The beginning of what the server had to say.
    pub body: Vec<u8>,
}

impl Response {
    /// The first one of the name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Where the server sends us instead. Empty ones do not count.
    pub(crate) fn location(&self) -> Option<&str> {
        let l = self.header("Location").filter(|l| !l.is_empty());
        l.filter(|_| (300..400).contains(&self.status))
    }

    /// Whether there is no other request on this connection.
    fn closes(&self) -> bool {
        self.has_token("Connection", "close")
            || self.is_old() && !self.has_token("Connection", "keep-alive")
    }

    pub(crate) fn is_old(&self) -> bool {
        self.lines.starts_with(b"HTTP/1.0")
    }

    pub(crate) fn has_token(&self, name: &str, token: &str) -> bool {
        let mut headers = self
            .headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name));
        headers.any(|(_, v)| v.split(',').any(|t| t.trim().eq_ignore_ascii_case(token)))
    }

    /// Takes a piece of the body.
    pub(crate) fn keep(
        &mut self,
        write: &mut Option<WriteFunction<'_>>,
        data: &[u8],
    ) -> Result<(), String> {
        match write {
            Some(_) if data.is_empty() => {}
            Some(write) => {
                if !write(data) {
                    let n = data.len();
                    return Err(format!(
                        "Failure writing output to destination, passed {n} returned 0"
                    ));
                }
            }
            None => {
                let room = ANSWER_MAX.saturating_sub(self.body.len());
                self.body.extend_from_slice(&data[..data.len().min(room)]);
            }
        }
        Ok(())
    }
}

struct Connection {
    route: String,
    /// It speaks HTTP/1.0.
    old: bool,
    transport: Transport,
    /// If it speaks HTTP/2
    session: Option<http2::Session>,
}

impl Connection {
    /// Whether it is still open.
    fn is_usable(&mut self) -> bool {
        match &mut self.session {
            Some(s) => s.is_alive(&mut self.transport),
            // Closed in the meantime, or it said something we did not ask for.
            None => !poll_fds(&Wait {
                fds: vec![(self.transport.raw_fd(), libc::POLLIN)],
                until: 0,
            }),
        }
    }

    fn close(self) {
        match self.session {
            Some(s) => s.close(self.transport),
            None => self.transport.shutdown(),
        }
    }
}

/// Connections that nobody uses at the moment
#[derive(Default)]
pub(crate) struct Pool(RefCell<Vec<Connection>>);

impl Pool {
    const MAX: usize = 8;

    fn take(&self, route: &str) -> Option<Connection> {
        loop {
            let mut idle = self.0.borrow_mut();
            let n = idle.iter().position(|c| c.route == route)?;
            let mut c = idle.remove(n);
            if c.is_usable() {
                return Some(c);
            }
        }
    }

    fn put(&self, c: Connection) {
        let mut idle = self.0.borrow_mut();
        if idle.len() == Self::MAX {
            idle.remove(0).close();
        }
        idle.push(c);
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        for c in self.0.take() {
            c.close();
        }
    }
}

/// A server that we may still be connected to.
pub struct Client {
    options: ClientOptions,
    pool: Pool,
}

/// One request, whose body is a [`Body`].
pub(crate) struct Request<'a> {
    pub options: &'a ClientOptions,
    pub pool: &'a Pool,
    pub method: &'a str,
    pub url: &'a Url,
    /// Whole lines
    pub headers: &'a [String],
    /// A range of ports to connect from: the first, and how many. Any if it is 0.
    pub local_port: (u16, u16),
    /// Accept servers that the system trusts, whatever the options say.
    pub system_trust: bool,
}

pub(crate) enum Failure {
    Error(String),
    /// The server had closed the connection before we used it again.
    Stale,
    /// It does not know `Expect:`.
    ExpectationFailed,
    /// It does not want this with HTTP/2.
    Http1Required,
}

impl From<String> for Failure {
    fn from(s: String) -> Self {
        Self::Error(s)
    }
}

/// The body of a request.
pub(crate) enum Body<'a> {
    /// In chunks
    Upload(&'a mut dyn FnMut(usize) -> Upload),
    /// All of it, whose length the header tells, and what takes the answer
    Data(&'a [u8], WriteFunction<'a>),
    /// None
    Get(&'a dyn Receiver),
}

/// Takes an answer while it comes, without waiting for whoever looks at it. False says that it does not want more.
pub(crate) trait Receiver {
    /// What is in front of a body, line by line as it came, for each answer: also those that redirect or are preliminary.
    fn head(&self, status: u16, lines: &[u8]) -> bool;
    /// A line of a header that comes after the body.
    fn trailer(&self, status: u16, line: &[u8]) -> bool;
    fn data(&self, data: &[u8]) -> bool;
    /// Whether we are on the way to a server, which takes as long as it takes.
    fn connecting(&self, yes: bool);
    /// Somebody may want to do something with a new socket. Returns whether to wait for that.
    fn socket(&self, fd: RawFd) -> bool;
    /// Whether somebody has to look at it before there is more.
    fn is_full(&self) -> bool;
    /// Whether it goes where an answer sends it, and wants nothing else of that.
    fn follows(&self) -> bool;
    /// Whether some server on the way has answered with HTTP/1.0. That is how all of them are asked then.
    fn is_old(&self) -> bool;
}

const REFUSED: &str = "Failure writing output to destination, passed 0 returned 0";

/// Waits until the receiver has room again.
pub(crate) async fn make_room(body: &Body<'_>) -> Result<(), String> {
    if let Body::Get(receiver) = body
        && receiver.is_full()
    {
        hand_over().await;
        if !receiver.data(&[]) {
            return Err(REFUSED.into());
        }
    }
    Ok(())
}

enum LengthValue {
    Known(u64),
    /// As good as none
    TooLarge,
    Bad,
}

/// A length, which may be there several times.
fn content_length(value: &str) -> LengthValue {
    let mut first = None;
    for v in value.split(',').map(str::trim) {
        let digits = v.bytes().take_while(u8::is_ascii_digit).count();
        let length = v[..digits].parse::<i64>();
        if digits > 0 && length.is_err() {
            return LengthValue::TooLarge;
        }
        let Some(length) = length.ok().filter(|_| digits == v.len()) else {
            return LengthValue::Bad;
        };
        if *first.get_or_insert(length) != length {
            return LengthValue::Bad;
        }
    }
    LengthValue::Known(first.unwrap_or_default().unsigned_abs())
}

/// What of a header must not be there with several values
#[derive(Default)]
struct Unique {
    location: Option<String>,
    length: Option<u64>,
    is_chunked: bool,
}

/// `Curl_verify_header()`. Returns the line without its end.
fn check_bytes(line: &[u8]) -> Result<&[u8], String> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if line.contains(&0) {
        return Err("NUL byte in header".into());
    }
    if line.contains(&b'\r') {
        return Err("Carriage return found in header".into());
    }
    Ok(line)
}

const NO_COLON: &str = "Header without colon";

/// What is wrong with a line of a header, given those before it.
fn check_line(line: &[u8], has_body: bool, unique: &mut Unique) -> Result<(), String> {
    let line = String::from_utf8_lossy(check_bytes(line)?);
    if line.is_empty() {
        return Ok(());
    }
    let (name, value) = line.split_once(':').ok_or(NO_COLON)?;
    let value = value.trim();
    if name.eq_ignore_ascii_case("Content-Length") && has_body {
        let bad = || Err("Invalid Content-Length: value".to_owned());
        match content_length(value) {
            LengthValue::Bad => return bad(),
            LengthValue::TooLarge => {}
            LengthValue::Known(n) => {
                if *unique.length.get_or_insert(n) != n {
                    return bad();
                }
            }
        }
    }
    if name.eq_ignore_ascii_case("Transfer-Encoding") && has_body {
        for coding in value.split(',').map(str::trim).filter(|c| !c.is_empty()) {
            if unique.is_chunked && !coding.eq_ignore_ascii_case("chunked") {
                return Err(format!(
                    "A Transfer-Encoding ({coding}) was listed after chunked"
                ));
            }
            if coding.eq_ignore_ascii_case("chunked") {
                unique.is_chunked = true;
            } else if !coding.eq_ignore_ascii_case("identity") {
                return Err(format!("Unsolicited Transfer-Encoding ({coding}) found"));
            }
        }
    }
    if name.eq_ignore_ascii_case("Location") && !value.is_empty() {
        let first = unique.location.get_or_insert_with(|| value.to_owned());
        if first != value {
            return Err("Multiple Location headers".into());
        }
    }
    Ok(())
}

/// Passes on a head up to the first line that cannot be.
pub(crate) fn give_head(body: &Body<'_>, status: u16, lines: &[u8]) -> Result<(), String> {
    let has_body = !matches!(status, ..200 | 204 | 304);
    let mut unique = Unique::default();
    let mut good = 0;
    let mut r = Ok(());
    for (n, line) in lines.split_inclusive(|c| *c == b'\n').enumerate() {
        r = match n {
            0 => check_bytes(line).map(drop),
            _ => check_line(line, has_body, &mut unique),
        };
        if r.is_err() {
            break;
        }
        good += line.len();
    }
    match body {
        Body::Get(receiver) if !receiver.head(status, &lines[..good]) => Err(REFUSED.into()),
        _ => r,
    }
}

/// Gets the answer piece by piece, and returns whether it can take more. `CURLOPT_WRITEFUNCTION`
pub type WriteFunction<'a> = &'a mut dyn FnMut(&[u8]) -> bool;

/// How the answer ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Length {
    Known(u64),
    Chunked,
    UntilClose,
}

/// An address of a link has the link behind it, `%eth0` or `%25eth0`.
fn literal_address(host: &str, port: u16) -> Option<SocketAddr> {
    let Some((address, scope)) = host.split_once('%') else {
        return host.parse().ok().map(|a: IpAddr| (a, port).into());
    };
    let scope = scope.strip_prefix("25").unwrap_or(scope);
    let index = scope
        .parse()
        .or_else(|_e| nix::net::if_::if_nametoindex(scope))
        .ok()?;
    Some(SocketAddrV6::new(address.parse().ok()?, port, 0, index).into())
}

/// The addresses of a host. curl does not ask anybody about `localhost`.
pub(crate) async fn resolve(host: &str, port: u16, deadline: Usec) -> Option<Vec<SocketAddr>> {
    if let Some(a) = literal_address(host, port) {
        return Some(vec![a]);
    }
    let name = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    if name == "localhost" || name.ends_with(".localhost") {
        return Some(vec![
            (Ipv6Addr::LOCALHOST, port).into(),
            (Ipv4Addr::LOCALHOST, port).into(),
        ]);
    }
    // Nobody can interrupt this, so it gets a thread, as in curl.
    let (done, tell) = UnixStream::pair().ok()?;
    let result = Arc::new(Mutex::new(None));
    let (host, theirs) = (host.to_owned(), Arc::clone(&result));
    let ask = move || {
        let addresses = (host.as_str(), port).to_socket_addrs().ok();
        *theirs.lock().unwrap_or_else(PoisonError::into_inner) = addresses.map(Iterator::collect);
        drop(tell);
    };
    std::thread::Builder::new()
        .name("resolver".into())
        .spawn(ask)
        .ok()?;
    wait_for(vec![(done.as_raw_fd(), libc::POLLIN)], deadline).await;
    result.lock().unwrap_or_else(PoisonError::into_inner).take()
}

/// The certificates that this system trusts: where OpenSSL is told that they are, or where distributions have them. curl does not use those
/// for the server to check a proxy.
fn system_trust() -> TrustStore {
    const FILES: [&str; 4] = [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/ssl/ca-bundle.pem",
        "/etc/ssl/cert.pem",
    ];
    let pem = match secure_getenv("SSL_CERT_FILE") {
        Some(file) => std::fs::read(file).ok(),
        None => FILES.iter().find_map(|f| std::fs::read(f).ok()),
    };
    pem.and_then(|pem| TrustStore::from_pem(&pem))
        .unwrap_or_else(TrustStore::empty)
}

pub(crate) fn since_ms(start: Usec) -> Usec {
    now(libc::CLOCK_MONOTONIC).saturating_sub(start) / USEC_PER_MSEC
}

/// Whether there is anything to do before the deadline.
pub(crate) async fn poll(t: &Transport, events: i16, deadline: Usec) -> bool {
    wait_for(vec![(t.raw_fd(), events)], deadline).await
}

impl Client {
    pub fn new(options: ClientOptions) -> Self {
        Self {
            options,
            pool: Pool::default(),
        }
    }

    /// Sends a request with a body in chunks. `headers` are whole lines.
    pub fn post(
        &mut self,
        url: &str,
        headers: &[String],
        body: &mut dyn FnMut(usize) -> Upload,
    ) -> Result<Response, String> {
        self.perform(url, headers, &mut Body::Upload(body))
    }

    /// Sends a request with a body whose length is known, as `CURLOPT_POSTFIELDS` does. The body of the answer goes to
    /// `write` and is not in the response.
    pub fn post_data(
        &mut self,
        url: &str,
        headers: &[String],
        data: &[u8],
        write: WriteFunction<'_>,
    ) -> Result<Response, String> {
        let has_type = custom(headers, "Content-Type").is_some();
        let mut headers = headers.to_vec();
        headers.push(format!("Content-Length: {}", data.len()));
        if !has_type {
            headers.push("Content-Type: application/x-www-form-urlencoded".into());
        }
        self.perform(url, &headers, &mut Body::Data(data, write))
    }

    fn perform(
        &mut self,
        url: &str,
        headers: &[String],
        body: &mut Body<'_>,
    ) -> Result<Response, String> {
        let request = Request {
            options: &self.options,
            pool: &self.pool,
            method: "POST",
            url: &Url::parse(url)?,
            headers,
            local_port: (0, 0),
            system_trust: false,
        };
        block_on(request.perform(body))
    }
}

fn custom<'a>(headers: &'a [String], name: &str) -> Option<&'a str> {
    headers.iter().find_map(|h| {
        let (n, value) = h.split_once([':', ';'])?;
        n.trim().eq_ignore_ascii_case(name).then_some(value.trim())
    })
}

impl Request<'_> {
    pub(crate) async fn perform(&self, body: &mut Body<'_>) -> Result<Response, String> {
        let start = now(libc::CLOCK_MONOTONIC);
        let deadline = if self.options.timeout == USEC_INFINITY {
            USEC_INFINITY
        } else {
            usec_add(start, self.options.timeout)
        };
        let route = self.route()?;
        let mut expect = match (self.custom("Expect"), &body) {
            (Some(value), _) => value
                .split(',')
                .any(|v| v.trim().eq_ignore_ascii_case("100-continue")),
            (None, Body::Upload(_)) => true,
            (None, Body::Data(d, _)) => d.len() > EXPECT_100_THRESHOLD,
            (None, Body::Get(_)) => false,
        };
        let mut retries = 0;
        let mut http2 = true;
        loop {
            let reused = self.pool.take(&route);
            let is_reused = reused.is_some();
            let mut c = match reused {
                Some(c) => c,
                None => {
                    if let Body::Get(receiver) = body {
                        receiver.connecting(true);
                    }
                    let transport = self.connect(body, http2, start, deadline).await?;
                    if let Body::Get(receiver) = body {
                        receiver.connecting(false);
                    }
                    Connection {
                        route: route.clone(),
                        old: false,
                        session: transport.is_http2().then(http2::Session::new),
                        transport,
                    }
                }
            };
            let r = match &mut c.session {
                Some(s) => {
                    let request = self.request_http2();
                    s.perform(&mut c.transport, &request, is_reused, body, start, deadline)
                        .await
                }
                None => {
                    let old = c.old || matches!(body, Body::Get(receiver) if receiver.is_old());
                    let expect = expect && (!old || self.custom("Expect").is_some());
                    exchange(
                        &mut c.transport,
                        &self.request(expect, old)?,
                        expect,
                        is_reused,
                        body,
                        start,
                        deadline,
                    )
                    .await
                }
            };
            match r {
                Ok((response, keep)) => {
                    c.old |= response.is_old();
                    if keep {
                        self.pool.put(c);
                    } else {
                        c.close();
                    }
                    return Ok(response);
                }
                Err(Failure::Error(e)) => {
                    if c.session.is_some() {
                        c.close();
                    }
                    return Err(e);
                }
                Err(Failure::Stale) => {
                    if retries == RETRIES_MAX {
                        return Err(format!(
                            "Connection died, tried {RETRIES_MAX} times before giving up"
                        ));
                    }
                    retries += 1;
                    log_debug!("Connection died, retrying a fresh connect");
                    if c.session.is_some() {
                        c.close();
                    }
                }
                Err(Failure::ExpectationFailed) => expect = false,
                Err(Failure::Http1Required) => {
                    log_debug!("Downgrades to HTTP/1.1");
                    c.close();
                    http2 = false;
                }
            }
        }
    }

    /// The value that the caller has given a header, or nothing if he does not want it at all.
    fn custom(&self, name: &str) -> Option<&str> {
        custom(self.headers, name)
    }

    /// The whole line of the caller, whose colon can be a semicolon if there is no value.
    fn host_line(&self) -> Option<String> {
        let line = self.headers.iter().find(|h| {
            h.split_once([':', ';'])
                .is_some_and(|(n, _)| n.trim().eq_ignore_ascii_case("Host"))
        });
        match line.map(|l| l.split_at(4)) {
            None => Some(format!("Host: {}", self.url.host_header())),
            Some((_, ":")) => None,
            Some((_, value)) => Some(format!("Host:{}", &value[1..])),
        }
    }

    /// What every request says that it accepts, unless there is a header about that.
    fn accept(&self) -> Option<&'static str> {
        self.custom("Accept").is_none().then_some("*/*")
    }

    /// That of the caller comes before what is in the URL.
    fn authorization(&self) -> String {
        match self.custom("Authorization") {
            Some(_) => String::new(),
            None => authorization("Authorization", self.url),
        }
    }

    fn host(&self) -> String {
        let own = self.custom("Host").filter(|h| !h.is_empty());
        own.map_or_else(|| self.url.host_header(), str::to_owned)
    }

    /// The other headers of the caller. Those without a value only say that there shall be none, unless they end with a semicolon.
    fn others(&self) -> impl Iterator<Item = Cow<'_, str>> {
        let others = self.headers.iter().filter_map(|h| {
            let blank = h.strip_suffix(';');
            if let Some(name) = blank.filter(|n| !n.is_empty() && !n.contains([':', ';'])) {
                return Some((name, format!("{}:", name.trim()).into()));
            }
            let (name, value) = h.split_once(':')?;
            (!value.trim().is_empty()).then_some((name, Cow::from(h.as_str())))
        });
        others
            .filter(|(name, _)| !name.trim().eq_ignore_ascii_case("Host"))
            .map(|(_, line)| line)
    }

    /// What a connection has to have in common with this one to be used for it. A proxy that hands on requests does not care whose.
    fn route(&self) -> Result<String, String> {
        let proxy = detect_proxy(self.url)?;
        let to = |u: &Url| format!("{}:{} {}", u.host, u.port, u.tls);
        Ok(match proxy.filter(|p| p.speaks_http() && !self.url.tls) {
            Some(p) => format!("{:?} {} {:?}", p.kind, to(&p.url), p.url.credentials),
            None => to(self.url),
        })
    }

    /// The headers, with what has become of the request line.
    fn request_http2(&self) -> Vec<(String, String)> {
        // What is about the connection has no meaning here.
        const DROPPED: [&str; 8] = [
            "connection",
            "expect",
            "host",
            "http2-settings",
            "keep-alive",
            "proxy-connection",
            "transfer-encoding",
            "upgrade",
        ];
        let line = |l: &str| {
            let (name, value) = l.split_once(':')?;
            Some((name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        };
        let mut request: Vec<(String, String)> = [
            (":method", self.method),
            (":scheme", "https"),
            (":authority", &self.host()),
            (":path", &self.url.target),
        ]
        .map(|(n, v)| (n.to_owned(), v.to_owned()))
        .into();
        request.extend(line(&self.authorization()));
        request.push(("user-agent".into(), self.options.user_agent.clone()));
        request.extend(self.accept().map(|a| ("accept".into(), a.into())));
        let headers = self.others().filter_map(|h| line(&h));
        request.extend(headers.filter(|(n, _)| !DROPPED.contains(&n.as_str())));
        request
    }

    /// `old` is for a server that has answered with HTTP/1.0 before.
    fn request(&self, expect: bool, old: bool) -> Result<String, String> {
        let url = self.url;
        // Through a tunnel the server does not have to know about the proxy.
        let proxy = if url.tls { None } else { detect_proxy(url)? };
        let proxy = proxy.filter(Proxy::speaks_http);
        let origin = if proxy.is_some() {
            format!("http://{}", url.host_header())
        } else {
            String::new()
        };
        let version = if old { "1.0" } else { "1.1" };
        let mut r = format!("{} {origin}{} HTTP/{version}\r\n", self.method, url.target);
        if let Some(host) = self.host_line() {
            let _ = write!(r, "{host}\r\n");
        }
        if let Some(p) = &proxy {
            r.push_str(&authorization("Proxy-Authorization", &p.url));
        }
        r.push_str(&self.authorization());
        if self.custom("User-Agent").is_none() {
            let _ = write!(r, "User-Agent: {}\r\n", self.options.user_agent);
        }
        if let Some(a) = self.accept() {
            let _ = write!(r, "Accept: {a}\r\n");
        }
        if proxy.is_some() && self.custom("Proxy-Connection").is_none() {
            r.push_str("Proxy-Connection: Keep-Alive\r\n");
        }
        for h in self.others() {
            let _ = write!(r, "{h}\r\n");
        }
        if expect && self.custom("Expect").is_none() {
            r.push_str("Expect: 100-continue\r\n");
        }
        r.push_str("\r\n");
        Ok(r)
    }

    async fn connect(
        &self,
        body: &Body<'_>,
        http2: bool,
        start: Usec,
        deadline: Usec,
    ) -> Result<Transport, String> {
        let url = self.url;
        let proxy = detect_proxy(url)?;
        let connect_deadline = deadline.min(usec_add(start, CONNECT_TIMEOUT_USEC));
        let socket = self
            .connect_socket(body, proxy.as_ref(), start, connect_deadline)
            .await?;
        let mut transport = Transport::new(socket);
        if let Some(p) = &proxy {
            if p.kind == ProxyKind::Https {
                let trust = Some(system_trust());
                let tls = tls_connection(&p.url, &TlsFiles::default(), trust, false)?;
                transport = Transport::client(transport, tls);
                handshake(&mut transport, &p.url, start, connect_deadline).await?;
            }
            http_socks::connect_through(&mut transport, p, url, start, connect_deadline).await?;
            if url.tls && p.speaks_http() {
                self.tunnel(&mut transport, &p.url, start, connect_deadline)
                    .await?;
            }
        }
        if url.tls {
            let trust =
                match &self.options.tls.trust {
                    _ if self.system_trust => Some(system_trust()),
                    None => None,
                    Some(file) => {
                        let store = std::fs::read(file)
                            .ok()
                            .and_then(|pem| TrustStore::from_pem(&pem));
                        Some(store.ok_or_else(|| {
                            format!("error adding trust anchors from file: {file}")
                        })?)
                    }
                };
            let tls = tls_connection(url, &self.options.tls, trust, http2)?;
            transport = Transport::client(transport, tls);
            handshake(&mut transport, url, start, connect_deadline).await?;
        }
        Ok(transport)
    }

    /// Connects to the proxy, or to the server without one.
    async fn connect_socket(
        &self,
        body: &Body<'_>,
        proxy: Option<&Proxy>,
        start: Usec,
        connect_deadline: Usec,
    ) -> Result<OwnedFd, String> {
        let url = self.url;
        let first = proxy.map_or(url, |p| &p.url);
        let addresses: Vec<Sockaddr> = match proxy.and_then(|p| p.path.as_ref()) {
            Some(path) => vec![Sockaddr::Unix(path.clone().into_bytes())],
            None => resolve(&first.host, first.port, connect_deadline)
                .await
                .ok_or_else(|| {
                    let what = if proxy.is_some() { "proxy" } else { "host" };
                    format!("Could not resolve {what}: {}", first.host)
                })?
                .into_iter()
                .map(|a| match a {
                    SocketAddr::V4(a) => Sockaddr::Inet(a),
                    SocketAddr::V6(a) => Sockaddr::Inet6(a),
                })
                .collect(),
        };
        let mut attempts = Attempts {
            next: by_turns(addresses).into_iter(),
            pending: Vec::new(),
            local_port: self.local_port,
            timed_out: false,
            error: None,
        };
        if let Some(socket) = attempts.connect(body, connect_deadline).await? {
            log_debug!("Established connection to {}", first.host);
            return Ok(socket);
        }
        if now(libc::CLOCK_MONOTONIC) >= connect_deadline {
            return Err(format!(
                "Connection timed out after {} milliseconds",
                since_ms(start)
            ));
        }
        if let Some(e) = attempts.error {
            return Err(e);
        }
        let over = proxy
            .map(|p| format!("over proxy {} ", p.name()))
            .unwrap_or_default();
        // A proxy that takes the request itself is as good as the server.
        let to = proxy
            .filter(|p| p.speaks_http() && !url.tls)
            .map_or(url, |p| &p.url);
        Err(format!(
            "Failed to connect to {}:{} {over}after {} ms: {}",
            to.host,
            to.port,
            since_ms(start),
            if attempts.timed_out {
                "Timeout was reached"
            } else {
                "Could not connect to server"
            }
        ))
    }

    /// Has the proxy connect us to the server.
    async fn tunnel(
        &self,
        t: &mut Transport,
        proxy: &Url,
        start: Usec,
        deadline: Usec,
    ) -> Result<(), String> {
        let url = self.url;
        let host = if url.host.contains(':') {
            format!("[{}]", url.host)
        } else {
            url.host.clone()
        };
        let origin = format!("{host}:{}", url.port);
        let request = format!(
            "CONNECT {origin} HTTP/1.1\r\nHost: {origin}\r\n{}User-Agent: {}\r\nProxy-Connection: Keep-Alive\r\n\r\n",
            authorization("Proxy-Authorization", proxy),
            self.options.user_agent
        );
        let (mut output, mut input) = (request.into_bytes(), Vec::new());
        let mut headers = HeaderSize::default();
        loop {
            let failed = |e: TransportError| format!("Recv failure: {e}");
            let events = match t.write(&mut output).map_err(failed)? {
                Progress::Blocked => libc::EPOLLIN | libc::EPOLLOUT,
                _ => libc::EPOLLIN,
            };
            match t.read(&mut input).map_err(failed)? {
                Progress::End => return Err("Proxy CONNECT aborted".into()),
                Progress::Done => {}
                Progress::Blocked => {
                    if !poll(t, t.events(events as u32) as i16, deadline).await {
                        return Err(format!(
                            "Proxy CONNECT aborted due to timeout after {} ms",
                            since_ms(start)
                        ));
                    }
                }
            }
            match parse_head(&mut input, &mut headers)? {
                None => {}
                Some(r) if r.status < 200 => {}
                Some(r) if r.status < 300 => return Ok(()),
                Some(r) => return Err(format!("CONNECT tunnel failed, response {}", r.status)),
            }
        }
    }
}

/// IPv6 and IPv4 take turns, in the order that the resolver has chosen.
fn by_turns(addresses: Vec<Sockaddr>) -> Vec<Sockaddr> {
    let is_6 = |a: &Sockaddr| matches!(a, Sockaddr::Inet6(_));
    let first = addresses.first().is_some_and(is_6);
    let (first, second): (Vec<_>, Vec<_>) = addresses.into_iter().partition(|a| is_6(a) == first);
    let (mut first, mut second) = (first.into_iter(), second.into_iter());
    let mut out = Vec::with_capacity(first.len() + second.len());
    loop {
        let pair = [first.next(), second.next()];
        if pair.iter().all(Option::is_none) {
            return out;
        }
        out.extend(pair.into_iter().flatten());
    }
}

/// Connecting to one of several addresses (RFC 8305): whoever does not answer at once gets competition.
struct Attempts {
    next: std::vec::IntoIter<Sockaddr>,
    pending: Vec<OwnedFd>,
    local_port: (u16, u16),
    /// The kernel has given up on one of them.
    timed_out: bool,
    /// What went wrong before we could try to connect at all
    error: Option<String>,
}

impl Attempts {
    /// `None` if nobody is there, or not in time.
    async fn connect(
        &mut self,
        body: &Body<'_>,
        deadline: Usec,
    ) -> Result<Option<OwnedFd>, String> {
        let mut next_at = 0;
        loop {
            let t = now(libc::CLOCK_MONOTONIC);
            if t >= deadline {
                return Ok(None);
            }
            if (self.pending.is_empty() || t >= next_at)
                && let Some(address) = self.next.next()
            {
                next_at = usec_add(t, NEXT_ADDRESS_USEC);
                match self.start(&address, body).await? {
                    Some(socket) => return Ok(Some(socket)),
                    None => continue,
                }
            }
            if self.pending.is_empty() {
                return Ok(None);
            }
            let until = if self.next.len() == 0 {
                deadline
            } else {
                deadline.min(next_at)
            };
            let fd = |s: &OwnedFd| (s.as_raw_fd(), libc::POLLOUT);
            wait_for(self.pending.iter().map(fd).collect(), until).await;
            let is_done = |s: &OwnedFd| {
                poll_fds(&Wait {
                    fds: vec![fd(s)],
                    until: 0,
                })
            };
            while let Some(n) = self.pending.iter().position(is_done) {
                let socket = self.pending.remove(n);
                match nix::sys::socket::getsockopt(&socket, nix::sys::socket::sockopt::SocketError)
                {
                    Ok(0) => return Ok(Some(socket)),
                    Ok(e) => {
                        let e = Errno::from_raw(e);
                        self.timed_out |= e == Errno::ETIMEDOUT;
                        log_debug!("connect failed: {}", e.desc());
                    }
                    Err(e) => return Err(format!("Recv failure: {}", e.desc())),
                }
                next_at = 0;
            }
        }
    }

    /// Returns the socket if it is connected already.
    async fn start(
        &mut self,
        address: &Sockaddr,
        body: &Body<'_>,
    ) -> Result<Option<OwnedFd>, String> {
        let family = match address {
            Sockaddr::Inet(_) => libc::AF_INET,
            Sockaddr::Inet6(_) => libc::AF_INET6,
            _ => libc::AF_UNIX,
        };
        let type_ = libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
        // SAFETY: only takes numbers.
        let fd = match Errno::result(unsafe { libc::socket(family, type_, 0) }) {
            Ok(fd) => fd,
            Err(e) => {
                log_debug!("Failed to create a socket: {}", e.desc());
                return Ok(None);
            }
        };
        // SAFETY: the new descriptor is owned by nobody else.
        let socket = unsafe { OwnedFd::from_raw_fd(fd) };
        let _ = nix::sys::socket::setsockopt(&socket, nix::sys::socket::sockopt::TcpNoDelay, &true);
        let _ = nix::sys::socket::setsockopt(&socket, nix::sys::socket::sockopt::KeepAlive, &true);
        if let Body::Get(receiver) = body
            && receiver.socket(fd)
        {
            hand_over().await;
            if !receiver.data(&[]) {
                return Err("operation aborted by callback".into());
            }
        }
        if let Err(e) = bind_local(&socket, family, self.local_port) {
            self.error = Some(format!(
                "bind failed with errno {}: {}",
                e as i32,
                sd_basic::errno::strerror(e)
            ));
            return Ok(None);
        }
        let raw = address.to_raw();
        // SAFETY: the address goes with its size.
        match Errno::result(unsafe { libc::connect(fd, raw.as_ptr(), raw.len()) }) {
            Ok(_) => return Ok(Some(socket)),
            Err(Errno::EINPROGRESS) => self.pending.push(socket),
            Err(e) => log_debug!("connect failed: {}", e.desc()),
        }
        Ok(None)
    }
}

/// To the first port of the range that is free
fn bind_local(socket: &OwnedFd, family: i32, (first, n): (u16, u16)) -> Result<(), Errno> {
    let ports = first..=first.saturating_add(n.saturating_sub(1));
    let any: IpAddr = match family {
        libc::AF_INET => Ipv4Addr::UNSPECIFIED.into(),
        libc::AF_INET6 => Ipv6Addr::UNSPECIFIED.into(),
        _ => return Ok(()),
    };
    if first == 0 {
        return Ok(());
    }
    let mut r = Ok(());
    for port in ports {
        let address = match any {
            IpAddr::V4(a) => Sockaddr::Inet(std::net::SocketAddrV4::new(a, port)),
            IpAddr::V6(a) => Sockaddr::Inet6(SocketAddrV6::new(a, port, 0, 0)),
        };
        r = sd_basic::socket_address::bind(socket.as_fd(), &address);
        if r.is_ok() {
            break;
        }
    }
    r
}

/// `files` only matter for the certificate of the client.
fn tls_connection(
    url: &Url,
    files: &TlsFiles,
    trust: Option<TrustStore>,
    http2: bool,
) -> Result<ClientConnection, String> {
    let (key, certificate) = files.client.clone().unwrap_or_default();
    let bad_certificate = |e: &str| {
        format!(
            "could not load PEM client certificate from {certificate}, OpenSSL error {e}, (no key found, wrong \
             passphrase, or wrong file format?)"
        )
    };
    let bad_key = || format!("unable to set private key file: '{key}' type PEM");
    let files = match &files.client {
        None => None,
        Some((key, certificate)) => {
            let certificate = std::fs::read(certificate).map_err(|e| {
                let code = 0x8000_0000 | e.raw_os_error().unwrap_or(0) as u32;
                bad_certificate(&format!(
                    "error:{code:08X}:system library::{}",
                    io_error(&e)
                ))
            })?;
            Some((std::fs::read(key).ok().ok_or(bad_key())?, certificate))
        }
    };
    let config = client_config(
        &url.host,
        files.as_ref().map(|(k, c)| (&k[..], &c[..])),
        trust,
        http2,
    );
    let config = config.map_err(|e| match e {
        KeyPairError::BadCertificate => {
            bad_certificate("error:0480006C:PEM routines::no start line")
        }
        KeyPairError::BadKey => bad_key(),
        KeyPairError::ShortKey => bad_certificate("error:0A00018F:SSL routines::ee key too small"),
        KeyPairError::WeakDigest => bad_certificate("error:0A00018E:SSL routines::ca md too weak"),
        KeyPairError::Mismatch => e.to_string(),
    })?;
    // What is not a valid name is not sent. The certificate is compared with the real one.
    let (config, name) = match ServerName::try_from(url.host.clone()) {
        Ok(name) => (config, name),
        Err(_) => {
            let mut config = (*config).clone();
            config.enable_sni = false;
            let any = std::net::IpAddr::from([0, 0, 0, 0]);
            (Arc::new(config), ServerName::IpAddress(any.into()))
        }
    };
    ClientConnection::new(config, name).map_err(|e| format!("TLS connect error: {e}"))
}

/// Waits until the handshake with `url` is over.
async fn handshake(
    t: &mut Transport,
    url: &Url,
    start: Usec,
    deadline: Usec,
) -> Result<(), String> {
    loop {
        match t.handshake() {
            Ok(Progress::Done) => return Ok(()),
            Ok(Progress::Blocked) => {
                if !poll(t, t.events(libc::EPOLLIN as u32) as i16, deadline).await {
                    return Err(format!(
                        "SSL connection timed out after {} milliseconds",
                        since_ms(start)
                    ));
                }
            }
            Ok(Progress::End) => return Err(tls_syscall_error(url)),
            Err(e) => return Err(tls_error(&e, url)),
        }
    }
}

/// The header for the credentials that the URL has, if any.
fn authorization(name: &str, url: &Url) -> String {
    match &url.credentials {
        Some(c) if c.contains(':') => format!("{name}: Basic {}\r\n", base64mem(c)),
        Some(c) => format!("{name}: Basic {}\r\n", base64mem(format!("{c}:"))),
        None => String::new(),
    }
}

fn tls_syscall_error(url: &Url) -> String {
    format!(
        "OpenSSL SSL_connect: SSL_ERROR_SYSCALL in connection to {}:{} ",
        url.host, url.port
    )
}

fn tls_error(e: &TransportError, url: &Url) -> String {
    match e {
        TransportError::Io(e) => {
            format!(
                "OpenSSL SSL_connect: {} in connection to {}:{} ",
                io_error(e),
                url.host,
                url.port
            )
        }
        TransportError::Tls(rustls::Error::Other(e)) => {
            match e.0.downcast_ref::<ServerCertificateError>() {
                Some(e) => e.to_string(),
                None => format!("TLS connect error: {}", e.0),
            }
        }
        TransportError::Tls(e) => format!("TLS connect error: {e}"),
    }
}

fn io_error(e: &io::Error) -> String {
    sd_basic::errno::strerror(sd_basic::errno::errno_of(e))
}

/// How much there is of the headers of all answers to one request, the preliminary ones and the trailers among them. A server that
/// never comes to an end would keep us busy otherwise.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct HeaderSize {
    bytes: usize,
    count: usize,
    /// How much of an incomplete head was there last time.
    seen: usize,
}

impl HeaderSize {
    /// `n` bytes more, the end of the line included.
    pub(crate) fn add_line(&mut self, n: usize) -> Result<(), String> {
        Self::check_line(n)?;
        self.bytes = self.bytes.saturating_add(n);
        if self.bytes <= RESPONSE_HEAD_MAX {
            return Ok(());
        }
        Err(format!(
            "Too large response headers: {} > {RESPONSE_HEAD_MAX}",
            self.bytes
        ))
    }

    /// The same for one that is not complete.
    fn check_line(n: usize) -> Result<(), String> {
        if n <= RESPONSE_LINE_MAX {
            return Ok(());
        }
        Err(format!(
            "A response header is longer than {RESPONSE_LINE_MAX}"
        ))
    }

    pub(crate) fn add_header(&mut self, n: usize) -> Result<(), String> {
        self.count += 1;
        if self.count > RESPONSE_HEADERS_MAX {
            return Err(format!(
                "Too many response headers, {RESPONSE_HEADERS_MAX} is max"
            ));
        }
        self.add_line(n)
    }
}

/// The length of the lines before the one that is not complete, and before all that it belongs to.
fn complete_lines(head: &[u8]) -> usize {
    let line = |end: usize| {
        let lf = head[..end].iter().rposition(|c| *c == b'\n');
        lf.map_or(0, |i| i + 1)
    };
    let mut n = line(head.len());
    while n > 0 && matches!(head.get(n), Some(b' ' | b'\t')) {
        match line(n - 1) {
            0 => break,
            before => n = before,
        }
    }
    n
}

/// Lines that begin with a space belong to the one before them.
fn unfold(head: &[u8]) -> Vec<u8> {
    let is_blank = |c: &u8| matches!(c, b' ' | b'\t');
    let mut out: Vec<u8> = Vec::with_capacity(head.len());
    for (n, line) in head.split_inclusive(|c| *c == b'\n').enumerate() {
        if n < 2 || !line.first().is_some_and(is_blank) {
            out.extend_from_slice(line);
            continue;
        }
        while out
            .last()
            .is_some_and(|c| is_blank(c) || matches!(c, b'\r' | b'\n'))
        {
            out.pop();
        }
        out.push(b' ');
        let start = line.iter().position(|c| !is_blank(c)).unwrap_or(line.len());
        out.extend_from_slice(&line[start..]);
    }
    out
}

fn parse_status(line: &[u8]) -> Result<u16, String> {
    let line = line.trim_ascii_start();
    let code = |s: &[u8]| {
        let digits = s
            .first_chunk::<3>()
            .filter(|d| d.iter().all(u8::is_ascii_digit))?;
        Some(digits.iter().fold(0, |n, d| n * 10 + u16::from(d - b'0')))
    };
    let status = match line {
        [b'H', b'T', b'T', b'P', b'/', b'1', rest @ ..] => match rest {
            [b'.', b'0' | b'1', b' ' | b'\t', rest @ ..] => code(rest),
            _ => None,
        }
        .ok_or("Unsupported HTTP/1 subversion in response")?,
        [
            b'H',
            b'T',
            b'T',
            b'P',
            b'/',
            b'2' | b'3',
            b' ' | b'\t',
            rest @ ..,
        ] => code(rest).ok_or("Received HTTP/0.9 when not allowed")?,
        _ => return Err("Unsupported HTTP version in response".into()),
    };
    if status < 100 {
        return Err("Unsupported response code in HTTP response".into());
    }
    Ok(status)
}

/// Takes one head of an answer off the input, `None` if it is not complete.
fn parse_head(input: &mut Vec<u8>, size: &mut HeaderSize) -> Result<Option<Response>, String> {
    let prefix = &input[..input.len().min(5)];
    if !b"HTTP/".starts_with(prefix) {
        return Err("Received HTTP/0.9 when not allowed".into());
    }
    let new = &input[size.seen.min(input.len())..];
    size.seen = input.len();
    // Nothing to look at, which matters if it comes byte by byte.
    if !new.contains(&b'\n') && input.len() <= RESPONSE_LINE_MAX {
        return Ok(None);
    }
    let mut end = 0;
    // Only counts once the head is complete.
    let mut new_size = *size;
    let end = loop {
        let Some(lf) = input[end..].iter().position(|c| *c == b'\n') else {
            HeaderSize::check_line(input.len() - end)?;
            return Ok(None);
        };
        let line = &input[end..end + lf];
        let is_first = end == 0;
        end += lf + 1;
        let is_last = matches!(line, b"" | b"\r");
        if is_first || is_last {
            new_size.add_line(lf + 1)?;
        } else {
            new_size.add_header(lf + 1)?;
        }
        if is_last {
            break end;
        }
    };
    *size = HeaderSize {
        seen: 0,
        ..new_size
    };
    let raw: Vec<u8> = input.drain(..end).collect();
    let raw = unfold(&raw);
    let status = parse_status(raw.split(|c| *c == b'\n').next().unwrap_or_default())?;
    let head = String::from_utf8_lossy(&raw);
    let mut lines = head.lines();
    lines.next();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
        .collect();
    Ok(Some(Response {
        status,
        headers,
        body: Vec::new(),
        lines: raw,
    }))
}

/// Where we are in a body that comes in chunks.
#[derive(Debug)]
enum Chunk {
    /// In the number at the beginning
    Length(String),
    /// How long the rest of the line is until now, which nobody wants to know. Then comes a chunk of that length.
    Extension(usize, u64),
    /// Left of the chunk
    Data(u64),
    /// The end of the line after it
    DataEnd,
    /// In a line after the last chunk
    Trailer(Vec<u8>),
}

/// The body of the answer.
struct Answer {
    length: Length,
    received: u64,
    chunk: Chunk,
    /// The trailers count as well.
    headers: HeaderSize,
    trailers: Vec<Vec<u8>>,
    complete: bool,
}

impl Answer {
    fn new(r: &Response) -> Result<Self, String> {
        let length = if matches!(r.status, 204 | 304) {
            Length::Known(0)
        } else if r.has_token("Transfer-Encoding", "chunked") {
            Length::Chunked
        } else {
            let mut length = Length::UntilClose;
            for (_, n) in r
                .headers
                .iter()
                .filter(|(n, _)| n.eq_ignore_ascii_case("Content-Length"))
            {
                match content_length(n) {
                    LengthValue::Known(n) => length = Length::Known(n),
                    LengthValue::TooLarge => {}
                    LengthValue::Bad => return Err("Invalid Content-Length: value".into()),
                }
            }
            length
        };
        Ok(Self {
            length,
            received: 0,
            chunk: Chunk::Length(String::new()),
            headers: HeaderSize::default(),
            trailers: Vec::new(),
            complete: false,
        })
    }

    fn keep(
        &mut self,
        r: &mut Response,
        write: &mut Option<WriteFunction<'_>>,
        data: &[u8],
    ) -> Result<(), String> {
        self.received += data.len() as u64;
        r.keep(write, data)
    }

    /// Consumes the input, returns whether that was the end.
    fn parse(
        &mut self,
        r: &mut Response,
        write: &mut Option<WriteFunction<'_>>,
        input: &mut Vec<u8>,
    ) -> Result<bool, String> {
        if self.complete {
            return Ok(true);
        }
        match self.length {
            Length::UntilClose => {
                self.keep(r, write, &std::mem::take(input))?;
            }
            Length::Known(n) => {
                let left = usize::try_from(n - self.received).unwrap_or(usize::MAX);
                let data: Vec<u8> = input.drain(..left.min(input.len())).collect();
                self.keep(r, write, &data)?;
                self.complete = self.received == n;
            }
            Length::Chunked => {
                let data = std::mem::take(input);
                let used = self.parse_chunks(r, write, &data)?;
                input.extend_from_slice(&data[used..]);
            }
        }
        Ok(self.complete)
    }

    /// Returns how much of the data belongs to the body: everything unless it ends there.
    fn parse_chunks(
        &mut self,
        r: &mut Response,
        write: &mut Option<WriteFunction<'_>>,
        data: &[u8],
    ) -> Result<usize, String> {
        let malformed = || Err("Malformed encoding found in chunked-encoding".to_owned());
        let mut i = 0;
        while let Some(c) = data.get(i) {
            i += 1;
            match &mut self.chunk {
                Chunk::Length(digits) if c.is_ascii_hexdigit() => {
                    if digits.len() == CHUNK_DIGITS_MAX {
                        return Err(format!("chunk hex-length longer than {CHUNK_DIGITS_MAX}"));
                    }
                    digits.push(char::from(*c));
                }
                Chunk::Length(digits) if digits.is_empty() => {
                    return Err(format!("chunk hex-length char not a hex digit: 0x{c:x}"));
                }
                Chunk::Length(digits) => {
                    let n = i64::from_str_radix(digits, 16);
                    let n = n.map_err(|_e| format!("invalid chunk size: '{digits}'"))?;
                    self.chunk = Chunk::Extension(0, n.unsigned_abs());
                    i -= 1;
                }
                Chunk::Extension(_, 0) if *c == b'\n' => self.chunk = Chunk::Trailer(Vec::new()),
                Chunk::Extension(_, n) if *c == b'\n' => self.chunk = Chunk::Data(*n),
                Chunk::Extension(skipped, _) => {
                    *skipped += 1;
                    if *skipped > RESPONSE_HEAD_MAX {
                        return Err("Too long line in chunked-encoding".into());
                    }
                }
                Chunk::Data(left) => {
                    let rest = &data[i - 1..];
                    let n = usize::try_from(*left).map_or(rest.len(), |n| n.min(rest.len()));
                    *left -= n as u64;
                    if *left == 0 {
                        self.chunk = Chunk::DataEnd;
                    }
                    self.keep(r, write, &rest[..n])?;
                    i += n - 1;
                }
                Chunk::DataEnd => match c {
                    b'\n' => self.chunk = Chunk::Length(String::new()),
                    b'\r' => {}
                    _ => return malformed(),
                },
                Chunk::Trailer(line) if *c == b'\n' => {
                    let line = std::mem::take(line);
                    if matches!(line[..], [] | [b'\r']) {
                        self.complete = true;
                        break;
                    }
                    self.headers.add_header(line.len() + 1)?;
                    let line = check_bytes(&line)?;
                    if !line.contains(&b':') {
                        return Err(NO_COLON.into());
                    }
                    self.trailers.push([line, b"\r\n"].concat());
                }
                Chunk::Trailer(line) => {
                    if line.ends_with(b"\r") {
                        return malformed();
                    }
                    line.push(*c);
                    if line.len() > TRAILER_MAX {
                        return Err("Out of memory in chunked-encoding".into());
                    }
                }
            }
        }
        Ok(i)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sending {
    /// Until then the server may say whether it wants the body.
    Waiting(Usec),
    Body,
    Done,
}

/// One request and its answer, and whether the connection can be used again.
#[expect(
    clippy::too_many_lines,
    reason = "one loop, whose arms share their state"
)]
async fn exchange(
    t: &mut Transport,
    request: &str,
    expect: bool,
    reused: bool,
    body: &mut Body<'_>,
    start: Usec,
    deadline: Usec,
) -> Result<(Response, bool), Failure> {
    let mut output = request.as_bytes().to_vec();
    // One is sent after the other, so that a chunk that fits into a TLS record gets one of its own.
    let mut chunks = VecDeque::new();
    let mut input = Vec::new();
    let mut sending = if expect {
        Sending::Waiting(usec_add(
            now(libc::CLOCK_MONOTONIC),
            EXPECT_100_TIMEOUT_USEC,
        ))
    } else {
        Sending::Body
    };
    let mut response: Option<(Response, Answer)> = None;
    let mut headers = HeaderSize::default();
    let mut early = false;
    let mut anything = false;
    let mut body_used = false;
    let mut send_error = None;
    // The request will not be complete.
    let mut broken = false;
    let is_taken = !matches!(body, Body::Upload(_));

    loop {
        if let Sending::Waiting(until) = sending
            && now(libc::CLOCK_MONOTONIC) >= until
        {
            log_debug!("Done waiting for 100-continue");
            sending = Sending::Body;
        }
        if sending == Sending::Body && !matches!(body, Body::Upload(_)) {
            if let Body::Data(data, _) = body {
                // Can be sent again on another connection, hence `body_used` stays as it is.
                output.extend_from_slice(data);
            }
            sending = Sending::Done;
        }
        if sending == Sending::Body
            && output.is_empty()
            && t.flushed()
            && let Body::Upload(body) = body
        {
            body_used = true;
            if chunks.is_empty() {
                match body(CHUNK_SIZE) {
                    Upload::Data(d) => chunks.push_back(d),
                    Upload::Chunks(c) => chunks.extend(c),
                    Upload::End => {}
                    Upload::Abort => {
                        return Err(Failure::Error("operation aborted by callback".into()));
                    }
                }
            }
            match chunks.pop_front() {
                Some(d) => {
                    output.extend_from_slice(format!("{:x}\r\n", d.len()).as_bytes());
                    output.extend_from_slice(&d);
                    output.extend_from_slice(b"\r\n");
                }
                None => {
                    output.extend_from_slice(b"0\r\n\r\n");
                    sending = Sending::Done;
                }
            }
        }

        if !output.is_empty() || !t.flushed() {
            match t.write(&mut output) {
                Ok(_) => {}
                // The answer may tell why.
                Err(e) if send_error.is_none() => {
                    output.clear();
                    sending = Sending::Done;
                    send_error = Some(match &e {
                        TransportError::Io(e) => format!("Send failure: {}", io_error(e)),
                        TransportError::Tls(e) => format!("TLS connect error: {e}"),
                    });
                }
                Err(_) => {}
            }
        }

        // The answer can be complete before the request is.
        if response.as_ref().is_some_and(|(_, a)| a.complete)
            && sending == Sending::Done
            && output.is_empty()
            && t.flushed()
        {
            let r = response.map(|(r, _)| r).unwrap_or_default();
            let keep = send_error.is_none() && input.is_empty() && !r.closes();
            return Ok((r, keep));
        }

        if now(libc::CLOCK_MONOTONIC) >= deadline {
            let (received, length) = match &response {
                Some((_, a)) => (a.received, a.length),
                None => (0, Length::UntilClose),
            };
            let length = if let Length::Known(n) = length {
                Some(n)
            } else {
                None
            };
            return Err(Failure::Error(timed_out(start, received, length)));
        }

        let end = match t.read(&mut input) {
            Ok(Progress::Done) => false,
            Ok(Progress::End) => true,
            Ok(Progress::Blocked) => {
                let idle = sending != Sending::Body || !output.is_empty() || !t.flushed();
                if idle {
                    if send_error.is_some() && !anything && reused && !body_used {
                        return Err(Failure::Stale);
                    }
                    let wanted = if output.is_empty() {
                        libc::EPOLLIN
                    } else {
                        libc::EPOLLIN | libc::EPOLLOUT
                    };
                    let until = if let Sending::Waiting(u) = sending {
                        u.min(deadline)
                    } else {
                        deadline
                    };
                    poll(t, t.events(wanted as u32) as i16, until).await;
                }
                continue;
            }
            Err(e) => {
                if !anything && reused && !body_used {
                    return Err(Failure::Stale);
                }
                return Err(Failure::Error(
                    send_error.unwrap_or_else(|| receive_error(&e)),
                ));
            }
        };
        anything |= !input.is_empty();

        if response.is_none() {
            while !input.is_empty() {
                let head = parse_head(&mut input, &mut headers).map_err(|e| {
                    // It has spoken HTTP before.
                    if (early || reused) && e.starts_with("Received HTTP/0.9") {
                        "Invalid status line".into()
                    } else {
                        e
                    }
                })?;
                match head {
                    None => break,
                    Some(r) if r.status == 101 => {
                        give_head(body, r.status, &r.lines)?;
                        return Err(Failure::Error(
                            "unexpected 101 response while not upgrading".into(),
                        ));
                    }
                    Some(r) if r.status < 200 => {
                        give_head(body, r.status, &r.lines)?;
                        early = true;
                        if r.status == 100 && matches!(sending, Sending::Waiting(_)) {
                            sending = Sending::Body;
                        }
                    }
                    Some(r) => {
                        if r.status == 417 && matches!(sending, Sending::Waiting(_)) {
                            return Err(Failure::ExpectationFailed);
                        }
                        give_head(body, r.status, &r.lines)?;
                        let mut answer = Answer::new(&r)?;
                        answer.headers = headers;
                        if r.status >= 300 && sending != Sending::Done {
                            log_debug!("HTTP error before end of send, stop sending");
                        } else if matches!(sending, Sending::Waiting(_)) {
                            sending = Sending::Body;
                        }
                        response = Some((r, answer));
                        break;
                    }
                }
            }
        }
        if let Some((r, answer)) = &mut response {
            let follow =
                matches!(body, Body::Get(receiver) if receiver.follows()) && r.location().is_some();
            if follow && (r.closes() || answer.length == Length::UntilClose) {
                // The connection is of no use any more. Some servers do not even close it.
                return Ok((response.map(|(r, _)| r).unwrap_or_default(), false));
            }
            let mut give = |d: &[u8]| match body {
                Body::Get(receiver) => follow || receiver.data(d),
                Body::Data(_, write) => write(d),
                Body::Upload(_) => true,
            };
            let mut write: Option<WriteFunction<'_>> = is_taken.then_some(&mut give);
            // Somebody else may have cut it off, if the server does not say that it is done.
            answer.complete |= answer.parse(r, &mut write, &mut input)?
                || end && answer.length == Length::UntilClose && !t.is_truncated();
            for line in answer.trailers.drain(..) {
                if let Body::Get(receiver) = body
                    && !receiver.trailer(r.status, &line)
                {
                    return Err(Failure::Error(REFUSED.into()));
                }
            }
            if r.status >= 300 && (sending != Sending::Done || !output.is_empty()) {
                // Whatever is left of the request, nobody wants it.
                output.clear();
                sending = Sending::Done;
                broken = true;
            }
            if answer.complete && (end || broken) {
                return Ok((response.map(|(r, _)| r).unwrap_or_default(), false));
            }
            if follow && answer.received > REDIRECT_BODY_MAX {
                return Ok((response.map(|(r, _)| r).unwrap_or_default(), false));
            }
        }
        make_room(body).await?;
        let complete = complete_lines(&input);
        if end && response.is_none() && complete > 0 && !t.is_truncated() {
            // Whoever gets the lines gets those that have come. An answer it is not.
            input.truncate(complete);
            input.extend_from_slice(b"\r\n");
            headers = HeaderSize::default();
            if let Some(r) = parse_head(&mut input, &mut headers)? {
                give_head(body, r.status, &r.lines[..r.lines.len() - 2])?;
                if r.status >= 200
                    && let Length::Known(n @ 1..) = Answer::new(&r)?.length
                {
                    return Err(Failure::Error(format!(
                        "end of response with {n} bytes missing"
                    )));
                }
            }
        }
        if end {
            return Err(match &response {
                None if !anything && reused && !body_used => Failure::Stale,
                _ if t.is_truncated() => {
                    Failure::Error(send_error.unwrap_or_else(|| TRUNCATED.into()))
                }
                None => {
                    Failure::Error(send_error.unwrap_or_else(|| "Empty reply from server".into()))
                }
                Some((_, a)) => Failure::Error(match a.length {
                    Length::Known(n) => {
                        format!("end of response with {} bytes missing", n - a.received)
                    }
                    _ => "transfer closed with outstanding read data remaining".into(),
                }),
            });
        }
    }
}

pub(crate) fn receive_error(e: &TransportError) -> String {
    match e {
        TransportError::Io(e) => format!("Recv failure: {}", io_error(e)),
        // For example the alert of a server that does not like our certificate.
        TransportError::Tls(e) => format!("OpenSSL SSL_read: {e}"),
    }
}

pub(crate) fn timed_out(start: Usec, received: u64, length: Option<u64>) -> String {
    let elapsed = since_ms(start);
    let of = length.map(|n| format!("out of {n} ")).unwrap_or_default();
    format!("Operation timed out after {elapsed} milliseconds with {received} {of}bytes received")
}

#[cfg(test)]
#[path = "tests/http_client.rs"]
mod tests;
