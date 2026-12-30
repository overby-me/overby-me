//! `src/pcsc.c` of libfido2: tokens at a reader for smart cards. It uses libpcsclite, which passes on what it is asked to the daemon
//! pcscd. Here is what these two say to each other, from `src/winscard_clnt.c` and `src/winscard_msg.h` of pcsc-lite 2.5.3 (BSD-3-Clause,
//! see `LICENSE-pcsclite`).
//!
//! **The daemon is not trusted** any more than the card: whatever it answers, there is an error or a result, and no answer is larger
//! than what was asked for.

use std::io::{self, ErrorKind, Read};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use nix::errno::Errno;
use nix::sys::socket::{MsgFlags, send};
use sd_basic::env_util::secure_getenv;
use sd_basic::log_debug;
use sd_basic::memory_util::Erased;

use super::nfc::{Applet, Card};
use crate::DeviceInfo;

/// Of all paths that libfido2 has for readers
pub const PREFIX: &str = "pcsc:";
const SLOT: &str = "pcsc://slot";
/// Others are not asked.
const READERS_MAX: usize = 8;

const SOCKET: &str = "/run/pcscd/pcscd.comm";

const VERSION_MAJOR: u32 = 4;
const VERSION_MINOR: u32 = 6;
const VERSION_MINOR_MIN: u32 = 4;
/// Before this version the number of readers is fixed.
const VERSION_MINOR_WITH_SIZE: u32 = 6;
const OLD_READERS: usize = 16;

const SCARD_ESTABLISH_CONTEXT: u32 = 0x01;
const SCARD_RELEASE_CONTEXT: u32 = 0x02;
const SCARD_CONNECT: u32 = 0x04;
const SCARD_DISCONNECT: u32 = 0x06;
const SCARD_TRANSMIT: u32 = 0x09;
const CMD_VERSION: u32 = 0x11;
const CMD_GET_READERS_STATE: u32 = 0x12;
const CMD_GET_READERS_STATE_SIZE: u32 = 0x16;
const CMD_GET_READERS_STATE_ARRAY: u32 = 0x17;

const SCARD_S_SUCCESS: u32 = 0;
const SCARD_E_SHARING_VIOLATION: u32 = 0x8010_000B;
const SCARD_E_SERVICE_STOPPED: u32 = 0x8010_001E;

const SCARD_SCOPE_SYSTEM: u32 = 2;
const SCARD_SHARE_SHARED: u32 = 2;
const SCARD_PROTOCOL_T0: u32 = 1;
const SCARD_PROTOCOL_T1: u32 = 2;
const SCARD_PROTOCOL_ANY: u32 = SCARD_PROTOCOL_T0 | SCARD_PROTOCOL_T1;
const SCARD_LEAVE_CARD: u32 = 0;

/// `SCARD_IO_REQUEST` has two numbers of the type `unsigned long`.
const IO_REQUEST_SIZE: u32 = 2 * size_of::<libc::c_ulong>() as u32;
const NAME_SIZE: usize = 128;
/// `READER_STATE`, which starts with the name
const STATE_SIZE: usize = 184;
/// Far more than any daemon has
const STATES_MAX: usize = 1024;
/// `APDULEN`
const ANSWER_MAX: usize = 264;
/// While somebody else has the card for himself
const RETRY: Duration = Duration::from_millis(100);

fn bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_ne_bytes()).collect()
}

fn check(status: u32) -> io::Result<()> {
    match status {
        SCARD_S_SUCCESS => Ok(()),
        s => Err(io::Error::other(format!("pcscd says {s:#010x}"))),
    }
}

/// The name of a reader, with zeros behind it
pub type Name = [u8; NAME_SIZE];

/// What pcscd calls a context: one conversation with it
pub struct Daemon {
    socket: UnixStream,
    minor: u32,
    context: u32,
}

impl Daemon {
    fn new() -> io::Result<Self> {
        let path = secure_getenv("PCSCLITE_CSOCK_NAME");
        let path = path.as_deref().unwrap_or(SOCKET);
        Self::with(UnixStream::connect(path)?)
    }

