//! The same with rustls, see docs/ARCHITECTURE.md, "Cryptography". The functions return what those of OpenSSL would, so that the caller
//! need not know the difference.

use std::io::{ErrorKind, Read, Write};
use std::net::IpAddr;
use std::os::fd::RawFd;
use std::rc::Rc;
use std::sync::Arc;

use nix::sys::socket::{MsgFlags, recv};
use sd_basic::{Errno, Result, log_debug};
use sd_tls::client::{Peer, config, system_trust};
use sd_tls::rustls::pki_types::ServerName;
use sd_tls::rustls::{ClientConfig, ClientConnection};
use sd_tls::tls::certificate_error;
use sd_tls::x509::rust::TrustStore;

use super::*;

/// The certificates that the system trusts, as they were when this was made
pub struct SslCtx(Arc<TrustStore>);

impl SslCtx {
    pub fn new_client(_log_level: i32) -> Result<Self> {
        Ok(Self(Arc::new(system_trust())))
    }
}

/// What the client expects and says. Only connections for which this is the same may resume each other's session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Settings {
    peer: Option<Peer>,
    name: Option<String>,
}

/// The configuration remembers what a server and we agreed on.
pub struct SslSession(Settings, Arc<ClientConfig>);

/// A connection. It reads from the socket itself, but what it writes goes to a buffer: see [`Ssl::written`].
///
/// The functions that talk to the other side return what the library does. If that is not positive, [`Ssl::get_error`] has to be
/// called next.
pub struct Ssl {
    trust: Arc<TrustStore>,
    fd: RawFd,
    settings: Settings,
    session: Option<Rc<SslSession>>,
    /// From the first handshake on
    open: Option<(Box<ClientConnection>, Arc<ClientConfig>)>,
    written: Vec<u8>,
    goodbye_sent: bool,
    goodbye_received: bool,
    /// `SSL_ERROR_*` of the last function, and what it was
    error: i32,
    message: String,
}

struct Socket(RawFd);

impl Read for Socket {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match recv(self.0, buf, MsgFlags::MSG_DONTWAIT) {
            Ok(n) => Ok(n),
            // Those that OpenSSL takes for "later". With TCP fast open there is no connection before we have sent something.
            Err(
                Errno::EAGAIN
                | Errno::ENOTCONN
                | Errno::EINTR
                | Errno::EPROTO
                | Errno::EINPROGRESS
                | Errno::EALREADY,
            ) => Err(ErrorKind::WouldBlock.into()),
            Err(e) => Err(e.into()),
        }
    }
}

enum Received {
    Something,
    Nothing,
    End,
    Error,
}

impl Ssl {
    /// The socket has to stay open as long as the connection is used.
    pub fn new_client(ctx: &SslCtx, fd: RawFd, session: Option<&Rc<SslSession>>) -> Result<Self> {
        Ok(Self {
            trust: ctx.0.clone(),
            fd,
            settings: Settings::default(),
            session: session.cloned(),
            open: None,
            written: Vec::new(),
            goodbye_sent: false,
            goodbye_received: false,
            error: SSL_ERROR_SSL,
            message: String::new(),
        })
    }

    /// Requires a certificate that is valid for the name, or if there is none for the address.
    pub fn verify_peer(&mut self, name: Option<&str>, address: IpAddr) -> Result {
        self.settings.peer = Some(match name {
            // A name with a NUL is one that no certificate can have.
            Some(name) if name.contains('\0') => return Err(Errno::ECONNREFUSED),
            Some(name) => Peer::Host(name.to_owned()),
            None => Peer::Address(address),
        });
        Ok(())
    }

    /// Tells the server which one we want to talk to.
    pub fn set_host_name(&mut self, name: &str) -> Result {
        if let Err(e) = ServerName::try_from(name) {
            self.fail(SSL_ERROR_SSL, &e);
            return Err(Errno::EINVAL);
        }
        self.settings.name = Some(name.to_owned());
        Ok(())
    }

    fn fail(&mut self, error: i32, message: &dyn std::fmt::Display) -> i32 {
        self.error = error;
        self.message = message.to_string();
        -1
    }

    fn open(&mut self) -> std::result::Result<(), String> {
        if self.open.is_some() {
            return Ok(());
        }
        let config = match &self.session {
            Some(s) if s.0 == self.settings => s.1.clone(),
            _ => config(
                &self.trust,
                self.settings.peer.clone(),
                self.settings.name.is_some(),
            ),
        };
        // rustls wants one in any case. It neither sends this one, nor does the verifier look at it.
        let name = self
            .settings
            .name
            .clone()
            .unwrap_or_else(|| "resolver.invalid".into());
        let name = ServerName::try_from(name).map_err(|e| e.to_string())?;
        let connection = ClientConnection::new(config.clone(), name).map_err(|e| e.to_string())?;
        self.open = Some((Box::new(connection), config));
        Ok(())
    }

    fn send(&mut self) {
        let Some((c, _)) = &mut self.open else {
            return;
        };
        while c.wants_write() {
            // Writing to a vector cannot fail.
            if !c.write_tls(&mut self.written).is_ok_and(|n| n > 0) {
                break;
            }
        }
    }

