//! The same transfers for libcurl and for ours, from a server on this computer that says whatever a case wants. `$LIBCURL` is the path of
//! libcurl.so.4. What is compared: the requests, each line of a header with the status at that time, the body, and the result.

use std::ffi::{CString, c_char, c_int, c_long, c_void};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sd_basic::dlfcn_util::Library;
use sd_basic::dlsym_table;
use sd_basic::log::LOG_ERR;
use sd_event::EventLoop;

use crate::codes::{CURLE_GOT_NOTHING, CURLE_PARTIAL_FILE};
use crate::http_client::{Client, ClientOptions, TlsFiles};

use super::*;

const CURLOPT_WRITEDATA: c_int = 10001;
const CURLOPT_HTTPHEADER: c_int = 10023;
const CURLOPT_HEADERDATA: c_int = 10029;
const CURLOPT_WRITEFUNCTION: c_int = 20011;
const CURLOPT_HEADERFUNCTION: c_int = 20079;
const CURLINFO_RESPONSE_CODE: c_int = 0x20_0002;

dlsym_table! {
    struct LibCurl("libcurl.so.4", without note) {
        curl_easy_cleanup: fn(*mut c_void),
        curl_easy_getinfo: fn(*mut c_void, c_int; ...) -> CURLcode,
        curl_easy_init: fn() -> *mut c_void,
        curl_easy_perform: fn(*mut c_void) -> CURLcode,
        curl_easy_setopt: fn(*mut c_void, c_int; ...) -> CURLcode,
        curl_easy_strerror: fn(CURLcode) -> *const c_char,
        curl_getdate: fn(*const c_char, *const libc::time_t) -> libc::time_t,
        curl_slist_append: fn(*mut c_void, *const c_char) -> *mut c_void,
        curl_slist_free_all: fn(*mut c_void),
    }
}

fn library() -> &'static LibCurl {
    let library = std::env::var("LIBCURL").expect("LIBCURL is not set");
    // The table finds what is loaded already by its soname.
    Library::open(&library).unwrap();
    LibCurl::get(LOG_ERR).unwrap()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Outcome {
    code: CURLcode,
    status: i64,
    /// With the status that a callback sees
    headers: Vec<(i64, String)>,
    body: Vec<u8>,
    requests: Vec<String>,
}

/// What is to be transferred
#[derive(Clone, Default)]
struct Case {
    path: String,
    /// Instead of the server's
    url: Option<String>,
    headers: Vec<String>,
    method: Option<&'static str>,
    local_port: bool,
    /// Refuse data after that much
    body_max: Option<usize>,
    /// Refuse such a header
    bad_header: Option<&'static str>,
    replies: Vec<Reply>,
}

#[derive(Clone)]
enum Reply {
    /// `{port}` is that of the server.
    Keep(Vec<u8>),
    /// And hang up
    Close(Vec<u8>),
    /// Byte by byte, that many milliseconds apart
    Drip(Vec<u8>, u64),
    Reset,
}

struct Server {
    port: u16,
    connections: Arc<AtomicUsize>,
    replies: Arc<Mutex<(usize, Vec<Reply>)>>,
    requests: Arc<Mutex<Vec<String>>>,
}

fn serve(
    mut s: TcpStream,
    port: u16,
    server: &(Arc<Mutex<(usize, Vec<Reply>)>>, Arc<Mutex<Vec<String>>>),
) {
    let _ = s.set_read_timeout(Some(Duration::from_secs(20)));
    loop {
        let mut request = Vec::new();
        let mut byte = [0];
        while !request.ends_with(b"\r\n\r\n") {
            match s.read(&mut byte) {
                Ok(1) => request.push(byte[0]),
                _ => return,
            }
        }
        server
            .1
            .lock()
            .unwrap()
            .push(String::from_utf8_lossy(&request).into_owned());
        let reply = {
            let mut replies = server.0.lock().unwrap();
            let n = replies.0;
            replies.0 += 1;
            let last = replies.1.len() - 1;
            replies.1[n.min(last)].clone()
        };
        let fill_in = |b: &[u8]| {
            let mut out = Vec::new();
            let mut rest = b;
            while let Some(n) = rest.windows(6).position(|w| w == b"{port}") {
                out.extend_from_slice(&rest[..n]);
                out.extend(port.to_string().bytes());
                rest = &rest[n + 6..];
            }
            out.extend_from_slice(rest);
            out
        };
        match reply {
            Reply::Keep(b) => {
                let _ = s.write_all(&fill_in(&b));
            }
            Reply::Close(b) => {
                let _ = s.write_all(&fill_in(&b));
                let _ = s.shutdown(std::net::Shutdown::Write);
                let _ = s.read_to_end(&mut Vec::new());
                return;
            }
            Reply::Drip(b, ms) => {
                for c in fill_in(&b) {
                    if s.write_all(&[c]).is_err() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(ms));
                }
                // Until the other side has enough of it
                let _ = s.set_read_timeout(None);
                let _ = s.read(&mut byte);
                return;
            }
            Reply::Reset => {
                let linger = libc::linger {
                    l_onoff: 1,
                    l_linger: 0,
                };
                // SAFETY: the structure goes with its size.
                unsafe {
                    libc::setsockopt(
                        s.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_LINGER,
                        (&raw const linger).cast(),
                        size_of_val(&linger) as libc::socklen_t,
                    )
                };
                return;
            }
        }
    }
}

