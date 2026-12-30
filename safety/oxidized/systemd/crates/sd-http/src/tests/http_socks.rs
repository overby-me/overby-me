//! The bytes and messages are those of curl 8.23.

use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;

use rustls::ServerConnection;
use sd_basic::hexdecoct::base64mem_full;
use sd_basic::time::{USEC_PER_SEC, now, usec_add};

use super::*;
use crate::tls::{ServerTls, client_config};
use crate::x509::TrustStore;

/// Connects to `host`:80 through a proxy that expects and says the given things in turn.
fn dialog(
    kind: ProxyKind,
    user: &str,
    host: &str,
    script: &[(&[u8], &[u8])],
) -> Result<(), String> {
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    ours.set_nonblocking(true).unwrap();
    let script: Vec<(Vec<u8>, Vec<u8>)> = script
        .iter()
        .map(|(a, b)| (a.to_vec(), b.to_vec()))
        .collect();
    let proxy = std::thread::spawn(move || {
        for (expected, answer) in script {
            let mut got = vec![0; expected.len()];
            theirs.read_exact(&mut got).unwrap();
            assert_eq!(got, expected);
            theirs.write_all(&answer).unwrap();
        }
    });
    let mut transport = Transport::new(OwnedFd::from(ours));
    let proxy_url = Proxy {
        kind,
        url: Url::parse(&format!("http://{user}proxy")).unwrap(),
        path: None,
    };
    let url = Url::parse(&format!("http://{host}")).unwrap();
    let start = now(libc::CLOCK_MONOTONIC);
    let deadline = usec_add(start, 10 * USEC_PER_SEC);
    let r = connect(&mut transport, &proxy_url, &url, start, deadline);
    proxy.join().unwrap();
    r
}

#[test]
fn version_4() {
    let good: &[u8] = &[0, 90, 0, 0, 0, 0, 0, 0];
    let request = b"\x04\x01\x00\x50\x7f\x00\x00\x01me\0";
    let r = dialog(ProxyKind::Socks4, "me:x@", "localhost", &[(request, good)]);
    assert_eq!(r, Ok(()));
    let request = b"\x04\x01\x00\x50\x00\x00\x00\x01\0example.org\0";
    let r = dialog(ProxyKind::Socks4a, "", "example.org", &[(request, good)]);
    assert_eq!(r, Ok(()));

    let bad = [(&request[..], &[0, 91, 1, 2, 10, 0, 0, 1][..])];
    assert_eq!(
        dialog(ProxyKind::Socks4a, "", "example.org", &bad).unwrap_err(),
        "[SOCKS] cannot complete SOCKS4 connection to 10.0.0.1:258. (91), request rejected or failed."
    );
    assert_eq!(
        dialog(ProxyKind::Socks4, "", "[::1]", &[]).unwrap_err(),
        "SOCKS4 connection to ::1 not supported"
    );
}