    /// Reads once from the socket, and answers if that is needed.
    fn receive(&mut self) -> Received {
        let Some((c, _)) = &mut self.open else {
            return Received::Error;
        };
        match c.read_tls(&mut Socket(self.fd)) {
            Ok(0) => return Received::End,
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Received::Nothing,
            Err(e) => {
                self.fail(SSL_ERROR_SYSCALL, &e);
                return Received::Error;
            }
        }
        let r = c.process_new_packets().map(|s| s.peer_has_closed());
        // Also if it is an error: the other side is told.
        self.send();
        match r {
            Ok(closed) => {
                self.goodbye_received |= closed;
                Received::Something
            }
            Err(e) => {
                let why = certificate_error(&e).unwrap_or_else(|| e.to_string());
                self.fail(SSL_ERROR_SSL, &why);
                Received::Error
            }
        }
    }

    pub fn do_handshake(&mut self) -> i32 {
        if let Err(e) = self.open() {
            return self.fail(SSL_ERROR_SSL, &e);
        }
        loop {
            self.send();
            if self.open.as_ref().is_some_and(|(c, _)| !c.is_handshaking()) {
                return 1;
            }
            match self.receive() {
                Received::Something => {}
                Received::Nothing => return self.fail(SSL_ERROR_WANT_READ, &"handshake"),
                Received::End => {
                    return self.fail(SSL_ERROR_SSL, &"unexpected eof while reading");
                }
                Received::Error => return -1,
            }
        }
    }

    /// 0 if we have said goodbye but the other side has not yet
    pub fn shutdown(&mut self) -> i32 {
        Errno::clear();
        match &mut self.open {
            Some((c, _)) if !c.is_handshaking() => {
                if !self.goodbye_sent {
                    c.send_close_notify();
                    self.send();
                    self.goodbye_sent = true;
                    return i32::from(self.goodbye_received);
                }
            }
            _ => return self.fail(SSL_ERROR_SSL, &"shutdown while in init"),
        }
        while !self.goodbye_received {
            match self.receive() {
                Received::Something => {}
                Received::Nothing => return self.fail(SSL_ERROR_WANT_READ, &"shutdown"),
                Received::End => {
                    return self.fail(SSL_ERROR_SSL, &"unexpected eof while reading");
                }
                Received::Error => return -1,
            }
        }
        1
    }

    pub fn write(&mut self, buf: &[u8]) -> i32 {
        let r = self.do_handshake();
        if r <= 0 {
            return r;
        }
        let mut rest = buf;
        while !rest.is_empty() {
            let n = match &mut self.open {
                Some((c, _)) => c.writer().write(rest),
                None => Ok(0),
            };
            match n {
                Ok(n) if n > 0 => rest = &rest[n..],
                Ok(_) => return self.fail(SSL_ERROR_SSL, &"the connection takes no more"),
                Err(e) => return self.fail(SSL_ERROR_SSL, &e),
            }
            self.send();
        }
        i32::try_from(buf.len()).unwrap_or(i32::MAX)
    }

    pub fn read(&mut self, buf: &mut [u8]) -> i32 {
        let r = self.do_handshake();
        if r <= 0 {
            return r;
        }
        loop {
            let n = match &mut self.open {
                Some((c, _)) => c.reader().read(buf),
                None => Ok(0),
            };
            match n {
                Ok(0) => {
                    self.fail(
                        SSL_ERROR_ZERO_RETURN,
                        &"the other side has closed the connection",
                    );
                    return 0;
                }
                Ok(n) => return i32::try_from(n).unwrap_or(i32::MAX),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return self.fail(SSL_ERROR_SSL, &e),
            }
            match self.receive() {
                Received::Something => {}
                Received::Nothing => return self.fail(SSL_ERROR_WANT_READ, &"read"),
                // Not a goodbye, so somebody may have cut the answer off.
                Received::End => {
                    return self.fail(SSL_ERROR_SSL, &"unexpected eof while reading");
                }
                Received::Error => return -1,
            }
        }
    }

    /// `SSL_ERROR_*`
    pub fn get_error(&self, _r: i32) -> i32 {
        self.error
    }

    pub fn error_string(&self, ssl_error: i32) -> String {
        if ssl_error == SSL_ERROR_SSL {
            self.message.clone()
        } else {
            format!("SSL_get_error()={ssl_error}")
        }
    }

    pub fn session(&self) -> Option<Rc<SslSession>> {
        let (c, config) = self.open.as_ref()?;
        (!c.is_handshaking()).then(|| Rc::new(SslSession(self.settings.clone(), config.clone())))
    }

    /// The encrypted data that is to be sent, all since the last [`Ssl::reset_written`].
    pub fn written(&self) -> &[u8] {
        &self.written
    }

    pub fn reset_written(&mut self) {
        self.written.clear();
    }
}

/// There is nothing to load.
pub fn dlopen_libssl(_log_level: i32) -> Result {
    log_debug!("TLS is compiled in.");
    Ok(())
}
