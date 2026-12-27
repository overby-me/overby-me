//! Requests of HTTP/1.x as libmicrohttpd parses them: which syntax is accepted, and how the rest is refused.

const NUL_IN_PATH: &str = "<html><head><title>Bad Request Path</title></head>\
    <body>The request path contains invalid characters.</body></html>";
const MALFORMED: &str = "<html><head><title>Request malformed</title></head>\
    <body>HTTP request is syntactically incorrect.</body></html>";
const VERSION_TOO_OLD: &str = "<html><head><title>Requested HTTP version is not supported</title></head>\
    <body>Requested HTTP version is too old and not supported.</body></html>";
const VERSION_NOT_SUPPORTED: &str = "<html><head><title>Requested HTTP version is not supported</title></head>\
    <body>Requested HTTP version is not supported.</body></html>";
pub const CHUNKED_MALFORMED: &str = "<html><head><title>Request malformed</title></head>\
    <body>HTTP chunked encoding is syntactically incorrect.</body></html>";
pub const CHUNK_TOO_LARGE: &str = "<html><head><title>Request content too large</title></head>\
    <body>The chunk size used in HTTP chunked encoded request is too large.</body></html>";
const CONTENT_LENGTH_TOO_LARGE: &str = "<html><head><title>Request content too large</title></head>\
    <body>HTTP request has too large value for <b>Content-Length</b> header.</body></html>";
const CONTENT_LENGTH_MALFORMED: &str = "<html><head><title>Request malformed</title></head>\
    <body>HTTP request has wrong value for <b>Content-Length</b> header.</body></html>";
const LACKS_HOST: &str = "<html><head><title>&quot;Host:&quot; header required</title></head>\
    <body>HTTP/1.1 request without <b>&quot;Host:&quot;</b>.</body></html>";
const MULTIPLE_HOST: &str = "<html><head><title>Multiple &quot;Host:&quot; headers</title></head>\
    <body>Request contains several <b>&quot;Host:&quot;</b> headers.</body></html>";
const AMBIGUOUS_CONTENT_LENGTH: &str = "<html><head><title>&quot;Content-Length:&quot; header must be unique</title></head>\
    <body>HTTP/1.1 request with multiple <b>&quot;Content-Length:&quot;</b> headers.</body></html>";
const UNSUPPORTED_TRANSFER_ENCODING: &str = "<html><head><title>Unsupported Transfer-Encoding</title></head>\
    <body>The Transfer-Encoding used in request is not supported.</body></html>";
const LENGTH_WITH_TRANSFER_ENCODING: &str = "<html><head><title>Malformed request</title></head>\
    <body>Wrong combination of the request headers: both Transfer-Encoding and Content-Length headers are used \
    at the same time.</body></html>";
const TRANSFER_ENCODING_IN_1_0: &str = "<html><head><title>Malformed request</title></head>\
    <body><b>&quot;Transfer-Encoding:&quot;</b> must not be used with HTTP/1.0.</body></html>";
pub const REQUEST_TOO_BIG: &str = "<html><head><title>Request too big</title></head>\
    <body>Request HTTP header is too big for the memory constraints of this webserver.</body></html>";
pub const HEADER_TOO_BIG: &str = "<html><head><title>Request too big</title></head>\
    <body><p>The total size of the request headers, which includes the request target and the request field \
    lines, exceeds the memory constraints of this web server.</p>\
    <p>The request could be re-tried with shorter field lines, a shorter request target or a shorter request \
    method token.</p></body></html>";
pub const FOOTER_TOO_BIG: &str = "<html><head><title>Request too big</title></head>\
    <body><p>The total size of the request headers, which includes the request target, the request field lines \
    and the chunked trailer section exceeds the memory constraints of this web server.</p>\
    <p>The request could be re-tried with a shorter chunked trailer section, shorter field lines, a shorter \
    request target or a shorter request method token.</p></body></html>";
pub const CHUNK_LINE_TOO_BIG: &str = "<html><head><title>Request too big</title></head>\
    <body><p>The total size of the request target, the request field lines and the chunk size line exceeds the \
    memory constraints of this web server.</p>\
    <p>The request could be re-tried without chunk extensions, with a smaller chunk size, shorter field lines, \
    a shorter request target or a shorter request method token.</p></body></html>";

fn broken(what: &str) -> String {
    format!("<html><head><title>Request broken</title></head><body>{what}</body></html>")
}

/// Why a request is not passed on to the application.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestError {
    /// The status and the page to send before the connection is closed.
    Respond(u16, String),
    /// Send the client to this URL instead.
    Redirect(String),
    /// It does not even look like HTTP. For the log.
    Close(&'static str),
}

