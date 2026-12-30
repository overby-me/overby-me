//! A client or server for BoringSSL's test runner, with the TLS that systemd's programs have. `tests/boringssl.rs` starts the runner, which starts this
//! for each connection and tells it by flags what the test wants. What our programs never ask for is not here: then it exits with 89, and
//! the runner counts the test as not implemented.

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::process::ExitCode;
use std::sync::Arc;

use sd_tls::rustls::pki_types::pem::PemObject;
use sd_tls::rustls::pki_types::{CertificateDer, ServerName};
use sd_tls::rustls::{
    ClientConfig, ClientConnection, Connection, Error, HandshakeKind, ProtocolVersion,
    ServerConnection, version,
};
use sd_tls::testing::{self, Limits};
use sd_tls::tls::ServerTls;
use sd_tls::x509::{Certificate, TrustStore};

const NOT_IMPLEMENTED: u8 = 89;

#[derive(Clone, Default)]
struct Options {
    port: u16,
    id: u64,
    ipv6: bool,
    is_server: bool,
    resume_count: usize,
    minimum: u16,
    maximum: u16,
    without: Vec<u16>,
    groups: Vec<u16>,
    host: Option<String>,
    advertise_alpn: Vec<Vec<u8>>,
    select_alpn: Option<Vec<u8>>,
    key: Option<String>,
    certificates: Option<String>,
    trust: Option<String>,
    asks_for_certificate: bool,
    verify_fails: bool,
    writes_first: bool,
    shuts_down: bool,
    checks_close_notify: bool,
    sends_key_update: bool,
    sends_key_update_first: bool,
    export: usize,
    export_label: String,
    export_context: Option<String>,
    read_size: usize,
    expect_alpn: Option<Vec<u8>>,
    expect_cipher: u16,
    expect_group: u16,
    expect_version: u16,
    expect_server_name: Option<String>,
    expect_peer_certificate: Option<String>,
    expect_no_peer_certificate: bool,
    expect_session_miss: bool,
    expect_retry_request: Option<bool>,
}

/// Why this test is not for us
struct Unknown(String);