    pub fn with(socket: UnixStream) -> io::Result<Self> {
        let mut this = Self {
            socket,
            minor: VERSION_MINOR,
            context: 0,
        };
        let version = |minor| [VERSION_MAJOR, minor, SCARD_S_SUCCESS];
        let mut answer = this.ask(CMD_VERSION, version(this.minor))?;
        // An older one refuses, and says what it has.
        if let [VERSION_MAJOR, minor, SCARD_E_SERVICE_STOPPED] = answer
            && (VERSION_MINOR_MIN..VERSION_MINOR).contains(&minor)
        {
            this.minor = minor;
            answer = this.ask(CMD_VERSION, version(minor))?;
        }
        check(answer[2])?;
        let request = [SCARD_SCOPE_SYSTEM, 0, SCARD_S_SUCCESS];
        let [_, context, status] = this.ask(SCARD_ESTABLISH_CONTEXT, request)?;
        check(status)?;
        this.context = context;
        Ok(this)
    }

    fn send(&mut self, command: u32, request: &[u8]) -> io::Result<()> {
        let header = bytes(&[request.len() as u32, command]);
        self.write(&[&header, request].concat())
    }

    /// There shall be no signal if pcscd is gone.
    fn write(&self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            match send(self.socket.as_raw_fd(), data, MsgFlags::MSG_NOSIGNAL) {
                Ok(n) => data = &data[n..],
                Err(Errno::EINTR) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn receive<const N: usize>(&mut self) -> io::Result<[u32; N]> {
        let mut words = [[0; 4]; N];
        self.socket.read_exact(words.as_flattened_mut())?;
        Ok(words.map(u32::from_ne_bytes))
    }

    /// An answer has the same form as what it is for.
    fn ask<const N: usize>(&mut self, command: u32, request: [u32; N]) -> io::Result<[u32; N]> {
        self.send(command, &bytes(&request))?;
        self.receive()
    }

    pub fn readers(&mut self) -> io::Result<Vec<Name>> {
        let has_size = self.minor >= VERSION_MINOR_WITH_SIZE;
        let n = if has_size {
            self.send(CMD_GET_READERS_STATE_SIZE, &[])?;
            let [n] = self.receive()?;
            n as usize
        } else {
            OLD_READERS
        };
        if n > STATES_MAX {
            let what = format!("pcscd has {n} readers");
            return Err(io::Error::new(ErrorKind::InvalidData, what));
        }
        let command = if has_size {
            CMD_GET_READERS_STATE_ARRAY
        } else {
            CMD_GET_READERS_STATE
        };
        self.send(command, &[])?;
        let mut states = vec![0; n * STATE_SIZE];
        self.socket.read_exact(&mut states)?;
        let names = states.as_chunks::<STATE_SIZE>().0.iter();
        let names = names.filter_map(|s| s.first_chunk::<NAME_SIZE>());
        Ok(names.filter(|n| n[0] != 0).copied().collect())
    }

    pub fn open(mut self, reader: &Name) -> io::Result<Reader> {
        // Handle, protocol and status follow for the answer.
        let end = [
            SCARD_SHARE_SHARED,
            SCARD_PROTOCOL_ANY,
            0,
            0,
            SCARD_S_SUCCESS,
        ];
        // There has to be a zero.
        let mut name = *reader;
        name[NAME_SIZE - 1] = 0;
        let request = [&bytes(&[self.context]), &name[..], &bytes(&end)].concat();
        self.send(SCARD_CONNECT, &request)?;
        let mut before = [0; 4 + NAME_SIZE];
        self.socket.read_exact(&mut before)?;
        let [_, _, card, protocol, status] = self.receive()?;
        check(status)?;
        let reader = Reader {
            daemon: self,
            card,
            protocol,
            answer: None,
        };
        if !matches!(protocol, SCARD_PROTOCOL_T0 | SCARD_PROTOCOL_T1) {
            let what = format!("the card has the protocol {protocol}");
            return Err(io::Error::new(ErrorKind::InvalidData, what));
        }
        Ok(reader)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if self.context != 0 {
            let _ = self.ask(SCARD_RELEASE_CONTEXT, [self.context, SCARD_S_SUCCESS]);
        }
    }
}

/// A card at a reader
pub struct Reader {
    daemon: Daemon,
    card: u32,
    protocol: u32,
    /// To the last command
    answer: Option<Erased>,
}

impl Reader {
    /// The path is that of libfido2. `None` if there is no card.
    pub fn open(path: &str) -> Option<Self> {
        let number = path
            .strip_prefix(SLOT)
            .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|n| n.parse().ok())
            .filter(|n| *n < READERS_MAX);
        let Some(number) = number else {
            log_debug!("FIDO2: {path} is no reader for smart cards.");
            return None;
        };
        Self::with_number(number)
            .inspect_err(|e| log_debug!("FIDO2: there is no card at {path}: {e}"))
            .ok()
    }

    fn with_number(number: usize) -> io::Result<Self> {
        let mut daemon = Daemon::new()?;
        let readers = daemon.readers()?;
        let reader = readers.get(number).ok_or(ErrorKind::NotFound)?;
        daemon.open(reader)
    }

    fn transmit(&mut self, command: &[u8]) -> io::Result<Erased> {
        let request = [
            self.card,
            self.protocol,
            IO_REQUEST_SIZE,
            command.len() as u32,
            SCARD_PROTOCOL_ANY,
            IO_REQUEST_SIZE,
            ANSWER_MAX as u32,
            SCARD_S_SUCCESS,
        ];
        loop {
            self.daemon.send(SCARD_TRANSMIT, &bytes(&request))?;
            self.daemon.write(command)?;
            let [_, _, _, _, _, _, size, status] = self.daemon.receive::<8>()?;
            if status == SCARD_E_SHARING_VIOLATION {
                std::thread::sleep(RETRY);
                continue;
            }
            check(status)?;
            let size = size as usize;
            if size > ANSWER_MAX {
                let what = format!("an answer of {size} bytes");
                return Err(io::Error::new(ErrorKind::InvalidData, what));
            }
            let mut answer = Erased::from(vec![0; size]);
            self.daemon.socket.read_exact(&mut answer)?;
            return Ok(answer);
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let request = [self.card, SCARD_LEAVE_CARD, SCARD_S_SUCCESS];
        let _ = self.daemon.ask(SCARD_DISCONNECT, request);
    }
}

impl Card for Reader {
    fn write(&mut self, command: &[u8]) -> Option<()> {
        self.answer = self
            .transmit(command)
            .inspect_err(|e| log_debug!("FIDO2: failed to ask the card: {e}"))
            .ok();
        self.answer.as_ref().map(|_| ())
    }

    fn read(&mut self, answer: &mut [u8]) -> Option<usize> {
        let a = self.answer.take()?;
        if a.is_empty() || a.len() > answer.len() {
            log_debug!("FIDO2: an answer of {} bytes from the card", a.len());
            return None;
        }
        answer[..a.len()].copy_from_slice(&a);
        Some(a.len())
    }
}

/// The tokens at the readers. Whether pcscd is there or not is nobody's business.
pub fn devices() -> impl Iterator<Item = DeviceInfo> {
    let readers = Daemon::new().and_then(|mut d| d.readers());
    let readers = readers
        .inspect_err(|e| log_debug!("FIDO2: failed to ask pcscd for its readers: {e}"))
        .unwrap_or_default();
    let readers = readers.into_iter().take(READERS_MAX).enumerate();
    readers.filter_map(|(i, name)| {
        let reader = Daemon::new()
            .and_then(|d| d.open(&name))
            .inspect_err(|e| log_debug!("FIDO2: there is no card at reader {i}: {e}"))
            .ok()?;
        Applet::select(Box::new(reader)).ok()?;
        let name = name.split(|b| *b == 0).next()?;
        Some(DeviceInfo {
            path: format!("{SLOT}{i}"),
            manufacturer: "PC/SC".into(),
            product: String::from_utf8_lossy(name).into_owned(),
        })
    })
}
