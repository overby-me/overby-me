//! Both clients with the same server, `openssl s_server`, and with certificates of all kinds: docs/TESTING.md, "With other things".
//! A build without OpenSSL only has one of them, which has to come to the same verdicts.

use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use super::*;

const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// What became of a connection: how the handshake ended, and what the server answered
#[derive(Clone, Debug, PartialEq, Eq)]
enum Outcome {
    Refused(String),
    Answer(Vec<u8>),
}

/// The two modules have the same functions, but not the same types.
macro_rules! connect {
    ($module:ident, $address:expr, $verify:expr, $name:expr, $session:expr) => {{
        let ctx = $module::SslCtx::new_client(sd_basic::log::LOG_DEBUG).unwrap();
        let mut socket = TcpStream::connect($address).unwrap();
        socket.set_nonblocking(true).unwrap();
        let mut s = $module::Ssl::new_client(&ctx, socket.as_raw_fd(), $session).unwrap();
        // A name that is refused right away is as good as one that does not match.
        let expected = $verify.map_or(Ok(()), |name| s.verify_peer(name, LOCALHOST));
        if let Some(name) = $name {
            s.set_host_name(name).unwrap();
        }
        macro_rules! flush {
            () => {{
                socket.set_nonblocking(false).unwrap();
                let _ = socket.write_all(s.written());
                socket.set_nonblocking(true).unwrap();
                s.reset_written();
            }};
        }
        /// Repeats it until it is done, for five seconds at most.
        macro_rules! wait {
            ($e:expr) => {{
                let mut n = 0;
                loop {
                    let r = $e;
                    flush!();
                    if r > 0 || !matches!(s.get_error(r), SSL_ERROR_WANT_READ | SSL_ERROR_WANT_WRITE) || n == 500 {
                        break r;
                    }
                    n += 1;
                    std::thread::sleep(Duration::from_millis(10));
                }
            }};
        }
        let r = if expected.is_ok() { wait!(s.do_handshake()) } else { -1 };
        let outcome = if expected.is_err() {
            Outcome::Refused("the name".into())
        } else if r <= 0 {
            let e = s.get_error(r);
            Outcome::Refused(s.error_string(e))
        } else {
            // The server turns each line around.
            assert_eq!(s.write(b"0123456789abcdef\n"), 17);
            flush!();
            let mut answer = Vec::new();
            while !answer.ends_with(b"\n") {
                let mut buf = [0; 100];
                let n = wait!(s.read(&mut buf));
                if n <= 0 {
                    break;
                }
                answer.extend_from_slice(&buf[..n as usize]);
            }
            Outcome::Answer(answer)
        };
        let session = s.session();
        if matches!(outcome, Outcome::Answer(_)) {
            // We go first, and the server may answer or just close.
            let r = s.shutdown();
            assert!(r == 0 || r == 1, "{r}");
            flush!();
            assert!(wait!(s.shutdown()) != 0);
        }
        (outcome, session)
    }};
}

/// The same with OpenSSL, `None` if it is not there
macro_rules! connect_library {
    ($address:expr, $verify:expr, $name:expr) => {{
        #[cfg(not(crypto_in_rust))]
        let outcome = Some(connect!(library, $address, $verify, $name, None).0);
        #[cfg(crypto_in_rust)]
        let outcome = None::<Outcome>;
        outcome
    }};
}

struct Files(PathBuf);

impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn openssl(args: &[&str]) {
    let out = Command::new("openssl")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("openssl has to be in $PATH");
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

impl Files {
    fn new(test: &str) -> Self {
        let d = std::env::temp_dir().join(format!("resolved-tls-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = Self(d);
        f.key("ca", &["rsa:2048"]);
        openssl(&[
            "req",
            "-x509",
            "-new",
            "-key",
            &f.path("ca.key"),
            "-subj",
            "/CN=Test CA",
            "-days",
            "30",
            "-out",
            &f.path("ca.crt"),
            "-addext",
            "keyUsage=critical,keyCertSign",
        ]);
        f
    }

    fn path(&self, name: &str) -> String {
        self.0.join(name).display().to_string()
    }

    fn key(&self, name: &str, kind: &[&str]) {
        let (algorithm, options) = kind.split_first().unwrap();
        let (algorithm, bits) = algorithm.split_once(':').unwrap_or((algorithm, ""));
        let key = self.path(&format!("{name}.key"));
        let bits = format!("rsa_keygen_bits:{bits}");
        let mut args = vec!["genpkey", "-algorithm", algorithm, "-out", &key];
        if algorithm == "rsa" {
            args.extend(["-pkeyopt", &bits]);
        }
        args.extend(options);
        openssl(&args);
    }

    /// Signed by `issuer`, or by itself if that is the same
    fn certificate(
        &self,
        name: &str,
        issuer: &str,
        subject: &str,
        extensions: &str,
        options: &[&str],
    ) {
        let p = |n: &str, what: &str| self.path(&format!("{n}.{what}"));
        std::fs::write(p(name, "ext"), format!("[ext]\n{extensions}\n")).unwrap();
        openssl(&[
            "req",
            "-new",
            "-key",
            &p(name, "key"),
            "-subj",
            subject,
            "-out",
            &p(name, "csr"),
        ]);
        let (csr, crt, ext) = (p(name, "csr"), p(name, "crt"), p(name, "ext"));
        let (ca, ca_key) = (p(issuer, "crt"), p(issuer, "key"));
        let mut args = vec![
            "x509",
            "-req",
            "-in",
            &csr,
            "-out",
            &crt,
            "-extfile",
            &ext,
            "-extensions",
            "ext",
        ];
        if name == issuer {
            args.extend(["-signkey", &ca_key]);
        } else {
            args.extend(["-CA", &ca, "-CAkey", &ca_key, "-CAcreateserial"]);
        }
        if !options.contains(&"-not_after") {
            args.extend(["-days", "10"]);
        }
        args.extend(options);
        openssl(&args);
    }
}

struct Server(Child, SocketAddr);

impl Server {
    fn start(files: &Files, name: &str, options: &[&str]) -> Self {
        // Somebody else could take the port before the server does, but then it would fail.
        let address = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let child = Command::new("openssl")
            .args([
                "s_server",
                "-rev",
                "-quiet",
                "-accept",
                &address.to_string(),
            ])
            .args([
                "-key",
                &files.path(&format!("{name}.key")),
                "-cert",
                &files.path(&format!("{name}.crt")),
            ])
            .args(options)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut s = Self(child, address);
        for _ in 0..500 {
            assert!(
                s.0.try_wait().unwrap().is_none(),
                "{name} {options:?}: the server has ended"
            );
            if TcpStream::connect(address).is_ok() {
                return s;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the server does not listen");
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The certificates that both trust are given by the environment, which is that of all tests. So the test starts itself again.
fn alone(test: &str) -> Option<Files> {
    const MARK: &str = "SSL_UTIL_COMPARISON";
    if let Ok(d) = std::env::var(MARK) {
        return Some(Files(d.into()));
    }
    let files = Files::new(test);
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            &format!("ssl_util::comparison::{test}"),
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .env(MARK, &files.0)
        .env("SSL_CERT_FILE", files.path("trusted.pem"))
        .env("SSL_CERT_DIR", files.path("nothing"))
        .env_remove("NIX_SSL_CERT_FILE")
        .status()
        .unwrap();
    assert!(status.success());
    std::mem::forget(files);
    None
}

/// Which of the certificates below is right for whom. Without `verify` the server need not say who it is.
fn is_good(certificate: &str, verify: Option<Option<&str>>) -> bool {
    let Some(name) = verify else {
        // A key that is not meant for this is refused in any case, which is stricter than OpenSSL.
        return certificate != "usage";
    };
    let is_host = matches!(name, Some("dns.example.com" | "DNS.Example.COM"));
    match certificate {
        "good" | "good-ec" | "good-ec384" | "good-ed" | "self-trusted" | "by-intermediate" => {
            is_host || matches!(name, None | Some("a.wild.example.com"))
        }
        "wrong-ip" => is_host,
        "cn-and-san" => name == Some("other.example.com"),
        _ => false,
    }
}

#[test]
#[ignore = "needs libssl and openssl"]
fn certificates_and_names() {
    let Some(f) = alone("certificates_and_names") else {
        return;
    };
    const SAN: &str = "subjectAltName=DNS:dns.example.com,DNS:*.wild.example.com,IP:127.0.0.1\nextendedKeyUsage=serverAuth";
    let ec = ["ec", "-pkeyopt", "ec_paramgen_curve:P-256"];
    let ec384 = ["ec", "-pkeyopt", "ec_paramgen_curve:P-384"];
    for (name, kind) in [
        ("good", &["rsa:2048"][..]),
        ("good-ec", &ec),
        ("good-ec384", &ec384),
        ("good-ed", &["ed25519"]),
        ("weak", &["rsa:1024"]),
        ("other-ca", &ec),
        ("intermediate", &ec),
    ] {
        f.key(name, kind);
    }
    for name in [
        "wrong-ip",
        "expired",
        "future",
        "client",
        "cn",
        "cn-and-san",
        "self",
        "self-trusted",
        "by-other",
        "by-intermediate",
        "no-ca",
        "by-no-ca",
        "critical",
        "star-com",
        "partial",
        "star-middle",
        "usage",
        "trusted-leaf",
        "names",
        "sha1",
    ] {
        std::fs::copy(f.path("good-ec.key"), f.path(&format!("{name}.key"))).unwrap();
    }
    let ca = "basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign";
    let cn = "/CN=dns.example.com";
    f.certificate("other-ca", "other-ca", "/CN=Other CA", ca, &[]);
    f.certificate("intermediate", "ca", "/CN=Intermediate", ca, &[]);
    for name in ["good", "good-ec", "good-ec384", "good-ed", "weak"] {
        f.certificate(name, "ca", cn, SAN, &[]);
    }
    f.certificate(
        "wrong-ip",
        "ca",
        cn,
        "subjectAltName=DNS:dns.example.com,IP:192.0.2.1",
        &[],
    );
    f.certificate(
        "expired",
        "ca",
        cn,
        SAN,
        &[
            "-not_before",
            "20200101000000Z",
            "-not_after",
            "20210101000000Z",
        ],
    );
    f.certificate(
        "future",
        "ca",
        cn,
        SAN,
        &[
            "-not_before",
            "20900101000000Z",
            "-not_after",
            "20910101000000Z",
        ],
    );
    f.certificate(
        "client",
        "ca",
        cn,
        "subjectAltName=DNS:dns.example.com,IP:127.0.0.1\nextendedKeyUsage=clientAuth",
        &[],
    );
    f.certificate("cn", "ca", cn, "extendedKeyUsage=serverAuth", &[]);
    f.certificate(
        "cn-and-san",
        "ca",
        cn,
        "subjectAltName=DNS:other.example.com",
        &[],
    );
    f.certificate("self", "self", cn, SAN, &[]);
    f.certificate("self-trusted", "self-trusted", cn, SAN, &[]);
    f.certificate("by-other", "other-ca", cn, SAN, &[]);
    f.certificate("by-intermediate", "intermediate", cn, SAN, &[]);
    f.certificate("no-ca", "ca", "/CN=No CA", "basicConstraints=CA:FALSE", &[]);
    f.certificate("by-no-ca", "no-ca", cn, SAN, &[]);
    f.certificate(
        "critical",
        "ca",
        cn,
        &format!("{SAN}\n1.2.3.4=critical,ASN1:NULL"),
        &[],
    );
    f.certificate("star-com", "ca", cn, "subjectAltName=DNS:*.com", &[]);
    f.certificate(
        "partial",
        "ca",
        cn,
        "subjectAltName=DNS:d*.example.com",
        &[],
    );
    f.certificate("star-middle", "ca", cn, "subjectAltName=DNS:dns.*.com", &[]);
    f.certificate(
        "usage",
        "ca",
        cn,
        &format!("{SAN}\nkeyUsage=critical,keyCertSign"),
        &[],
    );
    f.certificate("trusted-leaf", "other-ca", cn, SAN, &[]);
    f.certificate("sha1", "ca", cn, SAN, &["-sha1"]);
    f.certificate("names", "intermediate", cn, SAN, &[]);
    let trusted = ["ca", "self-trusted", "trusted-leaf"]
        .map(|n| std::fs::read(f.path(&format!("{n}.crt"))).unwrap());
    std::fs::write(f.path("trusted.pem"), trusted.concat()).unwrap();

    let names = [
        Some("dns.example.com"),
        Some("DNS.Example.COM"),
        Some("a.wild.example.com"),
        Some("a.b.wild.example.com"),
        Some("wild.example.com"),
        Some("example.com"),
        Some("other.example.com"),
        Some("dns.example.com."),
        None,
    ];
    let intermediate = f.path("intermediate.crt");
    let no_ca = f.path("no-ca.crt");
    let (mut n, mut accepted, mut stricter) = (0, 0, Vec::new());
    for name in [
        "good",
        "good-ec",
        "good-ec384",
        "good-ed",
        "weak",
        "wrong-ip",
        "expired",
        "future",
        "client",
        "cn",
        "cn-and-san",
        "self",
        "self-trusted",
        "by-other",
        "by-intermediate",
        "names",
        "by-no-ca",
        "critical",
        "star-com",
        "partial",
        "star-middle",
        "usage",
        "trusted-leaf",
        "sha1",
    ] {
        let options: &[&str] = match name {
            // The other one is sent without what leads to the CA.
            "by-intermediate" => &["-cert_chain", &intermediate],
            "by-no-ca" => &["-cert_chain", &no_ca],
            // OpenSSL refuses to serve them otherwise.
            "weak" | "sha1" => &["-cipher", "DEFAULT@SECLEVEL=0"],
            _ => &[],
        };
        let server = Server::start(&f, name, options);
        // Somebody who does not ask who the server is, and then everybody that it could be
        for verify in std::iter::once(None).chain(names.iter().map(|n| Some(*n))) {
            let sni = verify.flatten();
            let r = connect!(rust, server.1, verify, sni, None).0;
            let r_ok = matches!(r, Outcome::Answer(_));
            n += 1;
            accepted += usize::from(r_ok);
            assert_eq!(r_ok, is_good(name, verify), "{name} {verify:?}: {r:?}");
            let Some(l) = connect_library!(server.1, verify, sni) else {
                continue;
            };
            let l_ok = matches!(l, Outcome::Answer(_));
            assert!(l_ok || !r_ok, "only we accept {name} for {verify:?}: {l:?}");
            if l_ok && r_ok {
                assert_eq!(l, r, "{name} {verify:?}");
            } else if l_ok {
                stricter.push(format!("{name} {verify:?}"));
            }
        }
    }
    println!("{n} connections, {accepted} accepted, only the library accepts {stricter:?}");
}

#[test]
#[ignore = "needs libssl and openssl"]
fn versions_ciphers_and_sessions() {
    let Some(f) = alone("versions_ciphers_and_sessions") else {
        return;
    };
    let (cn, san) = ("/CN=dns.example.com", "subjectAltName=DNS:dns.example.com");
    f.key("rsa", &["rsa:2048"]);
    f.key("ec", &["ec", "-pkeyopt", "ec_paramgen_curve:P-256"]);
    f.certificate("rsa", "ca", cn, san, &[]);
    f.certificate("ec", "ca", cn, san, &[]);
    std::fs::copy(f.path("ca.crt"), f.path("trusted.pem")).unwrap();

    let verify = Some(Some("dns.example.com"));
    for (name, options) in [
        ("rsa", &["-tls1_3"][..]),
        ("rsa", &["-tls1_2"]),
        ("rsa", &["-tls1_1", "-cipher", "ALL:@SECLEVEL=0"]),
        (
            "ec",
            &["-tls1_3", "-ciphersuites", "TLS_AES_128_GCM_SHA256"],
        ),
        (
            "ec",
            &["-tls1_3", "-ciphersuites", "TLS_AES_256_GCM_SHA384"],
        ),
        (
            "ec",
            &["-tls1_3", "-ciphersuites", "TLS_CHACHA20_POLY1305_SHA256"],
        ),
        ("ec", &["-tls1_3", "-groups", "X25519"]),
        ("ec", &["-tls1_3", "-groups", "P-256"]),
        ("ec", &["-tls1_3", "-groups", "P-384"]),
        ("ec", &["-tls1_3", "-groups", "P-521"]),
        ("ec", &["-tls1_3", "-groups", "X448"]),
        (
            "ec",
            &["-tls1_2", "-cipher", "ECDHE-ECDSA-AES128-GCM-SHA256"],
        ),
        (
            "ec",
            &["-tls1_2", "-cipher", "ECDHE-ECDSA-AES256-GCM-SHA384"],
        ),
        (
            "ec",
            &["-tls1_2", "-cipher", "ECDHE-ECDSA-CHACHA20-POLY1305"],
        ),
        (
            "rsa",
            &["-tls1_2", "-cipher", "ECDHE-RSA-AES128-GCM-SHA256"],
        ),
        (
            "rsa",
            &["-tls1_2", "-cipher", "ECDHE-RSA-AES256-GCM-SHA384"],
        ),
        (
            "rsa",
            &["-tls1_2", "-cipher", "ECDHE-RSA-CHACHA20-POLY1305"],
        ),
        ("rsa", &["-tls1_2", "-cipher", "ECDHE-RSA-AES128-SHA256"]),
        ("rsa", &["-tls1_2", "-cipher", "AES128-GCM-SHA256"]),
        ("rsa", &["-tls1_2", "-cipher", "DHE-RSA-AES128-GCM-SHA256"]),
    ] {
        let server = Server::start(&f, name, options);
        let r = connect!(rust, server.1, verify, verify.flatten(), None).0;
        let ok = |o: &Outcome| matches!(o, Outcome::Answer(a) if a == b"fedcba9876543210\n");
        // rustls has neither old versions nor what has no forward secrecy or no authenticated encryption.
        let missing = [
            "-tls1_1",
            "P-521",
            "X448",
            "ECDHE-RSA-AES128-SHA256",
            "AES128-GCM-SHA256",
            "DHE-RSA-AES128-GCM-SHA256",
        ];
        assert_eq!(
            ok(&r),
            !options.iter().any(|o| missing.contains(o)),
            "{name} {options:?}: {r:?}"
        );
        let Some(l) = connect_library!(server.1, verify, verify.flatten()) else {
            continue;
        };
        println!("{name} {options:?}: library {}, rust {}", ok(&l), ok(&r));
        if !ok(&l) || !ok(&r) {
            println!("    library {l:?}\n    rust    {r:?}");
        }
        assert!(ok(&l) || !ok(&r), "only we accept it");
    }

    // The second connection resumes the first, unless it wants to know more about the server.
    for version in ["-tls1_3", "-tls1_2"] {
        let log = f.path("messages");
        let resumed = |f: &dyn Fn(SocketAddr)| {
            let _ = std::fs::remove_file(&log);
            let server = Server::start_logged(&f_ref(&log), version);
            f(server.1);
            drop(server);
            let text = std::fs::read_to_string(&log).unwrap();
            // Only a new session has a certificate.
            text.lines()
                .filter(|l| l.contains(", Certificate") && !l.contains("CertificateVerify"))
                .count()
        };
        let certificates = resumed(&|address| {
            let (o, session) = connect!(rust, address, verify, verify.flatten(), None);
            assert!(matches!(o, Outcome::Answer(_)));
            let (o, _) = connect!(rust, address, verify, verify.flatten(), session.as_ref());
            assert!(matches!(o, Outcome::Answer(_)));
        });
        assert_eq!(certificates, 1, "{version}: resumed");
        let certificates = resumed(&|address| {
            let (o, session) =
                connect!(rust, address, None::<Option<&str>>, verify.flatten(), None);
            assert!(matches!(o, Outcome::Answer(_)));
            let (o, _) = connect!(rust, address, verify, verify.flatten(), session.as_ref());
            assert!(matches!(o, Outcome::Answer(_)));
        });
        assert_eq!(
            certificates, 2,
            "{version}: not without looking at the certificate"
        );
    }
}

fn f_ref(log: &str) -> PathBuf {
    Path::new(log).to_owned()
}

impl Server {
    /// Writes down the messages of the handshakes.
    fn start_logged(log: &Path, version: &str) -> Self {
        let files = Files(log.parent().unwrap().to_owned());
        let s = Self::start(
            &files,
            "ec",
            &[version, "-msg", "-msgfile", log.to_str().unwrap()],
        );
        std::mem::forget(files);
        s
    }
}