fn respond<T>(status: u16, page: &str) -> Result<T, RequestError> {
    Err(RequestError::Respond(status, page.into()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Version {
    Http10,
    Http11,
}

#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    /// The path, decoded.
    pub url: String,
    pub version: Version,
    /// How long the request target was before it was split and decoded.
    pub target_length: usize,
    headers: Vec<(Vec<u8>, Vec<u8>)>,
    /// What follows the question mark. The value is `None` without a `=`.
    pub arguments: Vec<(Vec<u8>, Option<Vec<u8>>)>,
}

/// How long the body is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyLength {
    Known(u64),
    Chunked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Framing {
    pub length: BodyLength,
    /// Where the body ends is a matter of opinion, thus nothing may come after it.
    pub must_close: bool,
}

impl Request {
    /// The first header of the name. `MHD_lookup_connection_value()`
    pub fn header(&self, name: &str) -> Option<String> {
        let (_, value) = self
            .headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name.as_bytes()))?;
        Some(String::from_utf8_lossy(value).into_owned())
    }

    /// Whether one of the headers of the name has the token in its list.
    pub fn has_token(&self, name: &str, token: &str) -> bool {
        self.headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name.as_bytes()))
            .flat_map(|(_, value)| value.split(|c| *c == b','))
            .any(|t| t.trim_ascii().eq_ignore_ascii_case(token.as_bytes()))
    }

    pub fn expects_continue(&self) -> bool {
        self.version >= Version::Http11
            && self
                .header("Expect")
                .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
    }

    pub fn add_header(&mut self, header: (Vec<u8>, Vec<u8>)) {
        self.headers.push(header);
    }

    /// `parse_connection_headers()`
    pub fn framing(&self, strict: bool) -> Result<Framing, RequestError> {
        let (mut host, mut length, mut chunked, mut must_close) = (false, None, false, false);
        for (name, value) in &self.headers {
            if name.eq_ignore_ascii_case(b"Host") {
                if host {
                    return respond(400, MULTIPLE_HOST);
                }
                host = true;
            } else if name.eq_ignore_ascii_case(b"Content-Length") {
                if length.is_some() && strict {
                    return respond(400, AMBIGUOUS_CONTENT_LENGTH);
                }
                let digits = !value.is_empty() && value.iter().all(u8::is_ascii_digit);
                let decoded = std::str::from_utf8(value)
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok());
                let decoded = decoded.filter(|n| digits && *n != u64::MAX);
                match (decoded, length) {
                    (Some(n), None) => length = Some(n),
                    (Some(n), Some(old)) if n == old => {}
                    (_, Some(_)) => return respond(400, AMBIGUOUS_CONTENT_LENGTH),
                    (None, None) if digits => return respond(413, CONTENT_LENGTH_TOO_LARGE),
                    (None, None) => return respond(400, CONTENT_LENGTH_MALFORMED),
                }
            } else if name.eq_ignore_ascii_case(b"Transfer-Encoding") {
                if self.version < Version::Http11 {
                    if strict {
                        return respond(400, TRANSFER_ENCODING_IN_1_0);
                    }
                    must_close = true;
                }
                if chunked || !value.eq_ignore_ascii_case(b"chunked") {
                    return respond(
                        if chunked { 400 } else { 501 },
                        UNSUPPORTED_TRANSFER_ENCODING,
                    );
                }
                chunked = true;
            }
        }
        if chunked && length.is_some() {
            if strict {
                return respond(400, LENGTH_WITH_TRANSFER_ENCODING);
            }
            must_close = true;
        }
        if !host && self.version >= Version::Http11 {
            return respond(400, LACKS_HOST);
        }
        let length = if chunked {
            BodyLength::Chunked
        } else {
            BodyLength::Known(length.unwrap_or(0))
        };
        Ok(Framing { length, must_close })
    }
}

/// The methods by which one can tell HTTP from anything else.
pub fn method_is_standard(method: &[u8]) -> bool {
    matches!(method, b"GET" | b"HEAD" | b"POST" | b"PUT" | b"DELETE")
}

/// In place, and like C strings: until the first NUL. False if there is a bad escape sequence, in which case the
/// beginning may be decoded already.
fn percent_decode(s: &mut Vec<u8>) -> bool {
    let end = s.iter().position(|c| *c == 0).unwrap_or(s.len());
    s.truncate(end);
    let hex = |c: Option<&u8>| c.and_then(|c| char::from(*c).to_digit(16)).map(|d| d as u8);
    let (mut r, mut w) = (0, 0);
    while r < s.len() {
        let mut c = s[r];
        r += 1;
        if c == b'%' {
            let (Some(high), Some(low)) = (hex(s.get(r)), hex(s.get(r + 1))) else {
                return false;
            };
            c = high << 4 | low;
            r += 2;
        }
        s[w] = c;
        w += 1;
    }
    s.truncate(w);
    true
}