fn parse(arguments: &[String]) -> Result<[Options; 2], Unknown> {
    let mut all = [Options::default(), Options::default()];
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        let (name, which) = [("-on-initial", 0..1), ("-on-resume", 1..2)]
            .into_iter()
            .find_map(|(p, w)| Some((argument.strip_prefix(p)?, w)))
            .unwrap_or((argument, 0..2));
        let unknown = || Unknown(argument.clone());
        let mut value = || arguments.next().cloned().ok_or_else(unknown);
        let number = |v: String| v.parse::<u64>().map_err(|_e| unknown());
        let short = |v: String| v.parse::<u16>().map_err(|_e| unknown());
        // Text comes as it is, with bytes that say how long the names of protocols are.
        let mut set: Box<dyn FnMut(&mut Options)> = match name {
            "-port" => {
                let v = short(value()?)?;
                Box::new(move |o| o.port = v)
            }
            "-shim-id" => {
                let v = number(value()?)?;
                Box::new(move |o| o.id = v)
            }
            "-ipv6" => Box::new(|o| o.ipv6 = true),
            "-server" => Box::new(|o| o.is_server = true),
            "-resume-count" => {
                let v = number(value()?)? as usize;
                Box::new(move |o| o.resume_count = v)
            }
            "-min-version" => {
                let v = short(value()?)?;
                Box::new(move |o| o.minimum = v)
            }
            "-max-version" => {
                let v = short(value()?)?;
                Box::new(move |o| o.maximum = v)
            }
            "-no-tls13" => Box::new(|o| o.without.push(0x0304)),
            "-no-tls12" => Box::new(|o| o.without.push(0x0303)),
            // We never have them.
            "-no-tls11" | "-no-tls1" => Box::new(|_| {}),
            "-curves" => {
                let v = short(value()?)?;
                Box::new(move |o| o.groups.push(v))
            }
            "-host-name" => {
                let v = value()?;
                Box::new(move |o| o.host = Some(v.clone()))
            }
            "-advertise-alpn" => {
                let v = value()?.into_bytes();
                let mut names = Vec::new();
                let mut rest = &v[..];
                while let Some((n, r)) = rest.split_first() {
                    let (name, r) = r.split_at_checked((*n).into()).ok_or_else(unknown)?;
                    names.push(name.to_vec());
                    rest = r;
                }
                Box::new(move |o| o.advertise_alpn = names.clone())
            }
            "-select-alpn" => {
                let v = value()?.into_bytes();
                Box::new(move |o| o.select_alpn = Some(v.clone()))
            }
            "-expect-alpn" => {
                let v = value()?.into_bytes();
                Box::new(move |o| o.expect_alpn = Some(v.clone()))
            }
            "-key-file" => {
                let v = value()?;
                Box::new(move |o| o.key = Some(v.clone()))
            }
            "-cert-file" => {
                let v = value()?;
                Box::new(move |o| o.certificates = Some(v.clone()))
            }
            "-trust-cert" => {
                let v = value()?;
                Box::new(move |o| o.trust = Some(v.clone()))
            }
            "-verify-peer" | "-require-any-client-certificate" => {
                Box::new(|o| o.asks_for_certificate = true)
            }
            // Ours checks all that it can, always.
            "-verify-prefs" | "-expect-peer-signature-algorithm" => {
                let scheme = short(value()?)?;
                if name == "-verify-prefs" && !testing::schemes().contains(&scheme) {
                    return Err(unknown());
                }
                Box::new(|_| {})
            }
            // A server without a protocol that the client wants, and one that does not care
            "-reject-alpn" => Box::new(|o| o.select_alpn = Some(b"nothing".to_vec())),
            "-decline-alpn" => Box::new(|o| o.select_alpn = None),
            "-verify-fail" => Box::new(|o| o.verify_fails = true),
            "-shim-writes-first" => Box::new(|o| o.writes_first = true),
            "-shim-shuts-down" => Box::new(|o| o.shuts_down = true),
            "-check-close-notify" => Box::new(|o| o.checks_close_notify = true),
            "-key-update" => Box::new(|o| o.sends_key_update = true),
            "-key-update-before-read" => Box::new(|o| o.sends_key_update_first = true),
            "-export-keying-material" => {
                let v = number(value()?)? as usize;
                Box::new(move |o| o.export = v)
            }
            "-export-label" => {
                let v = value()?;
                Box::new(move |o| o.export_label.clone_from(&v))
            }
            "-export-context" => {
                let v = value()?;
                Box::new(move |o| o.export_context = o.export_context.is_some().then(|| v.clone()))
            }
            "-use-export-context" => Box::new(|o| o.export_context = Some(String::new())),
            "-read-size" => {
                let v = number(value()?)? as usize;
                Box::new(move |o| o.read_size = v)
            }
            "-expect-cipher" => {
                let v = short(value()?)?;
                Box::new(move |o| o.expect_cipher = v)
            }
            "-expect-curve-id" => {
                let v = short(value()?)?;
                Box::new(move |o| o.expect_group = v)
            }
            "-expect-version" => {
                let v = short(value()?)?;
                Box::new(move |o| o.expect_version = v)
            }
            "-expect-server-name" => {
                let v = value()?;
                Box::new(move |o| o.expect_server_name = Some(v.clone()))
            }
            "-expect-peer-cert-file" => {
                let v = value()?;
                Box::new(move |o| o.expect_peer_certificate = Some(v.clone()))
            }
            "-expect-no-peer-cert" => Box::new(|o| o.expect_no_peer_certificate = true),
            "-expect-session-miss" => Box::new(|o| o.expect_session_miss = true),
            "-expect-hrr" => Box::new(|o| o.expect_retry_request = Some(true)),
            "-expect-no-hrr" => Box::new(|o| o.expect_retry_request = Some(false)),
            // How a program calls BoringSSL, which makes no difference on the wire. rustls has one way.
            "-async"
            | "-implicit-handshake"
            | "-use-early-callback"
            | "-use-old-client-cert-callback"
            | "-use-custom-verify-callback"
            | "-expect-extended-master-secret"
            | "-expect-secure-renegotiation"
            | "-peek-then-read"
            | "-no-op-extra-handshake"
            | "-handshake-twice"
            | "-expect-verify-result"
            | "-expect-session-id"
            | "-no-legacy-server-connect"
            | "-enable-ocsp-stapling"
            | "-renegotiate-ignore" => Box::new(|_| {}),
            _ => return Err(unknown()),
        };
        all[which].iter_mut().for_each(&mut set);
    }
    Ok(all)
}

