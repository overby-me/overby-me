//! The server and the client talking to each other, with and without TLS.

use std::io::Write as _;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;

use sd_basic::hexdecoct::base64mem_full;
use sd_event::EventLoop;

use super::*;
use crate::http_client::{Client, ClientOptions, TlsFiles, Upload};
use crate::microhttpd_util::{check_permissions, mhd_respond};

macro_rules! pki {
    ($name:literal) => {
        include_bytes!(concat!("../../../sd-tls/src/tests/pki/", $name))
    };
}

#[path = "tlsfuzzer.rs"]
mod tlsfuzzer;

/// Answers with what it was sent, and with who sent it.
struct Echo {
    /// Does neither, so that all of the answer fits into one record.
    is_silent: bool,
    event: EventLoop<Self>,
    http: HttpServer<Self>,
}

impl HasEventLoop for Echo {
    fn event_loop(&mut self) -> &mut EventLoop<Self> {
        &mut self.event
    }
}

/// Counts to ten, waiting for a pipe in between.
struct Counter {
    n: u32,
    pipe: (OwnedFd, OwnedFd),
    waited: bool,
}

impl BodyReader for Counter {
    fn read(&mut self, _: usize) -> Read {
        if self.n == 10 {
            return Read::End;
        }
        if self.n == 5 && !self.waited {
            self.waited = true;
            return Read::Wait {
                fd: self.pipe.0.as_raw_fd(),
                events: libc::EPOLLIN as u32,
                until: USEC_INFINITY,
            };
        }
        if self.n == 4 {
            nix::unistd::write(&self.pipe.1, b"x").unwrap();
        }
        self.n += 1;
        Read::Data(format!("{}\n", self.n).into_bytes())
    }
}

impl HttpHandler for Echo {
    type Context = Vec<u8>;

    fn http_server(&mut self) -> &mut HttpServer<Self> {
        &mut self.http
    }

    fn http_request(
        &mut self,
        peer: &Peer<'_>,
        r: &Request,
        data: &[u8],
        context: &mut Option<Vec<u8>>,
    ) -> Action {
        let Some(received) = context else {
            if r.url == "/refuse" {
                return mhd_respond(404, "Not found.");
            }
            *context = Some(Vec::new());
            return Action::Continue;
        };
        if !data.is_empty() {
            received.extend_from_slice(data);
            return if r.url == "/break" {
                mhd_respond(400, "Too late.")
            } else {
                Action::Continue
            };
        }
        let body = match r.url.as_str() {
            _ if self.is_silent => Body::Bytes(Vec::new()),
            "/count" => Body::Reader(Box::new(Counter {
                n: 0,
                pipe: nix::unistd::pipe().unwrap(),
                waited: false,
            })),
            _ => {
                let name = match peer.tls.map(|_| check_permissions(peer)) {
                    None => "somebody".into(),
                    Some(Ok(name)) => name,
                    Some(Err(response)) => return response,
                };
                let mut body = format!(
                    "{name} sent {} bytes, {:?}\n",
                    received.len(),
                    r.header("X-Test")
                )
                .into_bytes();
                body.extend_from_slice(received);
                Body::Bytes(body)
            }
        };
        Action::Respond(Response {
            status: 202,
            headers: vec![("Content-Type", "text/plain".into())],
            body,
        })
    }
}

struct Server {
    address: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    fn start(tls: Option<ServerTls>, strict: bool) -> Self {
        Self::start_as(tls, strict, false)
    }