#[test]
fn version_5() {
    let hello: (&[u8], &[u8]) = (&[5, 1, 0], &[5, 0]);
    let name: &[u8] = b"\x05\x01\x00\x03\x0bexample.org\x00\x50";
    let run = |answer: &[u8]| {
        dialog(
            ProxyKind::Socks5h,
            "",
            "example.org",
            &[hello, (name, answer)],
        )
    };
    assert_eq!(run(&[5, 0, 0, 1, 1, 2, 3, 4, 0, 80]), Ok(()));
    assert_eq!(run(b"\x05\x00\x00\x03\x01a\x00\x50"), Ok(()));
    assert_eq!(
        run(&[5, 2, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap_err(),
        "cannot complete SOCKS5 connection to example.org. (2)"
    );
    assert_eq!(
        run(&[4, 0, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap_err(),
        "SOCKS5 reply has wrong version, version should be 5."
    );
    assert_eq!(
        run(&[5, 0, 0, 3, 200, 0]).unwrap_err(),
        "Failed to receive SOCKS response, proxy closed connection"
    );

    // An address stays one, and localhost is the one of IPv6 first.
    let good: &[u8] = &[5, 0, 0, 1, 1, 2, 3, 4, 0, 80];
    let v4: &[u8] = &[5, 1, 0, 1, 127, 0, 0, 1, 0, 80];
    let r = dialog(ProxyKind::Socks5h, "", "127.0.0.1", &[hello, (v4, good)]);
    assert_eq!(r, Ok(()));
    let mut v6 = vec![5, 1, 0, 4];
    v6.extend([0; 15]);
    v6.extend([1, 0, 80]);
    let r = dialog(ProxyKind::Socks5, "", "localhost", &[hello, (&v6, good)]);
    assert_eq!(r, Ok(()));

    let password: (&[u8], &[u8]) = (&[5, 2, 0, 2], &[5, 2]);
    let login = b"\x01\x02me\x03p:w";
    let user = "me:p%3aw@";
    let steps = [password, (&login[..], &[1, 0][..]), (v4, good)];
    let r = dialog(ProxyKind::Socks5h, user, "127.0.0.1", &steps);
    assert_eq!(r, Ok(()));
    let r = dialog(
        ProxyKind::Socks5h,
        user,
        "127.0.0.1",
        &[password, (login, &[1, 1])],
    );
    assert_eq!(
        r.unwrap_err(),
        "User was rejected by the SOCKS5 server (1 1)."
    );
    for (answer, message) in [
        ([5, 255], "No authentication method was acceptable."),
        (
            [5, 128],
            "Unknown SOCKS5 mode attempted to be used by server.",
        ),
        (
            [4, 0],
            "Received invalid version in initial SOCKS5 response.",
        ),
    ] {
        let r = dialog(ProxyKind::Socks5, "", "127.0.0.1", &[(&[5, 1, 0], &answer)]);
        assert_eq!(r.unwrap_err(), message);
    }
}

fn server_key() -> String {
    let der = include_bytes!("../../../sd-tls/src/tests/pki/server.pkcs8");
    let der = base64mem_full(der, Some(64));
    format!("-----BEGIN PRIVATE KEY-----\n{der}\n-----END PRIVATE KEY-----\n")
}

/// Like the connection to a server through a proxy that is spoken to with TLS.
#[test]
fn tls_within_tls() {
    let ca = include_bytes!("../../../sd-tls/src/tests/pki/ca.crt");
    let tls = ServerTls::new(
        server_key().as_bytes(),
        include_bytes!("../../../sd-tls/src/tests/pki/server.crt"),
        None,
    )
    .unwrap();
    let pair = || {
        let (a, b) = UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        b.set_nonblocking(true).unwrap();
        (OwnedFd::from(a), OwnedFd::from(b))
    };
    let client = || {
        let trust = TrustStore::from_pem(ca);
        let config = client_config("localhost", None, trust, false).unwrap();
        rustls::ClientConnection::new(config, "localhost".try_into().unwrap()).unwrap()
    };
    let server = |fd| Transport::server(fd, ServerConnection::new(tls.config.clone()).unwrap());

    // The proxy hands on what comes to the server, and the reverse.
    let (ours, theirs) = pair();
    let (upstream, origin) = pair();
    let mut proxy = [server(theirs), Transport::new(upstream)];
    let mut origin = server(origin);
    let mut t = Transport::client(Transport::client(Transport::new(ours), client()), client());

    let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let mut echo = vec![Vec::new(), Vec::new()];
    let (mut request, mut at_origin, mut answer) = (data.clone(), Vec::new(), Vec::new());
    let ok = |r: Result<Progress, TransportError>| assert_ne!(r.unwrap(), Progress::End);
    for _ in 0..100_000 {
        ok(t.write(&mut request));
        for (from, to) in [(0, 1), (1, 0)] {
            ok(proxy[from].read(&mut echo[to]));
            ok(proxy[to].write(&mut echo[to]));
        }
        ok(origin.read(&mut at_origin));
        ok(origin.write(&mut at_origin));
        ok(t.read(&mut answer));
        if answer.len() == data.len() {
            break;
        }
    }
    assert!(answer == data, "{} bytes of {}", answer.len(), data.len());
    assert!(t.flushed());
}

/// tlsfuzzer: an alert between the two halves of a ClientHello, "Single interleaved ClientHello fragment"
#[test]
fn an_error_is_no_goodbye() {
    let tls = ServerTls::new(
        server_key().as_bytes(),
        include_bytes!("../../../sd-tls/src/tests/pki/server.crt"),
        None,
    )
    .unwrap();
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    ours.set_nonblocking(true).unwrap();
    let connection = ServerConnection::new(tls.config).unwrap();
    let mut server = Transport::server(OwnedFd::from(ours), connection);
    let half = [22, 3, 1, 0, 6, 1, 0, 0, 100, 3, 3];
    let alert = [21, 3, 1, 0, 2, 1, 90];
    theirs.write_all(&[&half[..], &alert].concat()).unwrap();
    assert!(matches!(
        server.read(&mut Vec::new()),
        Err(TransportError::Tls(_))
    ));
    server.shutdown();
    let mut answer = Vec::new();
    theirs.read_to_end(&mut answer).unwrap();
    // Nothing, or something that is fatal.
    assert!(answer.is_empty() || answer[5] == 2, "{answer:?}");
}

/// What a proxy says before it hangs up. The first byte says which kind it is, and whether it wants a password.
#[test]
#[ignore = "takes long"]
fn fuzz_socks() {
    const KINDS: [ProxyKind; 4] = [
        ProxyKind::Socks4,
        ProxyKind::Socks4a,
        ProxyKind::Socks5,
        ProxyKind::Socks5h,
    ];
    let url = Url::parse("http://127.0.0.1").unwrap();
    fuzz_harness::Target::without_corpus("fuzz-socks")
        .seeds([
            &b"\x00\x00\x5a\0\0\0\0\0\0"[..],
            b"\x02\x05\x00\x05\0\0\x01\x01\x02\x03\x04\0\x50",
            b"\x07\x05\x02\x01\x00\x05\0\0\x03\x01a\0\x50",
        ])
        .run(|data| {
            let Some((first, data)) = data.split_first() else {
                return;
            };
            let user = if first & 4 != 0 { "me:x@" } else { "" };
            let proxy = Proxy {
                kind: KINDS[usize::from(first & 3)],
                url: Url::parse(&format!("http://{user}proxy")).unwrap(),
                path: None,
            };
            let (ours, mut theirs) = UnixStream::pair().unwrap();
            ours.set_nonblocking(true).unwrap();
            theirs.write_all(data).unwrap();
            theirs.shutdown(std::net::Shutdown::Write).unwrap();
            let start = now(libc::CLOCK_MONOTONIC);
            let deadline = usec_add(start, 60 * USEC_PER_SEC);
            let _ = connect(
                &mut Transport::new(ours.into()),
                &proxy,
                &url,
                start,
                deadline,
            );
        });
}