impl Server {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let replies = Arc::new(Mutex::new((0, Vec::new())));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let shared = (Arc::clone(&replies), Arc::clone(&requests));
        let connections = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&connections);
        std::thread::spawn(move || {
            for s in listener.incoming().flatten() {
                count.fetch_add(1, Ordering::Relaxed);
                let shared = shared.clone();
                std::thread::spawn(move || serve(s, port, &shared));
            }
        });
        Self {
            port,
            connections,
            replies,
            requests,
        }
    }

    fn start(&self, case: &Case) {
        *self.replies.lock().unwrap() = (0, case.replies.clone());
        self.requests.lock().unwrap().clear();
    }

    fn url(&self, case: &Case) -> String {
        match &case.url {
            Some(url) => url.replace("{port}", &self.port.to_string()),
            None => format!("http://127.0.0.1:{}{}", self.port, case.path),
        }
    }
}

/// What the callbacks of libcurl get
struct Seen {
    lib: &'static LibCurl,
    curl: *mut c_void,
    case: Case,
    outcome: Outcome,
}

unsafe extern "C" fn on_header(p: *mut c_char, size: usize, n: usize, seen: *mut c_void) -> usize {
    // SAFETY: what theirs() has set.
    let seen = unsafe { &mut *seen.cast::<Seen>() };
    // SAFETY: that much can be read.
    let line = unsafe { std::slice::from_raw_parts(p.cast::<u8>(), size * n) };
    let line = String::from_utf8_lossy(line).into_owned();
    let mut status: c_long = 0;
    // SAFETY: the handle is valid, and the information is a long.
    unsafe { (seen.lib.curl_easy_getinfo)(seen.curl, CURLINFO_RESPONSE_CODE, &raw mut status) };
    let bad = seen.case.bad_header.is_some_and(|b| line.starts_with(b));
    seen.outcome.headers.push((status, line));
    if bad { 0 } else { size * n }
}

unsafe extern "C" fn on_data(p: *mut c_char, size: usize, n: usize, seen: *mut c_void) -> usize {
    // SAFETY: what theirs() has set.
    let seen = unsafe { &mut *seen.cast::<Seen>() };
    // SAFETY: that much can be read.
    let data = unsafe { std::slice::from_raw_parts(p.cast::<u8>(), size * n) };
    seen.outcome.body.extend_from_slice(data);
    let full = seen
        .case
        .body_max
        .is_some_and(|m| seen.outcome.body.len() > m);
    if full { 0 } else { size * n }
}

fn theirs(lib: &'static LibCurl, server: &Server, case: &Case) -> Outcome {
    server.start(case);
    // SAFETY: takes nothing.
    let curl = unsafe { (lib.curl_easy_init)() };
    let mut seen = Seen {
        lib,
        curl,
        case: case.clone(),
        outcome: Outcome::default(),
    };
    let string = |option: c_int, value: &str| {
        let value = CString::new(value).unwrap();
        // SAFETY: an option that takes a string, which is copied.
        assert_eq!(
            unsafe { (lib.curl_easy_setopt)(curl, option, value.as_ptr()) },
            0
        );
    };
    let long = |option: c_int, value: c_long| {
        // SAFETY: an option that takes a number.
        assert_eq!(unsafe { (lib.curl_easy_setopt)(curl, option, value) }, 0);
    };
    string(10002, &server.url(case));
    string(10018, "test/1");
    string(10318, "HTTP,HTTPS,FILE");
    if let Some(m) = case.method {
        string(10036, m);
    }
    // FOLLOWLOCATION, NOSIGNAL, LOW_SPEED_LIMIT, LOW_SPEED_TIME
    for (o, v) in [(52, 1), (99, 1), (19, 30), (20, 60)] {
        long(o, v);
    }
    if case.local_port {
        long(139, 1);
        long(140, 1023);
    }
    let mut list = null_mut();
    for h in &case.headers {
        let h = CString::new(h.as_str()).unwrap();
        // SAFETY: a list and a string, which is copied.
        list = unsafe { (lib.curl_slist_append)(list, h.as_ptr()) };
    }
    type Callback = unsafe extern "C" fn(*mut c_char, usize, usize, *mut c_void) -> usize;
    let (header, data): (Callback, Callback) = (on_header, on_data);
    // SAFETY: this option takes a list.
    unsafe { (lib.curl_easy_setopt)(curl, CURLOPT_HTTPHEADER, list) };
    // SAFETY: these take functions and pointers, which live until the end.
    unsafe { (lib.curl_easy_setopt)(curl, CURLOPT_HEADERFUNCTION, header) };
    // SAFETY: likewise.
    unsafe { (lib.curl_easy_setopt)(curl, CURLOPT_WRITEFUNCTION, data) };
    // SAFETY: likewise.
    unsafe { (lib.curl_easy_setopt)(curl, CURLOPT_HEADERDATA, &raw mut seen) };
    // SAFETY: likewise.
    unsafe { (lib.curl_easy_setopt)(curl, CURLOPT_WRITEDATA, &raw mut seen) };
    // SAFETY: the handle is valid.
    let code = unsafe { (lib.curl_easy_perform)(curl) };
    let mut status: c_long = 0;
    // SAFETY: the handle is valid, and the information is a long.
    unsafe { (lib.curl_easy_getinfo)(curl, CURLINFO_RESPONSE_CODE, &raw mut status) };
    // SAFETY: nobody has it after this.
    unsafe { (lib.curl_easy_cleanup)(curl) };
    // SAFETY: likewise.
    unsafe { (lib.curl_slist_free_all)(list) };
    seen.outcome.code = code;
    seen.outcome.status = status;
    seen.outcome.requests = std::mem::take(&mut server.requests.lock().unwrap());
    seen.outcome
}