    fn start_as(tls: Option<ServerTls>, strict: bool, is_silent: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut m = Echo {
                is_silent,
                event: EventLoop::new().unwrap(),
                http: HttpServer::default(),
            };
            let options = DaemonOptions {
                tls,
                strict,
                memory_limit: DEFAULT_MEMORY_LIMIT,
            };
            start_daemon(&mut m, listener.into(), options).unwrap();
            while !stopped.load(Ordering::SeqCst) {
                sd_event::run(&mut m, 20_000).unwrap();
            }
        });
        Self {
            address,
            stop,
            thread: Some(thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    /// What comes back for something that is not necessarily HTTP, without the date.
    fn raw(&self, request: &str) -> String {
        let mut s = TcpStream::connect(self.address).unwrap();
        s.write_all(request.as_bytes()).unwrap();
        s.shutdown(std::net::Shutdown::Write).unwrap();
        let mut answer = String::new();
        let _ = s.read_to_string(&mut answer);
        answer
            .split_inclusive("\r\n")
            .filter(|l| !l.starts_with("Date: "))
            .collect()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.take().unwrap().join().unwrap();
    }
}

fn client(tls: TlsFiles) -> Client {
    Client::new(ClientOptions {
        user_agent: "test".into(),
        tls,
        timeout: 20 * USEC_PER_SEC,
    })
}

/// Sends the pieces, each in a chunk of its own.
fn post(
    c: &mut Client,
    url: &str,
    pieces: &[&[u8]],
) -> std::result::Result<(u16, Vec<u8>), String> {
    let mut pieces = pieces.iter();
    let headers = [
        "Transfer-Encoding: chunked".to_owned(),
        "X-Test: 5".to_owned(),
    ];
    let r = c.post(url, &headers, &mut |_| {
        pieces
            .next()
            .map_or(Upload::End, |p| Upload::Data(p.to_vec()))
    })?;
    Ok((r.status, r.body))
}

#[test]
fn uploads() {
    let server = Server::start(None, true);
    let mut c = client(TlsFiles::default());
    let expected = |n: usize, data: &str| {
        Ok((
            202,
            format!("somebody sent {n} bytes, Some(\"5\")\n{data}").into_bytes(),
        ))
    };

    assert_eq!(post(&mut c, &server.url("/"), &[]), expected(0, ""));
    // The same connection again
    assert_eq!(
        post(&mut c, &server.url("/"), &[b"foo", b"bar"]),
        expected(6, "foobar")
    );

    // Refused before anything was sent, which ends the connection.
    let mut asked = false;
    let r = c.post(
        &server.url("/refuse"),
        &["Transfer-Encoding: chunked".into()],
        &mut |_| {
            asked = true;
            Upload::End
        },
    );
    assert_eq!(
        r.map(|r| (r.status, r.body)),
        Ok((404, b"Not found.\n".to_vec()))
    );
    assert!(!asked);

    assert_eq!(post(&mut c, &server.url("/"), &[b"x"]), expected(1, "x"));
    // As in libmicrohttpd one cannot answer in the middle of the body.
    assert!(post(&mut c, &server.url("/break"), &[b"x", b"y"]).is_err());

    // More than fits into any buffer, of which the client keeps only the beginning.
    let big = vec![b'a'; 60_000];
    let (status, body) = post(&mut c, &server.url("/"), &[&big[..]; 50]).unwrap();
    assert_eq!(status, 202);
    assert!(body.starts_with(b"somebody sent 3000000 bytes"));

    let r = c.post(
        &server.url("/"),
        &["Transfer-Encoding: chunked".into()],
        &mut |_| Upload::Abort,
    );
    assert_eq!(r.unwrap_err(), "operation aborted by callback");
}

/// A body whose length is known, as CURLOPT_POSTFIELDS has it.
#[test]
fn uploads_with_a_length() {
    let server = Server::start(None, true);
    let mut c = client(TlsFiles::default());
    // The last one is so large that the server is asked first.
    for size in [0, 3, 2 * 1024 * 1024] {
        let data = vec![0x61; size];
        let mut answer = Vec::new();
        let mut write = |d: &[u8]| {
            answer.extend_from_slice(d);
            true
        };
        let r = c
            .post_data(&server.url("/"), &["X-Test: 5".into()], &data, &mut write)
            .unwrap();
        assert_eq!((r.status, r.body.len()), (202, 0));
        let expected = format!("somebody sent {size} bytes, Some(\"5\")\n");
        assert_eq!(answer.len(), expected.len() + size);
        assert!(answer.starts_with(expected.as_bytes()));
    }
    let e = c
        .post_data(&server.url("/"), &[], b"x", &mut |_| false)
        .unwrap_err();
    assert!(
        e.starts_with("Failure writing output to destination"),
        "{e}"
    );
}

#[test]
fn stale_connection_is_replaced() {
    let mut c = client(TlsFiles::default());
    let address = {
        let server = Server::start(None, true);
        assert!(post(&mut c, &server.url("/"), &[b"x"]).is_ok());
        server.address
    };
    let listener = TcpListener::bind(address).unwrap();
    let thread = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut buf = [0; 4096];
        assert!(s.read(&mut buf).unwrap() > 0);
        s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .unwrap();
        while s.read(&mut buf).is_ok_and(|n| n > 0) {}
    });
    assert_eq!(
        post(&mut c, &format!("http://{address}/"), &[b"x"]),
        Ok((200, b"ok".to_vec()))
    );
    drop(c);
    thread.join().unwrap();
}