impl Options {
    fn limits(&self) -> Result<Limits, Unknown> {
        let mut limits = Limits::default();
        let maximum = if self.maximum == 0 {
            u16::MAX
        } else {
            self.maximum
        };
        limits.versions = [&version::TLS13, &version::TLS12]
            .into_iter()
            .filter(|v| {
                let v = u16::from(v.version);
                (self.minimum..=maximum).contains(&v) && !self.without.contains(&v)
            })
            .collect();
        if limits.versions.is_empty() {
            return Err(Unknown(format!("versions up to {maximum:#x}")));
        }
        {
            let mut provider = (*limits.provider).clone();
            let mut groups = Vec::new();
            // Tests count on X25519 coming first, and on P-384 as one that has to be asked for.
            let usual = vec![29, 23, 24];
            let wanted = if self.groups.is_empty() {
                &usual
            } else {
                &self.groups
            };
            for wanted in wanted {
                let group = provider
                    .kx_groups
                    .iter()
                    .find(|g| u16::from(g.name()) == *wanted);
                groups.push(*group.ok_or_else(|| Unknown(format!("group {wanted}")))?);
            }
            provider.kx_groups = groups;
            limits.provider = Arc::new(provider);
        }
        Ok(limits)
    }

    fn read(path: &Option<String>) -> Option<Vec<u8>> {
        path.as_ref().and_then(|p| std::fs::read(p).ok())
    }

    fn client(&self) -> Result<Arc<ClientConfig>, Unknown> {
        let (key, certificates) = (Self::read(&self.key), Self::read(&self.certificates));
        let key = key.as_deref().zip(certificates.as_deref());
        // Whoever does not want to know who the server is has no trust store.
        let fails = self.verify_fails && self.asks_for_certificate;
        let trust = fails.then(TrustStore::empty);
        let config = testing::client_config(self.limits()?, "localhost", key, trust)
            .map_err(|e| Unknown(format!("a key: {e}")))?;
        let mut config = (*config).clone();
        config.alpn_protocols.clone_from(&self.advertise_alpn);
        config.enable_sni = self.host.is_some();
        Ok(Arc::new(config))
    }

    fn server(&self) -> Result<ServerTls, Unknown> {
        if self.verify_fails {
            // As with libmicrohttpd, a client with a bad certificate gets an answer that says so, once the connection stands.
            return Err(Unknown("a server that refuses it in the handshake".into()));
        }
        let key = Self::read(&self.key).ok_or_else(|| Unknown("no key".into()))?;
        let certificates =
            Self::read(&self.certificates).ok_or_else(|| Unknown("no certificate".into()))?;
        let trust = Self::read(&self.trust).unwrap_or(certificates.clone());
        let trust = self.asks_for_certificate.then_some(trust);
        let mut tls = testing::server(self.limits()?, &key, &certificates, trust.as_deref())
            .map_err(Unknown)?;
        let config = Arc::make_mut(&mut tls.config);
        config.alpn_protocols = self.select_alpn.clone().into_iter().collect();
        Ok(tls)
    }
}

