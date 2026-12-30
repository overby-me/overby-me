//! A non-blocking stream socket, with or without TLS.

use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};

use rustls::pki_types::CertificateDer;
use rustls::{ClientConnection, Connection, ServerConnection};

/// What one read from the socket asks for.
const READ_SIZE: usize = 64 * 1024;

/// What carries the bytes: a socket, or a connection with TLS to a proxy, and what of its data nobody has taken yet.
enum Carrier {
    Socket(OwnedFd),
    Tunnel(Box<Transport>, Vec<u8>),
}

fn to_io(e: TransportError) -> io::Error {
    match e {
        TransportError::Io(e) => e,
        TransportError::Tls(e) => io::Error::other(e),
    }
}

impl Read for Carrier {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = match self {
            Self::Socket(fd) => {
                // SAFETY: the kernel writes at most `buf.len()` bytes.
                unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) }
            }
            Self::Tunnel(t, data) => {
                if data.is_empty() && t.read(data).map_err(to_io)? == Progress::Blocked {
                    return Err(ErrorKind::WouldBlock.into());
                }
                let n = data.len().min(buf.len());
                buf[..n].copy_from_slice(&data[..n]);
                data.drain(..n);
                return Ok(n);
            }
        };
        usize::try_from(n).ok().ok_or(io::Error::last_os_error())
    }
}

impl Write for Carrier {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = match self {
            Self::Socket(fd) => {
                // SAFETY: the buffer is valid for the length given.
                unsafe {
                    libc::send(
                        fd.as_raw_fd(),
                        buf.as_ptr().cast(),
                        buf.len(),
                        libc::MSG_NOSIGNAL,
                    )
                }
            }
            Self::Tunnel(t, _) => {
                let mut left = buf.to_vec();
                t.write(&mut left).map_err(to_io)?;
                return match buf.len() - left.len() {
                    0 => Err(ErrorKind::WouldBlock.into()),
                    n => Ok(n),
                };
            }
        };
        usize::try_from(n).ok().ok_or(io::Error::last_os_error())
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Socket(_) => Ok(()),
            Self::Tunnel(t, _) => match t.flush_tls().map_err(to_io)? {
                Progress::Blocked => Err(ErrorKind::WouldBlock.into()),
                _ => Ok(()),
            },
        }
    }
}

#[derive(Debug)]
pub enum TransportError {
    Io(io::Error),
    Tls(rustls::Error),
}

impl From<io::Error> for TransportError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::Tls(e) => e.fmt(f),
        }
    }
}

/// The result of an operation that does not wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    Done,
    /// See [`Transport::events`].
    Blocked,
    /// Only when reading: there will be nothing more.
    End,
}

pub struct Transport {
    carrier: Carrier,
    tls: Option<Connection>,
    /// The peer was gone without a word, which TLS has one for.
    truncated: bool,
    /// Something was wrong with what the peer has sent.
    failed: bool,
}

fn again(e: &io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
}

impl Transport {
    pub fn new(socket: OwnedFd) -> Self {
        Self {
            carrier: Carrier::Socket(socket),
            tls: None,
            truncated: false,
            failed: false,
        }
    }

    pub fn server(socket: OwnedFd, tls: ServerConnection) -> Self {
        Self {
            carrier: Carrier::Socket(socket),
            tls: Some(tls.into()),
            truncated: false,
            failed: false,
        }
    }

    /// TLS over a connection that is there. What it has to say already must have been read.
    pub fn client(connection: Self, tls: ClientConnection) -> Self {
        Self {
            carrier: match connection {
                Self {
                    carrier: carrier @ Carrier::Socket(_),
                    tls: None,
                    ..
                } => carrier,
                t => Carrier::Tunnel(Box::new(t), Vec::new()),
            },
            tls: Some(tls.into()),
            truncated: false,
            failed: false,
        }
    }

