//! What systemd-journal-upload uses of libcurl: one POST at a time, with a body that is made up on the way. Like
//! `curl_easy_perform()` it waits until the server has answered. The messages are curl's.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;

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
use crate::x509::TrustStore;

const CONNECT_TIMEOUT_USEC: Usec = 300 * USEC_PER_SEC;
/// How long to wait for the server to agree to a body before it is sent anyway.
const EXPECT_100_TIMEOUT_USEC: Usec = USEC_PER_SEC;
/// Smaller bodies of a known length are sent right away.
const EXPECT_100_THRESHOLD: usize = 1024 * 1024;
/// How much the body may write at once, `CURL_CHUNKED_MAXLEN` without the overhead.
const CHUNK_SIZE: usize = 64 * 1024 - 12;
const RESPONSE_HEAD_MAX: usize = 300 * 1024;
const RESPONSE_HEADERS_MAX: usize = 5000;
/// One line after a body in chunks, without its last byte. As much as fits into curl's buffer for it.
const TRAILER_MAX: usize = 4094;
/// How many digits the length of a chunk may have.
const CHUNK_DIGITS_MAX: usize = 17;
/// More of an answer than this nobody wants to see.
const ANSWER_MAX: usize = 16 * 1024;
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
        let (tls, rest) = match (url.strip_prefix("https://"), url.strip_prefix("http://")) {
            (Some(rest), _) => (true, rest),
            (_, Some(rest)) => (false, rest),
            _ => return error("Unsupported URL scheme"),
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

        let (credentials, authority) = match authority.rsplit_once('@') {
            Some((c, a)) => (Some(percent_decode(c)), a),
            None => (None, authority),
        };
        let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
            let Some((host, port)) = rest.split_once(']') else {
                return error("Bad IPv6 address");
            };
            if host
                .split('%')
                .next()
                .is_none_or(|a| a.parse::<std::net::Ipv6Addr>().is_err())
            {
                return error("Bad IPv6 address");
            }
            (
                host,
                port.strip_prefix(':')
                    .or(if port.is_empty() { Some("") } else { None }),
            )
        } else {
            match authority.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority, Some("")),
            }
        };
        let port = match port {
            Some("") => Some(if tls { 443 } else { 80 }),
            Some(p) if p.bytes().all(|c| c.is_ascii_digit()) => p.parse().ok(),
            _ => None,
        };
        let Some(port) = port else {
            return error("Port number was not a decimal number between 0 and 65535");
        };
        if host.is_empty() {
            return error("No host present");
        }
        if host.contains([
            ' ', '\\', '<', '>', '"', '`', '{', '}', '|', '^', '*', '!', '$', '&', '\'', '(', ')',
            ',', ';', '=', '+',
        ]) {
            return error("Bad hostname");
        }
        Ok(Self {
            tls,
            host: host.into(),
            port,
            target: target.replace(' ', "%20"),
            credentials,
        })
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