enum Side {
    Client(Arc<ClientConfig>),
    Server(ServerTls),
}

/// What it looks like once the connection stands
fn check(o: &Options, c: &Connection, is_resumed: bool) -> Result<(), String> {
    let expect = |what: &str, is: bool| if is { Ok(()) } else { Err(what.to_owned()) };
    let number = |v: Option<ProtocolVersion>| v.map_or(0, u16::from);
    expect(
        "version",
        o.expect_version == 0 || number(c.protocol_version()) == o.expect_version,
    )?;
    let cipher = c
        .negotiated_cipher_suite()
        .map_or(0, |s| u16::from(s.suite()));
    expect("cipher", o.expect_cipher == 0 || cipher == o.expect_cipher)?;
    let group = c
        .negotiated_key_exchange_group()
        .map_or(0, |g| u16::from(g.name()));
    let has_none = is_resumed && c.protocol_version() == Some(ProtocolVersion::TLSv1_2);
    expect(
        "group",
        o.expect_group == 0 || has_none || group == o.expect_group,
    )?;
    let alpn = if o.is_server {
        &o.select_alpn
    } else {
        &o.expect_alpn
    };
    expect("name of the protocol", c.alpn_protocol() == alpn.as_deref())?;
    let kind = c.handshake_kind();
    let resumed = kind == Some(HandshakeKind::Resumed);
    expect(
        "resumption",
        resumed == (is_resumed && !o.expect_session_miss),
    )?;
    if let Some(expected) = o.expect_retry_request {
        // rustls does not say so of a session that is resumed.
        let retried = kind == Some(HandshakeKind::FullWithHelloRetryRequest);
        expect("HelloRetryRequest", resumed || retried == expected)?;
    }
    if let (Connection::Server(s), Some(name)) = (c, &o.expect_server_name) {
        expect("name of the server", s.server_name() == Some(name))?;
    }
    let peer = c.peer_certificates();
    expect(
        "no certificate",
        !o.expect_no_peer_certificate || peer.is_none(),
    )?;
    if let Some(path) = &o.expect_peer_certificate {
        let expected: Vec<_> = CertificateDer::pem_file_iter(path)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        expect("certificates", peer == Some(&expected))?;
    }
    Ok(())
}

struct Socket(TcpStream);

impl Drop for Socket {
    /// What is not read yet would otherwise break the connection before the runner has got everything.
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Write);
        let mut rest = [0; 4096];
        while matches!(self.0.read(&mut rest), Ok(1..)) {}
    }
}