    /// Whether both sides want that, once the handshake is over.
    pub fn is_http2(&self) -> bool {
        self.tls
            .as_ref()
            .is_some_and(|t| t.alpn_protocol() == Some(b"h2"))
    }

    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        match &self.carrier {
            Carrier::Socket(fd) => fd.as_fd(),
            Carrier::Tunnel(t, _) => t.fd(),
        }
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd().as_raw_fd()
    }

    pub fn peer_certificates(&self) -> &[CertificateDer<'static>] {
        self.tls
            .as_ref()
            .and_then(|t| t.peer_certificates())
            .unwrap_or_default()
    }

    pub fn is_handshaking(&self) -> bool {
        self.tls.as_ref().is_some_and(|t| t.is_handshaking())
    }

    /// What to poll for after [`Progress::Blocked`], if `events` is what the caller waits for.
    pub fn events(&self, events: u32) -> u32 {
        if let Carrier::Tunnel(t, _) = &self.carrier
            && !t.flushed()
        {
            return events | libc::EPOLLOUT as u32;
        }
        match &self.tls {
            Some(t) if t.is_handshaking() => {
                (if t.wants_write() {
                    libc::EPOLLOUT
                } else {
                    libc::EPOLLIN
                }) as u32
            }
            Some(t) if t.wants_write() => events | libc::EPOLLOUT as u32,
            _ => events,
        }
    }

    fn flush_tls(&mut self) -> Result<Progress, TransportError> {
        if let Some(tls) = &mut self.tls {
            while tls.wants_write() {
                match tls.write_tls(&mut self.carrier) {
                    Ok(_) => {}
                    Err(e) if again(&e) => return Ok(Progress::Blocked),
                    Err(e) => return Err(e.into()),
                }
            }
        }
        match self.carrier.flush() {
            Err(e) if again(&e) => Ok(Progress::Blocked),
            r => Ok(r.map(|()| Progress::Done)?),
        }
    }

    /// Reads from the socket once.
    fn receive_tls(&mut self) -> Result<Progress, TransportError> {
        let Some(tls) = &mut self.tls else {
            return Ok(Progress::Done);
        };
        match tls.read_tls(&mut self.carrier) {
            Ok(0) => {
                self.truncated = true;
                return Ok(Progress::End);
            }
            Ok(_) => {}
            Err(e) if again(&e) => return Ok(Progress::Blocked),
            // Also what is too much for rustls to keep
            Err(e) => {
                self.failed = true;
                return Err(e.into());
            }
        }
        if let Err(e) = tls.process_new_packets() {
            // Tell the peer what is wrong with it.
            let _ = self.flush_tls();
            self.failed = true;
            return Err(TransportError::Tls(e));
        }
        Ok(Progress::Done)
    }

    /// Goes on with the handshake.
    pub fn handshake(&mut self) -> Result<Progress, TransportError> {
        while self.is_handshaking() {
            if self.flush_tls()? == Progress::Blocked {
                return Ok(Progress::Blocked);
            }
            if !self.is_handshaking() {
                break;
            }
            match self.receive_tls()? {
                Progress::Done => {}
                p => return Ok(p),
            }
        }
        self.flush_tls()
    }

    /// Appends what is there to `input`.
    pub fn read(&mut self, input: &mut Vec<u8>) -> Result<Progress, TransportError> {
        if self.tls.is_none() {
            let old = input.len();
            input.resize(old + READ_SIZE, 0);
            let r = self.carrier.read(&mut input[old..]);
            input.truncate(old + *r.as_ref().unwrap_or(&0));
            return match r {
                Ok(0) => Ok(Progress::End),
                Ok(_) => Ok(Progress::Done),
                Err(e) if again(&e) => Ok(Progress::Blocked),
                Err(e) => Err(e.into()),
            };
        }

        match self.handshake()? {
            Progress::Done => {}
            p => return Ok(p),
        }
        loop {
            let old = input.len();
            if let Some(tls) = &mut self.tls {
                // This also appends when it returns an error.
                let r = tls.reader().read_to_end(input);
                if input.len() > old {
                    return Ok(Progress::Done);
                }
                match r {
                    // The peer has said that it is done.
                    Ok(_) => return Ok(Progress::End),
                    // Many do not bother to say so.
                    Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
                        self.truncated = true;
                        return Ok(Progress::End);
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e.into()),
                }
            }
            match self.receive_tls()? {
                Progress::Done => {}
                p => return Ok(p),
            }
            // For example a new key.
            self.flush_tls()?;
        }
    }

    /// Sends from the beginning of `output`, and removes what was sent.
    pub fn write(&mut self, output: &mut Vec<u8>) -> Result<Progress, TransportError> {
        if self.is_handshaking() {
            match self.handshake()? {
                Progress::Done => {}
                Progress::Blocked => return Ok(Progress::Blocked),
                Progress::End => return Err(io::Error::from(ErrorKind::UnexpectedEof).into()),
            }
        }
        let mut sent = 0;
        let r = loop {
            if sent == output.len() {
                break self.flush_tls();
            }
            let r = match &mut self.tls {
                // Takes over as much as it has room for, which is nothing if we do not flush it.
                Some(tls) => match tls.writer().write(&output[sent..]) {
                    Ok(n) => {
                        sent += n;
                        match self.flush_tls() {
                            Ok(Progress::Done) => continue,
                            r => break r,
                        }
                    }
                    Err(e) => Err(e),
                },
                None => self.carrier.write(&output[sent..]),
            };
            match r {
                Ok(n) => sent += n,
                Err(e) if again(&e) => break Ok(Progress::Blocked),
                Err(e) => break Err(e.into()),
            }
        };
        output.drain(..sent);
        r
    }

    /// Whether everything that was given to [`Self::write`] is on its way.
    pub fn flushed(&self) -> bool {
        self.tls.as_ref().is_none_or(|t| !t.wants_write())
            && match &self.carrier {
                Carrier::Socket(_) => true,
                Carrier::Tunnel(t, _) => t.flushed(),
            }
    }

    /// Tells the peer that there will be nothing more. What it still sends is dropped, or the kernel would reset
    /// the connection and the peer lose what we sent last.
    pub fn shutdown(mut self) {
        // After an error this would say that all is well and complete, and rustls does not send an alert for every error.
        if !self.failed
            && let Some(tls) = &mut self.tls
        {
            tls.send_close_notify();
            let _ = self.flush_tls();
        }
        if let Carrier::Tunnel(t, _) = self.carrier {
            return t.shutdown();
        }
        // SAFETY: takes a descriptor and a number.
        unsafe { libc::shutdown(self.raw_fd(), libc::SHUT_WR) };
        let mut buf = [0; 4096];
        for _ in 0..256 {
            if !self.carrier.read(&mut buf).is_ok_and(|n| n > 0) {
                break;
            }
        }
    }
}