struct App {
    event: EventLoop<Self>,
    case: Case,
    outcome: Option<Outcome>,
    seen: Outcome,
    slot: Option<CurlSlot<Self>>,
}

impl HasEventLoop for App {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

impl HasCurl for App {
    fn exiting(&mut self) -> bool {
        self.outcome.is_some()
    }
}

fn ours(server: &Server, case: &Case) -> Outcome {
    server.start(case);
    let mut app = App {
        event: EventLoop::new().unwrap(),
        case: case.clone(),
        outcome: None,
        seen: Outcome::default(),
        slot: None,
    };
    let glue = curl_glue_new(&mut app).unwrap();
    let mut easy = curl_glue_make::<App>(&server.url(case)).unwrap();
    easy.setopt_str(CURLOPT_USERAGENT, "test/1").unwrap();
    easy.set_request_header(&case.headers).unwrap();
    if let Some(m) = case.method {
        easy.setopt_str(CURLOPT_CUSTOMREQUEST, m).unwrap();
    }
    if case.local_port {
        easy.setopt_long(CURLOPT_LOCALPORT, 1).unwrap();
        easy.setopt_long(CURLOPT_LOCALPORTRANGE, 1023).unwrap();
    }
    easy.set_header_handler(Rc::new(|m: &mut App, line| {
        let line = String::from_utf8_lossy(line).into_owned();
        let status = m.slot.as_ref().unwrap().with_easy(CurlEasy::response_code);
        let bad = m.case.bad_header.is_some_and(|b| line.starts_with(b));
        m.seen.headers.push((status.unwrap().unwrap(), line));
        !bad
    }))
    .unwrap();
    easy.set_write_handler(Rc::new(|m: &mut App, data| {
        m.seen.body.extend_from_slice(data);
        m.case.body_max.is_none_or(|n| m.seen.body.len() <= n)
    }))
    .unwrap();
    let finished: FinishedHandler<App> = Rc::new(|m, easy, code| {
        let mut outcome = std::mem::take(&mut m.seen);
        outcome.code = code;
        outcome.status = easy.response_code().unwrap();
        m.outcome = Some(outcome);
        Ok(())
    });
    app.slot = Some(curl_glue_perform_async(&mut app, &glue, easy, finished).unwrap());
    while app.outcome.is_none() {
        sd_event::run(&mut app, USEC_INFINITY).unwrap();
    }
    let slot = app.slot.take();
    curl_slot_unref(&mut app, slot);
    let mut outcome = app.outcome.take().unwrap();
    outcome.requests = std::mem::take(&mut server.requests.lock().unwrap());
    outcome
}

fn keep(s: impl AsRef<[u8]>) -> Reply {
    Reply::Keep(s.as_ref().to_vec())
}

fn close(s: impl AsRef<[u8]>) -> Reply {
    Reply::Close(s.as_ref().to_vec())
}

fn get(replies: Vec<Reply>) -> Case {
    Case {
        path: "/a/b?c".into(),
        replies,
        ..Case::default()
    }
}

const OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";

fn cases() -> Vec<(String, Case)> {
    let mut all: Vec<(String, Case)> = Vec::new();
    let mut add = |name: &str, case: Case| all.push((name.into(), case));
    let answers = [
        ("length", OK.to_owned()),
        ("no body", "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".into()),
        ("until the end", "HTTP/1.1 200 OK\r\nX: y\r\n\r\nall of it".into()),
        ("chunks", "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n".into()),
        ("trailers", "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\nETag: x\r\n\r\n".into()),
        ("both lengths", "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n".into()),
        ("too short", "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort".into()),
        ("too long", "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nlonger".into()),
        ("chunks without end", "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n".into()),
        ("half a chunk", "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nabc".into()),
        ("bad chunk", "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nxyz\r\n".into()),
        ("huge chunk", "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\n".into()),
        ("early", format!("HTTP/1.1 103 Early Hints\r\nLink: x\r\n\r\nHTTP/1.1 100 Continue\r\n\r\n{OK}")),
        ("not modified", "HTTP/1.1 304 Not Modified\r\nETag: \"x\"\r\nContent-Length: 7\r\n\r\n".into()),
        ("no content", "HTTP/1.1 204 No Content\r\nX: y\r\n\r\n".into()),
        ("who are you", "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer realm=\"x\",service=\"y\"\r\nContent-Length: 2\r\n\r\nno".into()),
        ("not found", "HTTP/1.1 404 Not Found\r\nContent-Length: 4\r\n\r\nnope".into()),
        ("broken", "HTTP/1.1 500 Oops\r\n\r\nsorry".into()),
        ("strange status", "HTTP/1.1 299 Whatever\r\nContent-Length: 1\r\n\r\nx".into()),
        ("no reason", "HTTP/1.1 200\r\nContent-Length: 1\r\n\r\nx".into()),
        ("version 1.0", "HTTP/1.0 200 OK\r\nContent-Length: 1\r\n\r\nx".into()),
        ("bare line feeds", "HTTP/1.1 200 OK\nContent-Length: 1\nX: y\n\nx".into()),
        ("spaces", "HTTP/1.1 200 OK\r\nContent-Length:   3   \r\nX-Y:\r\nZ:   z  \r\n\r\nabc".into()),
        ("upper case", "HTTP/1.1 200 OK\r\nCONTENT-LENGTH: 3\r\n\r\nabc".into()),
        ("nothing", String::new()),
        ("switching", "HTTP/1.1 101 Switching Protocols\r\nUpgrade: x\r\n\r\n".into()),
        ("bad length", "HTTP/1.1 200 OK\r\nContent-Length: x\r\n\r\nabc".into()),
        ("negative length", "HTTP/1.1 200 OK\r\nContent-Length: -1\r\n\r\nabc".into()),
        ("header without end", "HTTP/1.1 200 OK\r\nContent-Le".into()),
        ("large header", format!("HTTP/1.1 200 OK\r\nX: {}\r\n\r\n", "x".repeat(320 * 1024))),
        ("location without redirect", format!("HTTP/1.1 200 OK\r\nLocation: /x\r\n{}", &OK[17..])),
        ("redirect to nowhere", "HTTP/1.1 302 Found\r\nContent-Length: 1\r\n\r\nx".into()),
        ("empty location", "HTTP/1.1 302 Found\r\nLocation:\r\nContent-Length: 1\r\n\r\nx".into()),
        ("large body", format!("HTTP/1.1 200 OK\r\nContent-Length: 3000000\r\n\r\n{}", "0123456789".repeat(300_000))),
    ];
    for (name, answer) in &answers {
        add(name, get(vec![close(answer)]));
    }
    add("reset", get(vec![Reply::Reset]));

    let redirect = |status: u16, location: &str| {
        keep(format!(
            "HTTP/1.1 {status} Go\r\nLocation: {location}\r\nContent-Length: 4\r\n\r\ngone"
        ))
    };
    for location in [
        "/x",
        "x",
        "../x",
        "./x/../y",
        "/a/%2e%2E/b",
        "?q",
        "#f",
        "/x#f",
        "/x?a=b#f",
        "//127.0.0.1:{port}/z",
        "http://127.0.0.1:{port}/z",
        "HTTP://127.0.0.1:{port}",
        "http://127.0.0.1:{port}?q",
        "/a b/c d?e f",
        "/\u{e4}/%c3%a4",
        "//",
        "/..",
        ".",
        "..",
        "x/",
        "/x//y",
        "http://u:p@127.0.0.1:{port}/z",
        "http://localhost:{port}/z",
        "file:///etc/passwd",
        "ftp://127.0.0.1/x",
        "gopher://x",
        "http://",
        "http://127.0.0.1:x/",
        "mailto:x",
    ] {
        let c = get(vec![redirect(302, location), close(OK)]);
        add(&format!("redirect to {location}"), c.clone());
        let headers = ["Authorization: Bearer x", "Cookie: a=b", "X-Mine: 1"].map(str::to_owned);
        add(
            &format!("redirect with secrets to {location}"),
            Case {
                headers: headers.to_vec(),
                ..c
            },
        );
    }
    for status in [300, 301, 303, 305, 307, 308, 399, 304] {
        let c = get(vec![redirect(status, "/x"), close(OK)]);
        add(&format!("redirect with {status}"), c.clone());
        add(
            &format!("PUT, redirect with {status}"),
            Case {
                method: Some("PUT"),
                ..c
            },
        );
    }
    add("circle", get(vec![redirect(302, "/x")]));
    let two = "HTTP/1.1 302 Go\r\nLocation: /x\r\nLocation: /y\r\nContent-Length: 0\r\n\r\n";
    add("two locations", get(vec![keep(two), close(OK)]));
    let same = "HTTP/1.1 302 Go\r\nLocation: /x\r\nLocation: /x\r\nContent-Length: 0\r\n\r\n";
    add("the same location twice", get(vec![keep(same), close(OK)]));
    let hangs_up = "HTTP/1.1 302 Go\r\nLocation: /x\r\n\r\nuntil the end";
    add(
        "redirect until the end",
        get(vec![close(hangs_up), close(OK)]),
    );

    let more = [
        "Accept: a, b",
        "X-Aws-Ec2-Metadata-Token-Ttl-Seconds: 60",
        "Empty:",
        "Host: x",
    ];
    add(
        "headers",
        Case {
            headers: more.map(str::to_owned).to_vec(),
            ..get(vec![close(OK)])
        },
    );
    add(
        "PUT",
        Case {
            method: Some("PUT"),
            ..get(vec![close(OK)])
        },
    );
    add(
        "refused header",
        Case {
            bad_header: Some("X:"),
            ..get(vec![close(&answers[2].1)])
        },
    );
    add(
        "refused status",
        Case {
            bad_header: Some("HTTP"),
            ..get(vec![close(&answers[2].1)])
        },
    );
    add(
        "refused body",
        Case {
            body_max: Some(0),
            ..get(vec![close(OK)])
        },
    );
    if !nix::unistd::geteuid().is_root() {
        add(
            "local port",
            Case {
                local_port: true,
                ..get(vec![close(OK)])
            },
        );
    }
    for url in [
        "http://user:p%40ss@127.0.0.1:{port}/x",
        "http://127.0.0.1:{port}",
        "http://127.0.0.1:{port}/a/../b/./c",
        "http://127.0.0.1:1/",
        "http://nosuchhost.invalid/",
        "http://127.0.0.1:{port}/#f",
        "http://[::1",
        "file:///there/is/no/such/file",
        "file://localhost/etc/hostname",
        "file:///etc/%68ostname",
        "file:///proc/version",
        "file:///etc/hostname?x#y",
        "file://otherhost/etc/hostname",
        "file:///etc",
        "file:/etc/hostname",
        "file:etc",
        "file:///",
    ] {
        add(
            url,
            Case {
                url: Some(url.into()),
                ..get(vec![close(OK)])
            },
        );
    }
    all
}

/// Those that are meant to be different, with the reason
const ACCEPTED: &[(&str, &str)] = &[
    (
        "header without end",
        "libcurl takes it for an answer without a body",
    ),
    (
        "large header",
        "libcurl passes on the lines before the one that is too much",
    ),
];

#[test]
#[ignore = "needs $LIBCURL"]
fn same_transfers_as_libcurl() {
    let lib = library();
    let server = Server::new();
    let (mut n, mut n_ok, mut differences) = (0, 0, Vec::new());
    for (name, case) in cases() {
        let (mut t, mut o) = (theirs(lib, &server, &case), ours(&server, &case));
        n += 1;
        n_ok += usize::from(t.code == CURLE_OK);
        // SAFETY: any number will do.
        let text = unsafe { (lib.curl_easy_strerror)(t.code) };
        // SAFETY: the string is part of the library.
        let text = unsafe { std::ffi::CStr::from_ptr(text) }.to_str().unwrap();
        assert_eq!(curl_easy_strerror(t.code), text);
        if ACCEPTED.iter().any(|(a, _)| *a == name) {
            assert_ne!(t, o, "{name} is not different any more");
            continue;
        }
        if t == o {
            continue;
        }
        let shorten = |o: &mut Outcome| {
            o.body.truncate(60);
            for h in &mut o.headers {
                h.1.truncate(90);
            }
        };
        shorten(&mut t);
        shorten(&mut o);
        differences.push(format!("{name}:\n  curl: {t:?}\n  ours: {o:?}"));
    }
    println!(
        "{n} transfers, {n_ok} succeed with curl, {} differ",
        differences.len()
    );
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

fn requests(replies: Vec<Reply>, headers: &[&str], url: Option<&str>) -> (Outcome, Server) {
    let server = Server::new();
    let case = Case {
        headers: headers.iter().map(|h| (*h).to_owned()).collect(),
        url: url.map(str::to_owned),
        ..get(replies)
    };
    (ours(&server, &case), server)
}

/// These do not need libcurl.
#[test]
fn secrets_are_for_the_first_server_only() {
    let secrets = [
        "Authorization: Bearer x",
        "cookie : a=b",
        "X-Mine: 1",
        "Host: secret",
    ];
    let has = |r: &str| secrets.map(|s| r.contains(s));
    let go = |to: &str| {
        keep(format!(
            "HTTP/1.1 307 Go\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n"
        ))
    };

    let (o, _) = requests(vec![go("/x"), close(OK)], &secrets, None);
    assert_eq!((o.code, &o.body[..]), (CURLE_OK, &b"ok"[..]));
    assert_eq!(
        o.requests.iter().map(|r| has(r)).collect::<Vec<_>>(),
        [[true; 4]; 2]
    );

    let elsewhere = go("http://localhost:{port}/x");
    let (o, _) = requests(vec![elsewhere.clone(), close(OK)], &secrets, None);
    assert_eq!(has(&o.requests[1]), [false, false, true, false]);
    // And nor is what the URL has.
    let url = Some("http://user:password@127.0.0.1:{port}/");
    let back = go("http://127.0.0.1:{port}/y");
    let (o, _) = requests(vec![elsewhere, back, close(OK)], &[], url);
    let basic = o
        .requests
        .iter()
        .map(|r| r.contains("Authorization: Basic "));
    assert_eq!(basic.collect::<Vec<_>>(), [true, false, true]);
}

#[test]
fn servers_cannot_have_files() {
    for to in [
        "file:///etc/passwd",
        "FILE:/etc/passwd",
        "ftp://127.0.0.1/",
        "//user@[::1",
    ] {
        let reply = keep(format!(
            "HTTP/1.1 302 Go\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n"
        ));
        let (o, _) = requests(vec![reply, close(OK)], &[], None);
        assert_ne!(o.code, CURLE_OK, "{to}");
        assert_eq!((o.body.len(), o.requests.len()), (0, 1), "{to}");
    }
}

#[test]
fn connections_are_used_again() {
    let go = keep("HTTP/1.1 302 Go\r\nLocation: /x\r\nContent-Length: 4\r\n\r\ngone");
    let (o, server) = requests(vec![go, close(OK)], &[], None);
    assert_eq!((o.code, o.requests.len()), (CURLE_OK, 2));
    assert_eq!(server.connections.load(Ordering::Relaxed), 1);
}

/// How long both wait for a server that says nothing, or next to nothing, or does not even answer the telephone.
/// Nobody waits for the body of a redirect if the connection ends with it.
#[test]
fn redirects_do_not_wait_for_the_end() {
    let more = "Connection: close\r\nContent-Length: 4\r\n";
    for header in [
        more,
        "",
        "Transfer-Encoding: chunked\r\nConnection: close\r\n",
    ] {
        let go = keep(format!("HTTP/1.1 302 Go\r\nLocation: /x\r\n{header}\r\n"));
        let (o, server) = requests(vec![go, close(OK)], &[], None);
        assert_eq!((o.code, &o.body[..]), (CURLE_OK, &b"ok"[..]));
        assert_eq!(server.connections.load(Ordering::Relaxed), 2);
    }
}

/// Of an answer that ends within its header, all lines that are complete are passed on.
#[test]
fn headers_without_an_end() {
    for (answer, code, n) in [
        ("HTTP/1.", CURLE_GOT_NOTHING, 0),
        ("HTTP/1.1 200 OK\r\nX: y", CURLE_GOT_NOTHING, 1),
        (
            "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nX",
            CURLE_PARTIAL_FILE,
            2,
        ),
        ("HTTP/1.1 200 OK\r\nX: y\r\n more", CURLE_GOT_NOTHING, 1),
    ] {
        let (o, _) = requests(vec![close(answer)], &[], None);
        assert_eq!((o.code, o.headers.len()), (code, n), "{answer}");
    }
}

#[test]
fn old_servers_get_old_requests() {
    let go =
        "HTTP/1.0 302 Go\r\nLocation: /x\r\nConnection: keep-alive\r\nContent-Length: 0\r\n\r\n";
    let (o, _) = requests(vec![keep(go), close(OK)], &[], None);
    let versions = o.requests.iter().map(|r| r.lines().next().unwrap());
    let versions: Vec<_> = versions.map(|l| l.rsplit(' ').next().unwrap()).collect();
    assert_eq!(versions, ["HTTP/1.1", "HTTP/1.0"]);
}

#[test]
fn headers_of_ones_own() {
    let request = |headers: &[&str]| {
        let (o, _) = requests(vec![close(OK)], headers, Some("http://localhost:{port}/"));
        let lines = o.requests[0].lines().skip(1).filter(|l| !l.is_empty());
        lines.map(str::to_owned).collect::<Vec<_>>()
    };
    let one = request(&[
        "Host: a",
        "Accept:",
        "user-agent: x",
        "Empty;",
        "Nothing:",
        "No colon",
    ]);
    assert_eq!(one, ["Host: a", "user-agent: x", "Empty:"]);
    assert_eq!(request(&["Host:"]), ["User-Agent: test/1", "Accept: */*"]);
    assert_eq!(request(&["Host;", "Accept: x"])[0], "Host:");
}

#[test]
fn headers_of_requests_with_data() {
    let server = Server::new();
    let case = get(vec![close(OK)]);
    let request = |headers: &[&str], size: usize| {
        server.start(&case);
        let mut client = Client::new(ClientOptions {
            user_agent: "test/1".into(),
            tls: TlsFiles::default(),
            timeout: 20 * USEC_PER_SEC,
        });
        let headers: Vec<_> = headers.iter().map(|h| (*h).to_owned()).collect();
        let data = vec![b'x'; size];
        let r = client.post_data(&server.url(&case), &headers, &data, &mut |_| true);
        assert_eq!(r.unwrap().status, 200);
        let head = server.requests.lock().unwrap()[0].clone();
        let lines = head.lines().skip(3).filter(|l| !l.is_empty());
        lines.map(str::to_owned).collect::<Vec<_>>()
    };
    let form = "Content-Type: application/x-www-form-urlencoded";
    let ask = "Expect: 100-continue";
    let one = "Content-Length: 1";
    let any = "Accept: */*";
    assert_eq!(request(&[], 1), [any, one, form]);
    assert_eq!(
        request(&["Content-Type: a", "Accept: b"], 1),
        ["Content-Type: a", "Accept: b", one]
    );
    assert_eq!(request(&[ask], 1), [any, ask, one, form]);
    let size = 1024 * 1024 + 1;
    let long = "Content-Length: 1048577";
    assert_eq!(request(&[], size), [any, long, form, ask]);
    assert_eq!(request(&["Expect:"], size), [any, long, form]);
}

#[test]
#[ignore = "needs $LIBCURL, and some minutes"]
fn same_patience_as_libcurl() {
    let lib = library();
    let head = "HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n";
    let slow = format!("{head}{}", "x".repeat(1000));
    let silent = Case {
        replies: vec![Reply::Drip(Vec::new(), 0)],
        ..Case::default()
    };
    let slow = Case {
        replies: vec![Reply::Drip(slow.into(), 200)],
        ..Case::default()
    };
    // Nobody takes these calls, and there is only room for one.
    let full = nix::sys::socket::socket(
        nix::sys::socket::AddressFamily::Inet,
        nix::sys::socket::SockType::Stream,
        nix::sys::socket::SockFlag::empty(),
        None,
    )
    .unwrap();
    let any = nix::sys::socket::SockaddrIn::new(127, 0, 0, 1, 0);
    nix::sys::socket::bind(full.as_raw_fd(), &any).unwrap();
    nix::sys::socket::listen(&full, nix::sys::socket::Backlog::new(0).unwrap()).unwrap();
    let address: nix::sys::socket::SockaddrIn =
        nix::sys::socket::getsockname(full.as_raw_fd()).unwrap();
    let port = address.port();
    let _calls: Vec<_> = (0..3)
        .map_while(|_| {
            TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(300))
                .ok()
        })
        .collect();
    let url = Some(format!("http://127.0.0.1:{port}/"));
    let busy = Case {
        url,
        replies: vec![close(OK)],
        ..Case::default()
    };

    let results: Vec<_> = std::thread::scope(|s| {
        let threads: Vec<_> = [("silent", silent), ("slow", slow), ("busy", busy)]
            .into_iter()
            .map(|(name, case)| {
                let time = |f: &dyn Fn(&Server, &Case) -> Outcome, case: &Case| {
                    let server = Server::new();
                    let start = std::time::Instant::now();
                    (f(&server, case).code, start.elapsed().as_secs_f32())
                };
                let c = case.clone();
                let t = s.spawn(move || time(&|s, c| theirs(lib, s, c), &c));
                let o = s.spawn(move || time(&ours, &case));
                (name, t, o)
            })
            .collect();
        let join = |t: std::thread::ScopedJoinHandle<'_, (CURLcode, f32)>| t.join().unwrap();
        threads
            .into_iter()
            .map(|(n, t, o)| (n, join(t), join(o)))
            .collect()
    });
    for (name, t, o) in results {
        println!(
            "{name}: curl gives up with {} after {:.1} s, ours with {} after {:.1} s",
            t.0, t.1, o.0, o.1
        );
        assert_eq!(t.0, o.0);
        assert!((t.1 - o.1).abs() < 3.0);
    }
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    fn pick(&mut self, of: &[&str]) -> String {
        of[self.below(of.len())].to_owned()
    }
}

fn random_answer(r: &mut Random) -> Vec<u8> {
    const STATUS: [&str; 16] = [
        "HTTP/1.1 200 OK",
        "HTTP/1.1 200 OK",
        "HTTP/1.1 200 OK",
        "HTTP/1.1 200 OK",
        "HTTP/1.0 200 OK",
        "HTTP/1.1 206 Partial",
        "HTTP/1.1 302 Found",
        "HTTP/1.1 304 Same",
        "HTTP/1.1 204 None",
        "HTTP/1.1 404 No",
        "HTTP/1.1 100 Go on",
        "HTTP/1.1 200",
        "HTTP/1.1 20",
        "HTTP/2 200",
        "HTTP/1.1  200 OK",
        "HTTP/1.1 2000 OK",
    ];
    const HEADERS: [&str; 26] = [
        "Content-Length: 5",
        "Content-Length: 5",
        "content-length: 5",
        "Content-Length:5",
        "Content-Length: 05",
        "Content-Length: 5, 5",
        "Content-Length: 5,6",
        "Content-Length: 3",
        "Content-Length: 0",
        "Content-Length: +5",
        "Content-Length: 5x",
        "Content-Length: 99999999999999999999",
        "Content-Length:",
        "Transfer-Encoding: chunked",
        "Transfer-Encoding: chunked",
        "transfer-encoding: Chunked",
        "Transfer-Encoding: gzip, chunked",
        "Connection: close",
        "Connection: keep-alive",
        "X: y",
        "X:y",
        "X",
        " folded",
        "ETag: \"x\"",
        "Last-Modified: x",
        "Location: /x",
    ];
    const BODIES: [&str; 16] = [
        "hello",
        "hello",
        "",
        "hell",
        "hello, world",
        "5\r\nhello\r\n0\r\n\r\n",
        "5\r\nhello\r\n0\r\n\r\n",
        "2\r\nhe\r\n3\r\nllo\r\n0\r\nX: y\r\n\r\n",
        "5\nhello\n0\n\n",
        "5 \r\nhello\r\n0\r\n\r\n",
        "5\r\nhello0\r\n\r\n",
        "0\r\n\r\n",
        "0\r\n",
        "-1\r\n",
        "5\r\nhel",
        "0x5\r\nhello\r\n0\r\n\r\n",
    ];
    let end = if r.below(8) == 0 { "\n" } else { "\r\n" };
    let mut s = String::new();
    for _ in 0..=usize::from(r.below(10) == 0) {
        s += &(r.pick(&STATUS) + end);
        for _ in 0..r.below(4) {
            s += &(r.pick(&HEADERS) + end);
        }
        s += end;
    }
    let mut bytes = (s + &r.pick(&BODIES)).into_bytes();
    // curl takes nearly everything for a first line, if it only has HTTP in it.
    let first = bytes.iter().position(|c| *c == b'\n').unwrap_or(0) + 1;
    if r.below(6) == 0 {
        bytes.truncate(r.below(bytes.len()));
    }
    if r.below(8) == 0 && bytes.len() > first {
        let n = first + r.below(bytes.len() - first);
        bytes[n] = b"\0\n :;0\xff"[r.below(7)];
    }
    bytes
}

#[test]
#[ignore = "needs $LIBCURL"]
fn same_answers_as_libcurl() {
    let lib = library();
    let server = Server::new();
    let n: usize = std::env::var("N").map_or(20_000, |n| n.parse().unwrap());
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let (mut n_ok, mut n_cut, mut differences) = (0, 0, Vec::new());
    for _ in 0..n {
        let answer = random_answer(&mut random);
        // With one of its own, curl takes nearly anything for the end of the header.
        if answer.windows(2).any(|w| w[0] == b'\r' && w[1] != b'\n') || answer.ends_with(b"\r") {
            continue;
        }
        let case = get(vec![close(&answer), close(OK)]);
        let (mut t, o) = (theirs(lib, &server, &case), ours(&server, &case));
        n_ok += usize::from(t.code == CURLE_OK);
        let ends =
            answer.windows(2).any(|w| w == b"\n\n") || answer.windows(3).any(|w| w == b"\n\r\n");
        let is_cut = !matches!(t.headers.last(), Some((_, l)) if l == "\n" || l == "\r\n");
        // curl reads the last line only after its verdict, as the next could be more of it.
        let same_headers = t.headers.starts_with(&o.headers);
        if (!ends || is_cut) && ![CURLE_OK, t.code].contains(&o.code) && same_headers {
            // For ours that is always an error.
            n_cut += 1;
            continue;
        }
        if t.code == o.code && t.code != CURLE_OK && t.headers.starts_with(&o.headers) {
            // Something of a second answer that is none
            t.headers.truncate(o.headers.len());
        }
        if t != o && differences.len() < 40 {
            differences.push(format!(
                "{}:\n  curl: {t:?}\n  ours: {o:?}",
                String::from_utf8_lossy(&answer).escape_debug()
            ));
        }
    }
    println!(
        "{n} answers, {n_ok} of them good for curl, {n_cut} end in the header, {} differ",
        differences.len()
    );
    assert!(differences.is_empty(), "\n{}", differences.join("\n"));
}

#[test]
#[ignore = "needs $LIBCURL"]
fn same_dates_as_libcurl() {
    const PARTS: [&str; 40] = [
        "Sun",
        "sunday",
        "Mon",
        "Wedn",
        "Wednesday",
        "Nov",
        "nov",
        "November",
        "Jan",
        "Dec",
        "GMT",
        "gmt",
        "CET",
        "CEST",
        "Z",
        "J",
        "EST",
        "UT",
        "XYZ",
        "6",
        "06",
        "31",
        "32",
        "0",
        "94",
        "70",
        "71",
        "1994",
        "2026",
        "1582",
        "08:49:37",
        "8:49",
        "24:00",
        "23:59:60",
        "19941106",
        "20040012",
        "+0100",
        "-0730",
        "+1500",
        "1400",
    ];
    const BETWEEN: [&str; 9] = [" ", " ", " ", ", ", "-", "/", ".", "", "  "];
    let lib = library();
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let mut n_ok = 0;
    const N: usize = 1_000_000;
    for _ in 0..N {
        let mut s = String::new();
        for _ in 0..=random.below(8) {
            s += &random.pick(&PARTS);
            s += &random.pick(&BETWEEN);
        }
        let c = CString::new(s.as_str()).unwrap();
        // SAFETY: a string, and nothing for the time, which is not used.
        let theirs = unsafe { (lib.curl_getdate)(c.as_ptr(), std::ptr::null()) };
        n_ok += usize::from(theirs != -1);
        assert_eq!(date::parse(&s).unwrap_or(-1), theirs, "{s:?}");
    }
    println!("{N} dates, {n_ok} of them valid");
}