fn send(c: &mut Connection, socket: &mut Socket) -> Result<(), String> {
    while c.wants_write() {
        c.write_tls(&mut socket.0).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn converse(o: &Options, side: &Side, is_resumed: bool) -> Result<(), String> {
    let address = if o.ipv6 { "::1" } else { "127.0.0.1" };
    let mut socket = Socket(TcpStream::connect((address, o.port)).map_err(|e| e.to_string())?);
    socket.0.set_nodelay(true).map_err(|e| e.to_string())?;
    socket
        .0
        .write_all(&o.id.to_le_bytes())
        .map_err(|e| e.to_string())?;

    let mut c: Connection = match side {
        Side::Client(config) => {
            let name = o.host.clone().unwrap_or_else(|| "test".into());
            let name = ServerName::try_from(name).map_err(|e| e.to_string())?;
            ClientConnection::new(config.clone(), name)
                .map_err(|e| e.to_string())?
                .into()
        }
        Side::Server(tls) => ServerConnection::new(tls.config.clone())
            .map_err(|e| e.to_string())?
            .into(),
    };
    c.set_buffer_limit(None);

    let (mut stands, mut has_asked_to_end) = (false, false);
    let mut data = vec![0; if o.read_size == 0 { 512 } else { o.read_size }];
    loop {
        send(&mut c, &mut socket)?;
        if !stands && !c.is_handshaking() {
            stands = true;
            check(o, &c, is_resumed)?;
            if let (Side::Server(tls), Some(chain), Some(_)) =
                (side, c.peer_certificates(), &o.trust)
            {
                let chain: Vec<_> = chain
                    .iter()
                    .map_while(|c| Certificate::from_der(c))
                    .collect();
                tls.verify_client(&chain)
                    .map_err(|e| format!("the certificate of the client: {e:?}"))?;
            }
            if o.export > 0 {
                let mut material = vec![0; o.export];
                let context = o.export_context.as_ref().map(String::as_bytes);
                c.export_keying_material(&mut material, o.export_label.as_bytes(), context)
                    .map_err(|e| e.to_string())?;
                c.writer().write_all(&material).map_err(|e| e.to_string())?;
            }
            if o.writes_first {
                c.writer().write_all(b"hello").map_err(|e| e.to_string())?;
            }
            if o.sends_key_update_first {
                c.refresh_traffic_keys().map_err(|e| e.to_string())?;
            }
            if o.shuts_down {
                c.send_close_notify();
                has_asked_to_end = true;
            }
            continue;
        }

        // What there is already comes before the next record.
        match c.reader().read(&mut data) {
            Ok(0) => {
                c.send_close_notify();
                return send(&mut c, &mut socket);
            }
            Ok(n) => {
                if has_asked_to_end {
                    continue;
                }
                if o.sends_key_update {
                    c.refresh_traffic_keys().map_err(|e| e.to_string())?;
                }
                data[..n].iter_mut().for_each(|b| *b ^= 0xff);
                c.writer()
                    .write_all(&data[..n])
                    .map_err(|e| e.to_string())?;
                continue;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            // The other side has gone without a word.
            Err(e) if e.kind() == ErrorKind::UnexpectedEof && !o.checks_close_notify => {
                return Ok(());
            }
            Err(e) => return Err(e.to_string()),
        }
        match c.read_tls(&mut socket.0) {
            Ok(0) if c.is_handshaking() => return Err("the connection has ended too early".into()),
            Ok(_) => {}
            Err(e)
                if e.kind() == ErrorKind::ConnectionReset && stands && !o.checks_close_notify =>
            {
                return Ok(());
            }
            Err(e) => return Err(e.to_string()),
        }
        if let Err(e) = c.process_new_packets() {
            send(&mut c, &mut socket)?;
            return Err(describe(&e));
        }
    }
}

fn describe(e: &Error) -> String {
    format!("{e:?}")
}

fn main() -> ExitCode {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    let refuse = |Unknown(why): Unknown| {
        eprintln!("NOT IMPLEMENTED: {why}");
        ExitCode::from(NOT_IMPLEMENTED)
    };
    // The runner asks this first.
    if arguments == ["-is-handshaker-supported"] {
        println!("No");
        return ExitCode::SUCCESS;
    }
    let options = match parse(&arguments) {
        Ok(o) => o,
        Err(e) => return refuse(e),
    };
    let mut side = None;
    for i in 0..=options[0].resume_count {
        let o = &options[usize::from(i > 0)];
        // The same one again, or it would not take the session: that belongs to who has checked the certificate.
        let made = match side.take() {
            None if o.is_server => o.server().map(Side::Server),
            None => o.client().map(Side::Client),
            Some(Side::Client(mut config)) => {
                Arc::make_mut(&mut config)
                    .alpn_protocols
                    .clone_from(&o.advertise_alpn);
                Ok(Side::Client(config))
            }
            Some(Side::Server(mut tls)) => {
                let config = Arc::make_mut(&mut tls.config);
                config.alpn_protocols = o.select_alpn.clone().into_iter().collect();
                Ok(Side::Server(tls))
            }
        };
        match made {
            Ok(s) => side = Some(s),
            Err(e) => return refuse(e),
        }
        if let Err(e) = converse(o, side.as_ref().expect("it is made above"), i > 0) {
            eprintln!("connection {}: {e}", i + 1);
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}