#[test]
fn servers_that_misbehave() {
    // What the server says at once, and what the client makes of it.
    let ask = |answer: &'static str| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let (done, wait) = mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0; 4096];
            assert!(s.read(&mut buf).unwrap() > 0);
            s.write_all(answer.as_bytes()).unwrap();
            s.shutdown(std::net::Shutdown::Write).unwrap();
            let _ = wait.recv();
        });
        let r = post(&mut client(TlsFiles::default()), &url, &[b"x"]);
        done.send(()).unwrap();
        thread.join().unwrap();
        r.map(|(status, body)| (status, String::from_utf8(body).unwrap()))
    };
    let error = |s: &str| Err(s.to_owned());
    assert_eq!(ask(""), error("Empty reply from server"));
    assert_eq!(
        ask("hello world\r\n"),
        error("Received HTTP/0.9 when not allowed")
    );
    assert_eq!(
        ask("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nabc"),
        error("end of response with 2 bytes missing")
    );
    assert_eq!(
        ask("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc"),
        error("transfer closed with outstanding read data remaining")
    );
    assert_eq!(
        ask("HTTP/1.0 200 OK\n\nuntil the end"),
        Ok((200, "until the end".into()))
    );
    assert_eq!(
        ask(
            "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 500 Oops\r\nTransfer-Encoding: chunked\r\n\r\n2;x=y\r\nno\r\n0\r\nA: b\r\n\r\n"
        ),
        Ok((500, "no".into()))
    );
}

#[test]
fn bodies_step_by_step() {
    let server = Server::start(None, false);
    let numbers = |sep: &str| (1..=10).map(|n| format!("{n}{sep}")).collect::<String>();
    let chunks: String = (1..=10)
        .map(|n| format!("{:X}\r\n{n}\n\r\n", if n == 10 { 3 } else { 2 }))
        .collect();
    assert_eq!(
        server.raw("GET /count HTTP/1.1\r\nHost: x\r\n\r\n"),
        format!(
            "HTTP/1.1 202 Accepted\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\n\r\n{chunks}0\r\n\r\n"
        )
    );
    // Those who do not know about chunks see from the end of the connection that this is all.
    assert_eq!(
        server.raw("GET /count HTTP/1.0\r\n\r\n"),
        format!(
            "HTTP/1.1 202 Accepted\r\nConnection: close\r\nContent-Type: text/plain\r\n\r\n{}",
            numbers("\n")
        )
    );
}

#[test]
fn several_requests_at_once() {
    let server = Server::start(None, true);
    let answer = server.raw(
        "\r\nPOST /a HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\nhi\
         HEAD /b HTTP/1.1\r\nHost: x\r\n\r\n\
         POST /c HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n1 ;x\r\n!\r\n0\r\nT: 1\r\n\r\n",
    );
    let parts = [
        "HTTP/1.1 202 Accepted\r\nContent-Type: text/plain\r\nContent-Length: 28\r\n\r\nsomebody sent 2 bytes, None\n",
        "hi",
        "HTTP/1.1 202 Accepted\r\nContent-Type: text/plain\r\nContent-Length: 28\r\n\r\n",
        "HTTP/1.1 202 Accepted\r\nConnection: close\r\nContent-Type: text/plain\r\nContent-Length: 29\r\n\r\n",
        "somebody sent 1 bytes, None\n!",
    ];
    assert_eq!(
        answer,
        parts.concat().replacen("Length: 28", "Length: 30", 1)
    );
}