fn decode_argument(s: &[u8]) -> Vec<u8> {
    let mut s: Vec<u8> = s
        .iter()
        .map(|c| if *c == b'+' { b' ' } else { *c })
        .collect();
    percent_decode(&mut s);
    let end = s.iter().position(|c| *c == 0).unwrap_or(s.len());
    s.truncate(end);
    s
}

/// `MHD_parse_arguments_()`
fn parse_arguments(s: &[u8]) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
    if s.is_empty() {
        return Vec::new();
    }
    // Nothing comes after a trailing ampersand.
    let s = s.strip_suffix(b"&").unwrap_or(s);
    s.split(|c| *c == b'&')
        .map(|a| match a.iter().position(|c| *c == b'=') {
            Some(i) => (decode_argument(&a[..i]), Some(decode_argument(&a[i + 1..]))),
            None => (decode_argument(a), None),
        })
        .collect()
}

fn parse_version(s: &[u8]) -> Result<Version, RequestError> {
    match s {
        [
            b'H',
            b'T',
            b'T',
            b'P',
            b'/',
            major @ b'0'..=b'9',
            b'.',
            minor @ b'0'..=b'9',
        ] => match (major, minor) {
            (b'1', b'0') => Ok(Version::Http10),
            (b'1', _) => Ok(Version::Http11),
            (b'0', _) => respond(505, VERSION_TOO_OLD),
            _ => respond(505, VERSION_NOT_SUPPORTED),
        },
        _ => respond(400, MALFORMED),
    }
}

/// `line` ends right before the LF. `max_length` is what a URL to redirect to may have.
pub fn parse_request_line(
    line: &[u8],
    strict: bool,
    max_length: usize,
) -> Result<Request, RequestError> {
    let (line, crlf) = line
        .strip_suffix(b"\r")
        .map_or((line, false), |l| (l, true));
    let is_space = |c: u8| c == b' ' || c == b'\t' && !strict;
    let method = line.iter().position(|c| is_space(*c)).map(|i| &line[..i]);
    let standard = method.is_some_and(method_is_standard);
    let refuse = |page: String, message| {
        Err(if standard {
            RequestError::Respond(400, page)
        } else {
            RequestError::Close(message)
        })
    };

    let mut spaces = 0;
    for (i, c) in line.iter().enumerate() {
        match c {
            _ if is_space(*c) => {
                if i == 0 {
                    return Err(RequestError::Close(
                        "The request line starts with a whitespace.",
                    ));
                }
                spaces += 1;
                if strict && spaces > 2 {
                    return refuse(
                        broken("The request line has more then two whitespaces."),
                        "The request line has more than two whitespaces.",
                    );
                }
            }
            b'\r' => {
                return refuse(
                    broken(
                        "Request HTTP header has bare CR character without following LF character.",
                    ),
                    "Bare CR characters are not allowed in the request line.",
                );
            }
            0x0b | 0x0c if strict || spaces == 0 => {
                return Err(RequestError::Close(
                    "Invalid character is in the request line.",
                ));
            }
            0 => {
                return Err(RequestError::Close(
                    "The NUL character is in the request line.",
                ));
            }
            _ => {}
        }
    }
    if !crlf && strict {
        return refuse(
            broken("Request HTTP header has bare LF character without preceding CR character."),
            "Bare LF characters are not allowed in the request line.",
        );
    }

    let rest = method.map(|m| &line[m.len() + 1..]);
    let split = rest.and_then(|r| Some((r, r.iter().rposition(|c| is_space(*c))?)));
    let (Some(method), Some((rest, space))) = (method, split) else {
        return refuse(MALFORMED.into(), "The request line is malformed.");
    };
    let (target, version) = (&rest[..space], parse_version(&rest[space + 1..])?);

    if target
        .iter()
        .any(|c| matches!(c, b' ' | b'\t' | 0x0b | 0x0c))
        && !strict
    {
        let mut fixed = String::new();
        for c in target {
            match c {
                b' ' | b'\t' | 0x0b | 0x0c => fixed.push_str(&format!("%{c:02X}")),
                c => fixed.push(char::from(*c)),
            }
        }
        return Err(
            if fixed.len() + 200 > max_length || fixed.len() > 64 * 1024 {
                RequestError::Close(
                    "The request has whitespace character is in the URI and the URI is too large to send automatic \
                 redirect to fixed URI.",
                )
            } else {
                RequestError::Redirect(fixed)
            },
        );
    }

    let question = target.iter().position(|c| *c == b'?');
    let (path, arguments) =
        question.map_or((target, &[][..]), |i| (&target[..i], &target[i + 1..]));
    let mut path = path.to_vec();
    if !percent_decode(&mut path) && !path.is_empty() || path.contains(&0) {
        return respond(400, NUL_IN_PATH);
    }
    Ok(Request {
        method: String::from_utf8_lossy(method).into_owned(),
        url: String::from_utf8_lossy(&path).into_owned(),
        version,
        target_length: target.len(),
        headers: Vec::new(),
        arguments: parse_arguments(arguments),
    })
}

