//! Without libcrypto nobody can say whom to trust, so there is no TLS. This is a program of its own, as a library stays loaded.

use std::io::ErrorKind;
use std::net::TcpListener;

use sd_basic::dlfcn_util::block_dlopen;
use sd_basic::time::USEC_PER_SEC;
use sd_http::http_client::{Client, ClientOptions, TlsFiles};

/// Not even to a server that may be anybody.
#[cfg(not(crypto_in_rust))]
#[test]
fn https_fails_without_libcrypto() {
    block_dlopen();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}/", server.local_addr().unwrap());
    let trust = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../sd-tls/src/tests/pki/ca.crt"
    );
    for trust in [Some(trust.to_owned()), None] {
        let mut client = Client::new(ClientOptions {
            user_agent: "test".into(),
            tls: TlsFiles {
                client: None,
                trust,
            },
            timeout: 10 * USEC_PER_SEC,
        });
        let e = client.post_data(&url, &[], b"secret", &mut |_| true);
        assert_eq!(
            e.unwrap_err(),
            "Certificates cannot be checked, since neither libcrypto.so.4 nor libcrypto.so.3 can be loaded"
        );
        // Nothing has been sent.
        let (socket, _) = server.accept().unwrap();
        socket.set_nonblocking(true).unwrap();
        let r = std::io::Read::read(&mut &socket, &mut [0; 100]);
        assert!(matches!(&r, Ok(0)) || r.is_err_and(|e| e.kind() == ErrorKind::WouldBlock));
    }
}