#[test]
fn bad_requests() {
    let server = Server::start(None, true);
    let status = |r: &str| {
        server
            .raw(r)
            .split(' ')
            .nth(1)
            .map(str::to_owned)
            .unwrap_or_default()
    };
    let chunked = "POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n";
    for (request, expected) in [
        ("GET / HTTP/1.1\r\n\r\n".to_owned(), "400"),
        ("GET / HTTP/3.0\r\n\r\n".into(), "505"),
        (format!("{chunked}x\r\n"), "400"),
        (format!("{chunked}1\r\nab"), "400"),
        (format!("{chunked}fffffffffffffffff\r\n"), "413"),
        (format!("{chunked}1;{}", "x".repeat(40_000)), "413"),
        (format!("{chunked}0\r\nbad\r\n\r\n"), "400"),
        (
            format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "x".repeat(40_000)),
            "431",
        ),
        (
            format!("GET /{} HTTP/1.1\r\n\r\n", "x".repeat(40_000)),
            "414",
        ),
        (
            format!("GET / HTTP/1.1\r\n{}\r\n", "A: b\r\n".repeat(1000)),
            "431",
        ),
        // Not HTTP, no answer
        ("\r\n\r\n\r\n".into(), ""),
        ("x".repeat(40_000), ""),
        ("GET / HTTP/1.1\r\nHost".into(), ""),
    ] {
        assert_eq!(status(&request), expected, "{:.60?}", request);
    }
}

fn pem(label: &str, der: &[u8]) -> String {
    format!(
        "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
        base64mem_full(der, Some(64))
    )
}