fn percent_decode(s: &str) -> String {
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
    String::from_utf8_lossy(&out).into_owned()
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

    fn has_token(&self, name: &str, token: &str) -> bool {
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
    url: Url,
    transport: Transport,
    /// If it speaks HTTP/2
    session: Option<http2::Session>,
}

impl Connection {
    /// Whether it leads to `url` and is still open.
    fn is_usable(&mut self, url: &Url) -> bool {
        self.url.host == url.host
            && self.url.port == url.port
            && self.url.tls == url.tls
            && match &mut self.session {
                Some(s) => s.is_alive(&mut self.transport),
                // Closed in the meantime, or it said something we did not ask for.
                None => !poll(&self.transport, libc::POLLIN, 0),
            }
    }

    fn close(self) {
        match self.session {
            Some(s) => s.close(self.transport),
            None => self.transport.shutdown(),
        }
    }
}

/// A server that we may still be connected to.
pub struct Client {
    options: ClientOptions,
    connection: Option<Connection>,
}

impl Drop for Client {
    fn drop(&mut self) {
        if let Some(c) = self.connection.take() {
            c.close();
        }
    }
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

/// The addresses of a host. curl does not ask anybody about `localhost`.
pub(crate) fn resolve(host: &str, port: u16) -> Option<Vec<SocketAddr>> {
    let name = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    if name == "localhost" || name.ends_with(".localhost") {
        return Some(vec![
            (Ipv6Addr::LOCALHOST, port).into(),
            (Ipv4Addr::LOCALHOST, port).into(),
        ]);
    }
    // This may take longer than the timeout, there is no way to interrupt it.
    (host, port).to_socket_addrs().ok().map(Iterator::collect)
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
pub(crate) fn poll(t: &Transport, events: i16, deadline: Usec) -> bool {
    poll_fd(t.raw_fd(), events, deadline)
}

fn poll_fd(fd: RawFd, events: i16, deadline: Usec) -> bool {
    let mut fd = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    let left = deadline.saturating_sub(now(libc::CLOCK_MONOTONIC));
    let timeout = if deadline == USEC_INFINITY {
        -1
    } else {
        left.div_ceil(USEC_PER_MSEC).min(i32::MAX as u64) as i32
    };
    // SAFETY: one valid structure.
    unsafe { libc::poll(&raw mut fd, 1, timeout) != 0 }
}

impl Client {
    pub fn new(options: ClientOptions) -> Self {
        Self {
            options,
            connection: None,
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
        let mut headers = headers.to_vec();
        headers.push(format!("Content-Length: {}", data.len()));
        self.perform(url, &headers, &mut Body::Data(data, write))
    }

    fn perform(
        &mut self,
        url: &str,
        headers: &[String],
        body: &mut Body<'_>,
    ) -> Result<Response, String> {
        let start = now(libc::CLOCK_MONOTONIC);
        let deadline = if self.options.timeout == USEC_INFINITY {
            USEC_INFINITY
        } else {
            usec_add(start, self.options.timeout)
        };
        let url = Url::parse(url)?;
        let mut expect = match body {
            Body::Upload(_) => true,
            Body::Data(d, _) => d.len() > EXPECT_100_THRESHOLD,
        };
        let mut retries = 0;
        let mut http2 = true;
        loop {
            let mut reused = self.connection.take();
            reused = reused.and_then(|mut c| c.is_usable(&url).then_some(c));
            let is_reused = reused.is_some();
            let mut c = match reused {
                Some(c) => c,
                None => {
                    let transport = self.connect(&url, http2, start, deadline)?;
                    Connection {
                        url: url.clone(),
                        session: transport.is_http2().then(http2::Session::new),
                        transport,
                    }
                }
            };
            let r = match &mut c.session {
                Some(s) => {
                    let request = self.request_http2(&url, headers);
                    s.exchange(&mut c.transport, &request, is_reused, body, start, deadline)
                }
                None => exchange(
                    &mut c.transport,
                    &self.request(&url, headers, expect)?,
                    expect,
                    is_reused,
                    body,
                    start,
                    deadline,
                ),
            };
            match r {
                Ok((response, keep)) => {
                    if keep {
                        self.connection = Some(c);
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

    /// The headers, with what has become of the request line.
    fn request_http2(&self, url: &Url, headers: &[String]) -> Vec<(String, String)> {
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
            (":method", "POST"),
            (":scheme", "https"),
            (":authority", &url.host_header()),
            (":path", &url.target),
        ]
        .map(|(n, v)| (n.to_owned(), v.to_owned()))
        .into();
        request.extend(line(&authorization("Authorization", url)));
        request.push(("user-agent".into(), self.options.user_agent.clone()));
        let headers = headers.iter().filter_map(|h| line(h));
        request.extend(headers.filter(|(n, _)| !DROPPED.contains(&n.as_str())));
        request
    }

    fn request(&self, url: &Url, headers: &[String], expect: bool) -> Result<String, String> {
        // Through a tunnel the server does not have to know about the proxy.
        let proxy = if url.tls { None } else { detect_proxy(url)? };
        let proxy = proxy.filter(Proxy::speaks_http);
        let origin = if proxy.is_some() {
            format!("http://{}", url.host_header())
        } else {
            String::new()
        };
        let mut r = format!(
            "POST {origin}{} HTTP/1.1\r\nHost: {}\r\n",
            url.target,
            url.host_header()
        );
        if let Some(p) = &proxy {
            r.push_str(&authorization("Proxy-Authorization", &p.url));
        }
        r.push_str(&authorization("Authorization", url));
        let _ = write!(r, "User-Agent: {}\r\n", self.options.user_agent);
        if proxy.is_some() {
            r.push_str("Proxy-Connection: Keep-Alive\r\n");
        }
        for h in headers {
            let _ = write!(r, "{h}\r\n");
        }
        r.push_str(if expect {
            "Expect: 100-continue\r\n\r\n"
        } else {
            "\r\n"
        });
        Ok(r)
    }

    fn connect(
        &self,
        url: &Url,
        http2: bool,
        start: Usec,
        deadline: Usec,
    ) -> Result<Transport, String> {
        let proxy = detect_proxy(url)?;
        let connect_deadline = deadline.min(usec_add(start, CONNECT_TIMEOUT_USEC));
        let socket = Self::connect_socket(url, proxy.as_ref(), start, connect_deadline)?;
        let mut transport = Transport::new(socket);
        if let Some(p) = &proxy {
            if p.kind == ProxyKind::Https {
                let trust = Some(system_trust());
                let tls = tls_connection(&p.url, &TlsFiles::default(), trust, false)?;
                transport = Transport::client(transport, tls);
                handshake(&mut transport, &p.url, start, connect_deadline)?;
            }
            http_socks::connect(&mut transport, p, url, start, connect_deadline)?;
            if url.tls && p.speaks_http() {
                self.tunnel(&mut transport, &p.url, url, start, connect_deadline)?;
            }
        }
        if url.tls {
            let trust =
                match &self.options.tls.trust {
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
            handshake(&mut transport, url, start, connect_deadline)?;
        }
        Ok(transport)
    }

    /// Connects to the proxy, or to the server without one.
    fn connect_socket(
        url: &Url,
        proxy: Option<&Proxy>,
        start: Usec,
        connect_deadline: Usec,
    ) -> Result<OwnedFd, String> {
        let first = proxy.map_or(url, |p| &p.url);
        let addresses: Vec<Sockaddr> = match proxy.and_then(|p| p.path.as_ref()) {
            Some(path) => vec![Sockaddr::Unix(path.clone().into_bytes())],
            None => resolve(&first.host, first.port)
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
        let mut socket = Err(Errno::ENOENT);
        for (i, address) in addresses.iter().enumerate() {
            let t = now(libc::CLOCK_MONOTONIC);
            let share = connect_deadline.saturating_sub(t) / (addresses.len() - i) as u64;
            socket = connect_address(address, t + share);
            match &socket {
                Ok(_) => {
                    log_debug!("Established connection to {}", first.host);
                    break;
                }
                Err(e) => log_debug!("connect to {} failed: {}", first.host, e.desc()),
            }
        }
        socket.ok().ok_or({
            if now(libc::CLOCK_MONOTONIC) >= connect_deadline {
                format!(
                    "Connection timed out after {} milliseconds",
                    since_ms(start)
                )
            } else {
                let over = proxy
                    .map(|p| format!("over proxy {} ", p.name()))
                    .unwrap_or_default();
                // A proxy that takes the request itself is as good as the server.
                let to = proxy
                    .filter(|p| p.speaks_http() && !url.tls)
                    .map_or(url, |p| &p.url);
                format!(
                    "Failed to connect to {}:{} {over}after {} ms: Could not connect to server",
                    to.host,
                    to.port,
                    since_ms(start)
                )
            }
        })
    }

    /// Has the proxy connect us to the server.
    fn tunnel(
        &self,
        t: &mut Transport,
        proxy: &Url,
        url: &Url,
        start: Usec,
        deadline: Usec,
    ) -> Result<(), String> {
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
                    if !poll(t, t.events(events as u32) as i16, deadline) {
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
fn handshake(t: &mut Transport, url: &Url, start: Usec, deadline: Usec) -> Result<(), String> {
    loop {
        match t.handshake() {
            Ok(Progress::Done) => return Ok(()),
            Ok(Progress::Blocked) => {
                if !poll(t, t.events(libc::EPOLLIN as u32) as i16, deadline) {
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

fn connect_address(address: &Sockaddr, deadline: Usec) -> Result<OwnedFd, Errno> {
    let family = match address {
        Sockaddr::Inet(_) => libc::AF_INET,
        Sockaddr::Inet6(_) => libc::AF_INET6,
        _ => libc::AF_UNIX,
    };
    let raw = address.to_raw();
    let type_ = libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC;
    // SAFETY: only takes numbers.
    let fd = Errno::result(unsafe { libc::socket(family, type_, 0) })?;
    // SAFETY: the new descriptor is owned by nobody else.
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: the address goes with its size.
    let r = unsafe { libc::connect(socket.as_raw_fd(), raw.as_ptr(), raw.len()) };
    let r = Errno::result(r);
    let _ = nix::sys::socket::setsockopt(&socket, nix::sys::socket::sockopt::TcpNoDelay, &true);
    let _ = nix::sys::socket::setsockopt(&socket, nix::sys::socket::sockopt::KeepAlive, &true);
    match r {
        Ok(_) => return Ok(socket),
        Err(Errno::EINPROGRESS) => {}
        Err(e) => return Err(e),
    }
    if !poll_fd(socket.as_raw_fd(), libc::POLLOUT, deadline) {
        return Err(Errno::ETIMEDOUT);
    }
    match nix::sys::socket::getsockopt(&socket, nix::sys::socket::sockopt::SocketError)? {
        0 => Ok(socket),
        e => Err(Errno::from_raw(e)),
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
        self.bytes = self.bytes.saturating_add(n);
        if self.bytes <= RESPONSE_HEAD_MAX {
            return Ok(());
        }
        Err(format!(
            "Too large response headers: {} > {RESPONSE_HEAD_MAX}",
            self.bytes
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

/// Takes one head of an answer off the input, `None` if it is not complete.
fn parse_head(input: &mut Vec<u8>, size: &mut HeaderSize) -> Result<Option<Response>, String> {
    let prefix = &input[..input.len().min(5)];
    if !b"HTTP/".starts_with(prefix) {
        return Err("Received HTTP/0.9 when not allowed".into());
    }
    let new = &input[size.seen.min(input.len())..];
    size.seen = input.len();
    // Nothing to look at, which matters if it comes byte by byte.
    if !new.contains(&b'\n') && size.bytes + input.len() <= RESPONSE_HEAD_MAX {
        return Ok(None);
    }
    let mut end = 0;
    // Only counts once the head is complete.
    let mut new_size = *size;
    let end = loop {
        let Some(lf) = input[end..].iter().position(|c| *c == b'\n') else {
            new_size.add_line(input.len() - end)?;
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
    let head: Vec<u8> = input.drain(..end).collect();
    let head = String::from_utf8_lossy(&head);
    let mut lines = head.lines();
    let status = lines.next().unwrap_or_default().split_whitespace().nth(1);
    let Some(status) = status.filter(|s| s.len() == 3).and_then(|s| s.parse().ok()) else {
        return Err("Unsupported HTTP/1 subversion in response".into());
    };
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
        .collect();
    Ok(Some(Response {
        status,
        headers,
        body: Vec::new(),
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
    complete: bool,
}

impl Answer {
    fn new(r: &Response) -> Result<Self, String> {
        let length = if matches!(r.status, 204 | 304) {
            Length::Known(0)
        } else if r.has_token("Transfer-Encoding", "chunked") {
            Length::Chunked
        } else if let Some(n) = r.header("Content-Length") {
            Length::Known(n.parse().ok().ok_or("Invalid Content-Length: value")?)
        } else {
            Length::UntilClose
        };
        Ok(Self {
            length,
            received: 0,
            chunk: Chunk::Length(String::new()),
            headers: HeaderSize::default(),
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
fn exchange(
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
    let mut anything = false;
    let mut body_used = false;
    let mut send_error = None;
    // The request will not be complete.
    let mut broken = false;

    loop {
        if let Sending::Waiting(until) = sending
            && now(libc::CLOCK_MONOTONIC) >= until
        {
            log_debug!("Done waiting for 100-continue");
            sending = Sending::Body;
        }
        if sending == Sending::Body
            && let Body::Data(data, _) = body
        {
            // Can be sent again on another connection, hence `body_used` stays as it is.
            output.extend_from_slice(data);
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
            let keep =
                send_error.is_none() && input.is_empty() && !r.has_token("Connection", "close");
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
                    poll(t, t.events(wanted as u32) as i16, until);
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
                match parse_head(&mut input, &mut headers)? {
                    None => break,
                    Some(r) if r.status == 101 => {
                        return Err(Failure::Error(
                            "unexpected 101 response while not upgrading".into(),
                        ));
                    }
                    Some(r) if r.status < 200 => {
                        if r.status == 100 && matches!(sending, Sending::Waiting(_)) {
                            sending = Sending::Body;
                        }
                    }
                    Some(r) => {
                        if r.status == 417 && matches!(sending, Sending::Waiting(_)) {
                            return Err(Failure::ExpectationFailed);
                        }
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
            let mut write: Option<WriteFunction<'_>> = match body {
                Body::Data(_, write) => Some(write),
                Body::Upload(_) => None,
            };
            // Somebody else may have cut it off, if the server does not say that it is done.
            answer.complete |= answer.parse(r, &mut write, &mut input)?
                || end && answer.length == Length::UntilClose && !t.is_truncated();
            if r.status >= 300 && (sending != Sending::Done || !output.is_empty()) {
                // Whatever is left of the request, nobody wants it.
                output.clear();
                sending = Sending::Done;
                broken = true;
            }
            if answer.complete && (end || broken) {
                return Ok((response.map(|(r, _)| r).unwrap_or_default(), false));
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
