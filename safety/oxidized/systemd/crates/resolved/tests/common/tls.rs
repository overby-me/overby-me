//! Servers for DNS-over-TLS by the program of OpenSSL.

use std::fs;
use std::net::SocketAddrV4;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// A TLS server by `openssl s_server`, whose standard input and output have what clients write and read in the clear.
pub struct TlsServer {
    pub child: Child,
    pub plain: UnixStream,
}

impl TlsServer {
    pub fn start(address: SocketAddrV4, certificate: &Certificate, connections: u32) -> Self {
        let (plain, tls) = UnixStream::pair().unwrap();
        let output = tls.try_clone().unwrap();
        let mut command = Command::new("openssl");
        command
            .args(["s_server", "-accept", &address.to_string()])
            .arg("-key")
            .arg(&certificate.key)
            .arg("-cert")
            .arg(&certificate.cert)
            .args(["-quiet", "-naccept", &connections.to_string()])
            .args(["-msg", "-msgfile"])
            .arg(certificate.messages())
            .stdin(Stdio::from(OwnedFd::from(tls)))
            .stdout(Stdio::from(OwnedFd::from(output)));
        Self {
            child: command.spawn().expect("the 'openssl' command"),
            plain,
        }
    }
}

impl Drop for TlsServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Self signed. C has one in its test data, this one is made each time.
pub struct Certificate {
    directory: PathBuf,
    pub cert: PathBuf,
    key: PathBuf,
}

impl Certificate {
    pub fn new() -> Option<Self> {
        let directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("resolved-stream-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let (cert, key) = (directory.join("cert.pem"), directory.join("key.pem"));
        let config = directory.join("openssl.cnf");
        fs::write(
            &config,
            "[req]\ndistinguished_name=dn\nprompt=no\nx509_extensions=ext\n[dn]\nCN=dns.example.com\n\
             [ext]\nsubjectAltName=DNS:dns.example.com,IP:127.0.0.1\nbasicConstraints=critical,CA:TRUE\n",
        )
        .unwrap();
        let output = Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "ec",
                "-pkeyopt",
                "ec_paramgen_curve:P-256",
            ])
            .args(["-nodes", "-days", "2", "-config"])
            .arg(&config)
            .arg("-keyout")
            .arg(&key)
            .arg("-out")
            .arg(&cert)
            .output()
            .ok()?;
        assert!(output.status.success(), "{output:?}");
        Some(Self {
            directory,
            cert,
            key,
        })
    }
}

impl Certificate {
    /// Where the server tells what it sends and receives.
    pub fn messages(&self) -> PathBuf {
        self.directory.join("messages")
    }
}

impl Drop for Certificate {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}