/// The page to answer a redirected request with.
pub fn redirect_page() -> String {
    broken("HTTP request has invalid characters in the request-target.")
}

#[derive(Debug, PartialEq, Eq)]
pub enum HeaderLine {
    NeedMore,
    Header((Vec<u8>, Vec<u8>)),
    /// An empty line
    End,
}

/// Takes a header, with everything that is folded into it, off the input.
pub fn next_header(
    input: &mut Vec<u8>,
    strict: bool,
    footers: bool,
) -> Result<HeaderLine, RequestError> {
    let kind = if footers { "footer" } else { "header" };
    let fail = |what: String| respond(400, &broken(&what));

    let mut end = 0;
    loop {
        let Some(lf) = input[end..].iter().position(|c| *c == b'\n') else {
            return Ok(HeaderLine::NeedMore);
        };
        let lf = end + lf;
        let cr = lf > 0 && input[lf - 1] == b'\r';
        if strict && !cr {
            return fail(format!(
                "Request HTTP {kind} has bare LF character without preceding CR character."
            ));
        }
        if lf - usize::from(cr) == 0 {
            input.drain(..=lf);
            return Ok(HeaderLine::End);
        }
        // The next line may be a continuation.
        match input.get(lf + 1) {
            None => return Ok(HeaderLine::NeedMore),
            Some(b' ' | b'\t') if strict => {
                return fail(format!(
                    "Obsolete line folding is used in HTTP request {kind}."
                ));
            }
            Some(b' ' | b'\t') => {
                input[lf - usize::from(cr)..=lf].fill(b' ');
                end = lf + 1;
            }
            Some(_) => {
                end = lf;
                break;
            }
        }
    }
    let line: Vec<u8> = input.drain(..=end).take(end).collect();
    let line = line.strip_suffix(b"\r").unwrap_or(&line);

    let is_space = |c: &u8| matches!(c, b' ' | b'\t');
    if line.first().is_some_and(is_space) {
        return fail(match footers {
            false => {
                "HTTP request has whitespace between the request line and the first header.".into()
            }
            true => "First HTTP footer line has whitespace at the first position.".to_string(),
        });
    }
    let mut colon = None;
    for (i, c) in line.iter().enumerate() {
        match c {
            b'\r' => {
                return fail(format!(
                    "Request HTTP {kind} has bare CR character without following LF character."
                ));
            }
            0 => return fail(format!("HTTP request has invalid character in {kind}.")),
            _ if colon.is_some() => {}
            b' ' | b'\t' => {
                return fail(format!(
                    "HTTP request has whitespace before the first colon in {kind} line."
                ));
            }
            b':' if i == 0 => return fail(format!("HTTP request {kind} has empty {kind} name.")),
            b':' => colon = Some(i),
            c if c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(c) => {}
            _ => return fail("HTTP request has invalid character in field name.".into()),
        }
    }
    let Some(colon) = colon else {
        return fail(format!("HTTP request {kind} line has no colon character."));
    };
    Ok(HeaderLine::Header((
        line[..colon].to_vec(),
        line[colon + 1..].trim_ascii().to_vec(),
    )))
}

/// The status for a request that is too big, which tells the client what to make smaller.
/// `get_no_space_err_status_code()`, without the case that a custom method is long.
pub fn no_space_status(headers_size: usize, target_size: usize) -> u16 {
    const FIELDS: u16 = 431;
    const URI: u16 = 414;
    if headers_size > 6 * 1024 {
        if headers_size > target_size / 8 {
            FIELDS
        } else {
            URI
        }
    } else if target_size > 8000 {
        URI
    } else if headers_size > 26 {
        if headers_size * 4 > target_size {
            FIELDS
        } else {
            URI
        }
    } else if target_size > 40 || target_size > headers_size {
        URI
    } else {
        FIELDS
    }
}

#[cfg(test)]
#[path = "tests/http_request.rs"]
mod tests;