/// What each library says about keys that ring does not know, or thinks too short.
#[test]
fn keys_for_libcrypto() {
    if sd_shared::crypto_util::dlopen_libcrypto(sd_basic::log::LOG_DEBUG).is_err() {
        eprintln!("There is no libcrypto, skipping.");
        return;
    }
    let directory =
        std::env::temp_dir().join(format!("test-journal-remote-keys-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let file = |name: &str, contents: &[u8]| {
        let path = directory.join(name);
        std::fs::write(&path, contents).unwrap();
        path.to_str().unwrap().to_owned()
    };
    // Each signs itself, and is trusted by both sides.
    const PKCS8: &str = "PRIVATE KEY";
    let keys: [(&str, &[u8], &[u8]); 4] = [
        (
            "EC PRIVATE KEY",
            pki!("self-p521.sec1"),
            pki!("self-p521.crt"),
        ),
        (PKCS8, pki!("self-ed448.pkcs8"), pki!("self-ed448.crt")),
        (PKCS8, pki!("self-pss.pkcs8"), pki!("self-pss.crt")),
        (
            "RSA PRIVATE KEY",
            pki!("self-rsa1024.pkcs1"),
            pki!("self-rsa1024.crt"),
        ),
    ];
    for (label, key, certificate) in keys {
        let key = pem(label, key);
        let tls = ServerTls::new(key.as_bytes(), certificate, Some(certificate)).unwrap();
        let server = Server::start(Some(tls), true);
        let url = format!("https://localhost:{}/", server.address.port());
        let trust = file("trust", certificate);
        let send = |client_files| {
            let tls = TlsFiles {
                client: client_files,
                trust: Some(trust.clone()),
            };
            post(&mut client(tls), &url, &[b"x"]).map(|(status, _)| status)
        };
        let files = Some((file("key", key.as_bytes()), trust.clone()));
        if label == "RSA PRIVATE KEY" {
            // The server would take it, but curl neither sends nor accepts it.
            let e = send(files).unwrap_err();
            assert!(e.contains("0A00018F:SSL routines::ee key too small"), "{e}");
            assert_eq!(
                send(None).unwrap_err(),
                "SSL certificate OpenSSL verify result: EE certificate key too weak (66)"
            );
        } else {
            assert_eq!(send(files), Ok(202), "{certificate:?}");
            assert_eq!(send(None), Ok(401), "{certificate:?}");
        }
    }
    std::fs::remove_dir_all(directory).unwrap();
}

/// The keys are not secret, they were made for these tests. They come without the PEM format, which they get
/// here, so that all of its variants are covered.
#[test]
fn tls_with_client_certificates() {
    let directory =
        std::env::temp_dir().join(format!("test-journal-remote-tls-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let file = |name: &str, contents: &[u8]| {
        let path = directory.join(name);
        std::fs::write(&path, contents).unwrap();
        path.to_str().unwrap().to_owned()
    };
    let server_key = pem("PRIVATE KEY", pki!("server.pkcs8"));
    let tls = ServerTls::new(
        server_key.as_bytes(),
        pki!("server.crt"),
        Some(pki!("ca.crt")),
    )
    .unwrap();
    let server = Server::start(Some(tls), true);
    let url = format!("https://localhost:{}/", server.address.port());

    let ca = file("ca.crt", pki!("ca.crt"));
    let other_ca = file("other-ca.crt", pki!("other-ca.crt"));
    let pair = |name: &str, label, key: &[u8], certificate: &[u8]| {
        (
            file(&format!("{name}.key"), pem(label, key).as_bytes()),
            file(&format!("{name}.crt"), certificate),
        )
    };
    let rsa = pair(
        "rsa",
        "RSA PRIVATE KEY",
        pki!("client.pkcs1"),
        pki!("client.crt"),
    );
    let ec = pair(
        "ec",
        "EC PRIVATE KEY",
        pki!("client-ec.sec1"),
        pki!("client-ec.crt"),
    );
    let other = pair(
        "other",
        "PRIVATE KEY",
        pki!("client-other.pkcs8"),
        pki!("client-other.crt"),
    );

    let send = |client_files: Option<&(String, String)>, trust: Option<&String>| {
        let mut c = client(TlsFiles {
            client: client_files.cloned(),
            trust: trust.cloned(),
        });
        // Twice, since a resumed session has to know the client as well.
        let first = post(&mut c, &url, &[b"x"]);
        let mut c2 = client(TlsFiles {
            client: client_files.cloned(),
            trust: trust.cloned(),
        });
        assert_eq!(post(&mut c2, &url, &[b"x"]), first);
        first.map(|(status, body)| (status, String::from_utf8(body).unwrap()))
    };
    let accepted = |name: &str| {
        Ok((
            202,
            format!("C=CZ,L=Brno,O=Foo\\, Inc.,OU=Bar,CN={name} sent 1 bytes, Some(\"5\")\nx"),
        ))
    };
    let unauthorized = |message: &str| Ok((401, format!("{message}\n")));

    assert_eq!(send(Some(&rsa), Some(&ca)), accepted("Test Client"));
    assert_eq!(send(Some(&ec), None), accepted("EC Client"));
    assert_eq!(
        send(None, Some(&ca)),
        unauthorized("Authorization through certificate is required")
    );
    let not_signed = "Client certificate not signed by recognized authority";
    assert_eq!(send(Some(&other), Some(&ca)), unauthorized(not_signed));

    let error = |s: &str| Err(s.to_owned());
    let wrong =
        "SSL certificate OpenSSL verify result: unable to get local issuer certificate (20)";
    assert_eq!(send(Some(&rsa), Some(&other_ca)), error(wrong));
    let mixed = (rsa.0.clone(), ec.1.clone());
    assert_eq!(
        send(Some(&mixed), Some(&ca)),
        error("Private key does not match the certificate public key")
    );

    // Neither side takes the other one for what it is not.
    assert!(
        post(
            &mut client(TlsFiles::default()),
            &url.replace("https", "http"),
            &[b"x"]
        )
        .is_err()
    );
    let plain = Server::start(None, true);
    assert!(
        post(
            &mut client(TlsFiles::default()),
            &plain.url("/").replace("http", "https"),
            &[b"x"]
        )
        .is_err()
    );

    std::fs::remove_dir_all(directory).unwrap();
}
