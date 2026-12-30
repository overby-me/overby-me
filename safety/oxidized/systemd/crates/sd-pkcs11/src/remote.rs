//! `rpc-client.c`, `rpc-message.c`, `rpc-transport.c`: a module that runs in another process, `p11-kit remote` or `p11-kit server`, which is at
//! the other end of a socket. What comes from there is not trusted.
//!
//! A message has the number of the function, a text that says which arguments there are, and the arguments. All numbers are in big endian.

use std::cell::RefCell;
use std::ffi::{CStr, OsStr, OsString};
use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nix::sys::socket::{
    AddressFamily, MsgFlags, SockFlag, SockType, VsockAddr, connect, send, socket,
};
use sd_basic::log_debug;
use sd_basic::memory_util::Erased;

use crate::capi::*;
use crate::config::is_space;
use crate::module::{Calls, MAX_VALUE, Mechanism, Wanted};
use crate::uri::{Attribute, percent_decode};
use crate::{Error, Result};

/// The first message, which tells the other side that this is the same protocol.
const HANDSHAKE: &[u8] = b"PRIVATE-GNOME-KEYRING-PKCS11-PROTOCOL-V-1";
/// Version 2 only changes functions that are not here, and one that is used as in version 1.
const VERSION: u8 = 1;
/// More than any answer needs. C takes up to 4 GiB.
const MAX_MESSAGE: usize = 2 * MAX_VALUE;
const MAX_ARGUMENTS: usize = 128;
const STOP_TIMEOUT: Duration = Duration::from_secs(3);

const PARSE_ERROR: Error = Error(CKR_DEVICE_ERROR);

/// A function: its number, its arguments, and what comes back.
struct Call(u32, &'static str, &'static str);

const ERROR: Call = Call(0, "", "u");
const INITIALIZE: Call = Call(1, "ayyay", "");
const FINALIZE: Call = Call(2, "", "");
const GET_INFO: Call = Call(3, "", "vsusv");
const GET_SLOT_LIST: Call = Call(4, "yfu", "au");
const GET_SLOT_INFO: Call = Call(5, "u", "ssuvv");
const GET_TOKEN_INFO: Call = Call(6, "u", "ssssuuuuuuuuuuuvvs");
const GET_MECHANISM_INFO: Call = Call(8, "uu", "uuu");
const OPEN_SESSION: Call = Call(10, "uu", "u");
const CLOSE_SESSION: Call = Call(11, "u", "");
const GET_SESSION_INFO: Call = Call(13, "u", "uuuu");
const LOGIN: Call = Call(18, "uuay", "");
const DESTROY_OBJECT: Call = Call(22, "uu", "");
const GET_ATTRIBUTE_VALUE: Call = Call(24, "uufA", "aAu");
const FIND_OBJECTS_INIT: Call = Call(26, "uaA", "");
const FIND_OBJECTS: Call = Call(27, "ufu", "au");
const FIND_OBJECTS_FINAL: Call = Call(28, "u", "");
const DECRYPT_INIT: Call = Call(33, "uMu", "");
const DECRYPT: Call = Call(34, "uayfy", "ay");
const DERIVE_KEY: Call = Call(62, "uMuaA", "u");
const GENERATE_RANDOM: Call = Call(64, "ufy", "ay");

/// A request. There may be a PIN in it.
struct Request(Erased);

fn size(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

impl Request {
    fn new(call: &Call) -> Self {
        let mut r = Self(Erased::from(Vec::new()));
        r.u32(call.0);
        r.bytes(Some(call.1.as_bytes()));
        r
    }

    /// Erases the old memory if the data has to move.
    fn add(&mut self, data: &[u8]) {
        let mut new = Vec::with_capacity(self.0.len() + data.len());
        new.extend_from_slice(&self.0);
        new.extend_from_slice(data);
        self.0 = Erased::from(new);
    }

    fn u8(&mut self, v: u8) {
        self.add(&[v]);
    }

    fn u32(&mut self, v: u32) {
        self.add(&v.to_be_bytes());
    }

    #[allow(clippy::useless_conversion, reason = "only on 64 bit")]
    fn ulong(&mut self, v: CK_ULONG) {
        self.add(&u64::from(v).to_be_bytes());
    }

    fn bytes(&mut self, v: Option<&[u8]>) {
        match v {
            Some(v) => {
                self.u32(size(v.len()));
                self.add(v);
            }
            None => self.u32(u32::MAX),
        }
    }

    /// `ay`, where the first byte says that there is data and not only its size.
    fn byte_array(&mut self, v: Option<&[u8]>) {
        self.u8(1);
        self.bytes(v);
    }

    /// `aA`
    fn attributes(&mut self, attributes: &[Attribute]) {
        self.u32(size(attributes.len()));
        for a in attributes {
            self.u32(u32::try_from(a.kind).unwrap_or(u32::MAX));
            self.u8(1);
            self.u32(size(a.value.len()));
            match Kind::of(a.kind) {
                Kind::Byte => self.u8(a.value.first().copied().unwrap_or_default()),
                Kind::Ulong => self.ulong(a.as_ulong().unwrap_or_default()),
                Kind::Bytes => self.bytes(Some(&a.value)),
            }
        }
    }

    /// `M`
    fn mechanism(&mut self, m: &Mechanism<'_>) {
        match *m {
            Mechanism::RsaPkcs => self.u32(size(CKM_RSA_PKCS as usize)),
            Mechanism::RsaPkcsOaep { hash, mgf } => {
                self.u32(size(CKM_RSA_PKCS_OAEP as usize));
                self.u8(1);
                self.ulong(hash);
                self.ulong(mgf);
                self.ulong(CKZ_DATA_SPECIFIED);
                self.bytes(None);
            }
            Mechanism::Ecdh1Derive { public_data } => {
                self.u32(size(CKM_ECDH1_DERIVE as usize));
                self.u8(1);
                self.ulong(CKD_NULL);
                self.bytes(None);
                self.bytes(Some(public_data));
            }
        }
    }
}

/// How the value of an attribute is sent. Only for those that are used here.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Byte,
    Ulong,
    Bytes,
}

impl Kind {
    fn of(kind: CK_ULONG) -> Self {
        match kind {
            CKA_TOKEN | CKA_SENSITIVE | CKA_DECRYPT | CKA_DERIVE | CKA_EXTRACTABLE => Self::Byte,
            CKA_CLASS | CKA_CERTIFICATE_TYPE | CKA_KEY_TYPE => Self::Ulong,
            _ => Self::Bytes,
        }
    }
}

/// An answer. Every function fails at its end.
pub(crate) struct Answer {
    data: Erased,
    at: usize,
}

impl Answer {
    pub(crate) fn new(data: impl Into<Erased>) -> Self {
        Self {
            data: data.into(),
            at: 0,
        }
    }

    fn take(&mut self, n: usize) -> Result<&[u8]> {
        let end = self.at.checked_add(n).ok_or(PARSE_ERROR)?;
        let data = self.data.get(self.at..end).ok_or(PARSE_ERROR)?;
        self.at = end;
        Ok(data)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.take(N)?.try_into().map_err(|_size| PARSE_ERROR)
    }

    fn u8(&mut self) -> Result<u8> {
        self.array::<1>().map(|[b]| b)
    }

    fn u32(&mut self) -> Result<u32> {
        self.array().map(u32::from_be_bytes)
    }

    fn ulong(&mut self) -> Result<CK_ULONG> {
        let n = self.array().map(u64::from_be_bytes)?;
        CK_ULONG::try_from(n).map_err(|_e| PARSE_ERROR)
    }

    fn length(&mut self) -> Result<Option<usize>> {
        match self.u32()? {
            u32::MAX => Ok(None),
            n => Ok(Some(n as usize)),
        }
    }

    /// Nothing for data that is not there
    pub(crate) fn bytes(&mut self) -> Result<&[u8]> {
        let n = self.length()?.unwrap_or(0);
        self.take(n)
    }

    fn version(&mut self) -> Result<CK_VERSION> {
        let [major, minor] = self.array()?;
        Ok(CK_VERSION { major, minor })
    }

    /// A text that is padded to this size
    pub(crate) fn text<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.bytes()?.try_into().map_err(|_size| {
            log_debug!("invalid length space padded string received");
            PARSE_ERROR
        })
    }

    /// `ay`. The error comes with the size that is needed.
    pub(crate) fn byte_array(&mut self) -> Result<std::result::Result<&[u8], CK_ULONG>> {
        if self.u8()? == 0 {
            return Ok(Err(self.u32()?.into()));
        }
        self.bytes().map(Ok)
    }

    /// `au`. Returns how many there are.
    pub(crate) fn ulong_array(&mut self, out: Option<&mut [CK_ULONG]>) -> Result<CK_ULONG> {
        let valid = self.u8()? != 0;
        let n = self.u32()?;
        let Some(out) = out else {
            return Ok(n.into());
        };
        let out = out
            .get_mut(..n as usize)
            .filter(|_| valid)
            .ok_or(Error(CKR_BUFFER_TOO_SMALL))?;
        for v in out {
            *v = self.ulong()?;
        }
        Ok(n.into())
    }

    /// One of `aA`: its number, its size, and its value, which is not there if only the size was asked for.
    pub(crate) fn attribute(&mut self) -> Result<(CK_ULONG, CK_ULONG, Erased)> {
        let kind = self.u32()?.into();
        if self.u8()? == 0 {
            return Ok((kind, CK_UNAVAILABLE_INFORMATION, Erased::from(Vec::new())));
        }
        let size = self.u32()?.into();
        let value = match Kind::of(kind) {
            Kind::Byte => vec![self.u8()?],
            Kind::Ulong => self.ulong()?.to_ne_bytes().to_vec(),
            Kind::Bytes => self.bytes()?.to_vec(),
        };
        Ok((kind, size, Erased::from(value)))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Address {
    /// `|COMMAND ARGUMENT...`
    Command(Vec<OsString>),
    /// `unix:path=/PATH`
    Unix(PathBuf),
    /// `vsock:cid=NUMBER;port=NUMBER`
    Vsock { cid: u32, port: u32 },
}

/// `p11_argv_parse()`: every blank ends an argument, so there are empty ones between two of them.
pub(crate) fn split_arguments(s: &[u8]) -> Option<Vec<OsString>> {
    let mut arguments = Vec::new();
    let mut argument = Vec::new();
    let mut quote = None;
    let mut bytes = s.iter().copied();
    while let Some(b) = bytes.next() {
        match quote {
            Some(q) if q == b => quote = None,
            Some(q) if b == b'\\' => {
                let next = bytes.next()?;
                if next != q {
                    argument.push(b'\\');
                }
                argument.push(next);
            }
            Some(_) => argument.push(b),
            None if is_space(b) => arguments.push(std::mem::take(&mut argument)),
            None if matches!(b, b'\'' | b'"') => quote = Some(b),
            None if b == b'\\' => argument.extend([b, bytes.next()?]),
            None => argument.push(b),
        }
    }
    if !argument.is_empty() {
        arguments.push(argument);
    }
    (1..=MAX_ARGUMENTS)
        .contains(&arguments.len())
        .then(|| arguments.into_iter().map(OsString::from_vec).collect())
}

/// Like `strtoul()` with base 0
fn parse_u32(s: &str) -> Option<u32> {
    let (digits, base) = match s.strip_prefix("0x").or(s.strip_prefix("0X")) {
        Some(hex) => (hex, 16),
        None if s.starts_with('0') => (s, 8),
        None => (s, 10),
    };
    u32::from_str_radix(digits, base).ok()
}

/// `p11_vsock_parse_addr()`. The CID has to be given to connect.
fn parse_vsock(s: &[u8]) -> Option<Address> {
    let (mut cid, mut port) = (None, None);
    let s = std::str::from_utf8(s).ok()?;
    for part in s.strip_suffix(';').unwrap_or(s).split(';') {
        match part.split_once('=')? {
            ("cid", n) => cid = Some(parse_u32(n)?),
            ("port", n) => port = Some(parse_u32(n)?),
            _ => return None,
        }
    }
    Some(Address::Vsock {
        cid: cid.filter(|c| *c != libc::VMADDR_CID_ANY)?,
        port: port?,
    })
}

impl Address {
    pub(crate) fn parse(remote: &[u8]) -> Option<Self> {
        if let Some(command) = remote.strip_prefix(b"|") {
            return split_arguments(command).map(Self::Command);
        }
        if let Some(path) = remote.strip_prefix(b"unix:path=")
            && path.starts_with(b"/")
        {
            return percent_decode(path).map(|p| Self::Unix(PathBuf::from(OsStr::from_bytes(&p))));
        }
        parse_vsock(remote.strip_prefix(b"vsock:")?)
    }

    /// The error `CKR_DEVICE_REMOVED` says that nobody is there, which is none.
    fn connect(&self) -> Result<Connection> {
        let nobody = |e: &dyn std::fmt::Display| {
            log_debug!("failed to connect to socket: {e}");
            Error(CKR_DEVICE_REMOVED)
        };
        let (socket, child) = match self {
            Self::Command(arguments) => {
                let (socket, child) = execute(arguments)?;
                (socket, Some(child))
            }
            Self::Unix(path) => {
                let s = UnixStream::connect(path).map_err(|e| nobody(&e))?;
                (s.into(), None)
            }
            Self::Vsock { cid, port } => {
                let flags = SockFlag::SOCK_CLOEXEC;
                let s = socket(AddressFamily::Vsock, SockType::Stream, flags, None)
                    .map_err(|_e| Error(CKR_GENERAL_ERROR))?;
                connect(s.as_raw_fd(), &VsockAddr::new(*cid, *port)).map_err(|e| nobody(&e))?;
                (s, None)
            }
        };
        Ok(Connection {
            socket: Some(socket),
            child,
            next: 0x10,
        })
    }
}

/// `rpc_exec_connect()`: one socket is standard input and output of the program.
fn execute(arguments: &[OsString]) -> Result<(OwnedFd, Child)> {
    let failed = |e: &std::io::Error| {
        log_debug!("couldn't execute program for rpc: {arguments:?}: {e}");
        PARSE_ERROR
    };
    let (ours, theirs) = UnixStream::pair().map_err(|e| failed(&e))?;
    let again = theirs.try_clone().map_err(|e| failed(&e))?;
    let (program, arguments) = arguments.split_first().ok_or(PARSE_ERROR)?;
    let mut command = Command::new(program);
    command
        .args(arguments)
        .stdin(Stdio::from(OwnedFd::from(theirs)))
        .stdout(Stdio::from(OwnedFd::from(again)));
    // Nothing else of ours is for this program. Failing on old kernels is no reason to stop.
    let close_others = || {
        // SAFETY: the call only marks descriptors, of which this process has a copy of its own.
        unsafe {
            libc::syscall(
                libc::SYS_close_range,
                3,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            )
        };
        Ok(())
    };
    // SAFETY: the function only makes a system call.
    unsafe { command.pre_exec(close_others) };
    let child = command.spawn().map_err(|e| failed(&e))?;
    Ok((ours.into(), child))
}

struct Connection {
    /// `None` after an error, after which nobody knows where a message starts.
    socket: Option<OwnedFd>,
    child: Option<Child>,
    /// The number of the next message
    next: u32,
}

impl Drop for Connection {
    /// `rpc_exec_wait_or_terminate()`
    fn drop(&mut self) {
        self.socket = None;
        let Some(child) = &mut self.child else {
            return;
        };
        let start = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(None) if start.elapsed() < STOP_TIMEOUT => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) => {
                    log_debug!("process {} did not exit, terminating", child.id());
                    let pid = nix::unistd::Pid::from_raw(child.id().cast_signed());
                    let _ = nix::sys::signal::kill(pid, nix::sys::signal::SIGTERM);
                    break child.wait();
                }
                Ok(Some(status)) => break Ok(status),
                Err(e) => break Err(e),
            }
        };
        match status {
            Ok(s) if s.success() => {}
            Ok(s) => match s.signal() {
                Some(n) => log_debug!("process {} was terminated with signal {n}", child.id()),
                None => log_debug!("process {} failed: {s}", child.id()),
            },
            Err(e) => log_debug!("failed to wait for executed child: {}: {e}", child.id()),
        }
    }
}

impl Connection {
    fn write(socket: &OwnedFd, mut data: &[u8]) -> std::io::Result<()> {
        while !data.is_empty() {
            match send(socket.as_raw_fd(), data, MsgFlags::MSG_NOSIGNAL) {
                Ok(n) => data = &data[n..],
                Err(nix::errno::Errno::EINTR | nix::errno::Errno::EAGAIN) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Memory is only taken for what has arrived, whatever size the other side claims.
    fn read(socket: &OwnedFd, n: usize) -> std::io::Result<Vec<u8>> {
        let mut data = Vec::new();
        let mut file = std::fs::File::from(socket.try_clone()?);
        file.by_ref().take(n as u64).read_to_end(&mut data)?;
        if data.len() < n {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        Ok(data)
    }

    /// `rpc_transport_authenticate()`: both say which version they know. The byte is also the place for credentials on some systems.
    fn authenticate(&self, version: u8) -> Result {
        let socket = self.socket.as_ref().ok_or(PARSE_ERROR)?;
        Self::write(socket, &[version])
            .and_then(|()| Self::read(socket, 1))
            .map(|_version| ())
            .map_err(|e| {
                log_debug!("couldn't exchange socket credentials: {e}");
                PARSE_ERROR
            })
    }

    /// Sends a message and waits for the one with the same number.
    fn exchange(&mut self, name: &[u8], request: &[u8]) -> Result<Erased> {
        let socket = self.socket.as_ref().ok_or(PARSE_ERROR)?;
        let code = self.next;
        self.next = self.next.wrapping_add(1).max(1);
        let mut header = Vec::with_capacity(12);
        for n in [code, size(name.len()), size(request.len())] {
            header.extend(n.to_be_bytes());
        }
        let r = (|| {
            for part in [&header, name, request] {
                Self::write(socket, part)?;
            }
            let header = Self::read(socket, 12)?;
            let field = |i: usize| {
                header
                    .get(i * 4..)
                    .and_then(<[u8]>::first_chunk)
                    .map_or(0, |b| u32::from_be_bytes(*b))
            };
            let (options, data) = (field(1) as usize, field(2) as usize);
            if field(0) != code || options > MAX_MESSAGE || data > MAX_MESSAGE {
                return Err(std::io::Error::other("invalid header"));
            }
            Self::read(socket, options)?;
            Self::read(socket, data)
        })();
        r.map(Erased::from).map_err(|e| {
            log_debug!("closing socket due to protocol failure: {e}");
            self.socket = None;
            PARSE_ERROR
        })
    }
}

pub struct Remote {
    /// The name of the module goes with every message.
    name: Vec<u8>,
    address: Address,
    /// `None` if there is nobody at the other end. Such a module has no slots.
    connection: RefCell<Option<Connection>>,
}

impl Remote {
    /// `p11_rpc_transport_new()`. `None` if nobody understands the address.
    pub fn new(remote: &[u8], name: &[u8]) -> Option<Self> {
        let address = Address::parse(remote);
        if address.is_none() {
            log_debug!("remote not supported: {}", String::from_utf8_lossy(remote));
        }
        Some(Self {
            name: name.to_vec(),
            address: address?,
            connection: RefCell::new(None),
        })
    }

    fn request(&self, call: &Call, arguments: impl FnOnce(&mut Request)) -> Result<Answer> {
        let mut request = Request::new(call);
        arguments(&mut request);
        let mut connection = self.connection.borrow_mut();
        let connection = connection.as_mut().ok_or(Error(CKR_DEVICE_REMOVED))?;
        let data = connection.exchange(&self.name, &request.0)?;

        let mut answer = Answer::new(data);
        let number = answer.u32()?;
        let failed = number == ERROR.0;
        let expected = if failed { &ERROR } else { call };
        if number != expected.0 || answer.bytes()? != expected.2.as_bytes() {
            log_debug!("invalid rpc response: call mismatch");
            return Err(PARSE_ERROR);
        }
        if failed {
            let e = answer.ulong()?;
            return Err(if e == CKR_OK { PARSE_ERROR } else { Error(e) });
        }
        Ok(answer)
    }

    /// The same for a function that needs a slot or a session, which nobody can have without a connection.
    fn call(
        &self,
        call: &Call,
        without: CK_RV,
        arguments: impl FnOnce(&mut Request),
    ) -> Result<Answer> {
        let connected = self.connection.borrow().is_some();
        self.request(call, arguments)
            .map_err(|e| if connected { e } else { Error(without) })
    }

    fn slot(&self, call: &Call, arguments: impl FnOnce(&mut Request)) -> Result<Answer> {
        self.call(call, CKR_SLOT_ID_INVALID, arguments)
    }

    fn session(&self, call: &Call, arguments: impl FnOnce(&mut Request)) -> Result<Answer> {
        self.call(call, CKR_SESSION_HANDLE_INVALID, arguments)
    }

    /// An old server only knows version 0 and hangs up otherwise.
    fn connect(&self) -> Result<Connection> {
        let c = self.address.connect()?;
        if c.authenticate(VERSION).is_ok() {
            return Ok(c);
        }
        drop(c);
        let c = self.address.connect()?;
        c.authenticate(0).map(|()| c)
    }
}

fn padded<const N: usize>(s: &str) -> [u8; N] {
    let mut text = [b' '; N];
    text.iter_mut().zip(s.bytes()).for_each(|(t, b)| *t = b);
    text
}

impl Calls for Remote {
    fn initialize(&self, reserved: Option<&CStr>) -> Result {
        match self.connect() {
            Ok(c) => *self.connection.borrow_mut() = Some(c),
            Err(Error(CKR_DEVICE_REMOVED)) => return Ok(()),
            Err(e) => return Err(e),
        }
        self.request(&INITIALIZE, |r| {
            r.byte_array(Some(HANDSHAKE));
            r.u8(reserved.is_some().into());
            r.byte_array(Some(reserved.unwrap_or_default().to_bytes_with_nul()));
        })
        .map(|_nothing| ())
        .inspect_err(|_e| *self.connection.borrow_mut() = None)
    }

    fn initialize_unmanaged(&self) -> Result {
        Err(Error(CKR_FUNCTION_NOT_SUPPORTED))
    }

    fn finalize(&self) -> Result {
        if self.connection.borrow().is_none() {
            return Ok(());
        }
        let r = self.request(&FINALIZE, |_| {});
        *self.connection.borrow_mut() = None;
        r.map(|_nothing| ())
    }

    fn info(&self) -> Result<CK_INFO> {
        if self.connection.borrow().is_none() {
            return Ok(CK_INFO {
                cryptokiVersion: CK_VERSION { major: 3, minor: 2 },
                manufacturerID: padded("p11-kit"),
                flags: 0,
                libraryDescription: padded("p11-kit (no connection)"),
                libraryVersion: CK_VERSION { major: 1, minor: 1 },
            });
        }
        let mut a = self.request(&GET_INFO, |_| {})?;
        Ok(CK_INFO {
            cryptokiVersion: a.version()?,
            manufacturerID: a.text()?,
            flags: a.ulong()?,
            libraryDescription: a.text()?,
            libraryVersion: a.version()?,
        })
    }

    fn slot_count(&self) -> Result<CK_ULONG> {
        if self.connection.borrow().is_none() {
            return Ok(0);
        }
        self.request(&GET_SLOT_LIST, |r| {
            r.u8(0);
            r.u32(0);
        })?
        .ulong_array(None)
    }

    fn slots(&self, slots: &mut [CK_SLOT_ID]) -> Result<CK_ULONG> {
        self.request(&GET_SLOT_LIST, |r| {
            r.u8(0);
            r.u32(size(slots.len()));
        })?
        .ulong_array(Some(slots))
    }

    fn slot_info(&self, slot: CK_SLOT_ID) -> Result<CK_SLOT_INFO> {
        let mut a = self.slot(&GET_SLOT_INFO, |r| r.ulong(slot))?;
        Ok(CK_SLOT_INFO {
            slotDescription: a.text()?,
            manufacturerID: a.text()?,
            flags: a.ulong()?,
            hardwareVersion: a.version()?,
            firmwareVersion: a.version()?,
        })
    }

    fn token_info(&self, slot: CK_SLOT_ID) -> Result<CK_TOKEN_INFO> {
        let mut a = self.slot(&GET_TOKEN_INFO, |r| r.ulong(slot))?;
        Ok(CK_TOKEN_INFO {
            label: a.text()?,
            manufacturerID: a.text()?,
            model: a.text()?,
            serialNumber: a.text()?,
            flags: a.ulong()?,
            ulMaxSessionCount: a.ulong()?,
            ulSessionCount: a.ulong()?,
            ulMaxRwSessionCount: a.ulong()?,
            ulRwSessionCount: a.ulong()?,
            ulMaxPinLen: a.ulong()?,
            ulMinPinLen: a.ulong()?,
            ulTotalPublicMemory: a.ulong()?,
            ulFreePublicMemory: a.ulong()?,
            ulTotalPrivateMemory: a.ulong()?,
            ulFreePrivateMemory: a.ulong()?,
            hardwareVersion: a.version()?,
            firmwareVersion: a.version()?,
            utcTime: a.text()?,
        })
    }

    fn mechanism_info(&self, slot: CK_SLOT_ID, mechanism: CK_ULONG) -> Result<CK_MECHANISM_INFO> {
        let mut a = self.slot(&GET_MECHANISM_INFO, |r| {
            r.ulong(slot);
            r.ulong(mechanism);
        })?;
        Ok(CK_MECHANISM_INFO {
            ulMinKeySize: a.ulong()?,
            ulMaxKeySize: a.ulong()?,
            flags: a.ulong()?,
        })
    }

    fn open_session(&self, slot: CK_SLOT_ID, flags: CK_ULONG) -> Result<CK_SESSION_HANDLE> {
        self.slot(&OPEN_SESSION, |r| {
            r.ulong(slot);
            r.ulong(flags);
        })?
        .ulong()
    }

    fn close_session(&self, session: CK_SESSION_HANDLE) -> Result {
        self.session(&CLOSE_SESSION, |r| r.ulong(session))
            .map(|_nothing| ())
    }

    fn session_info(&self, session: CK_SESSION_HANDLE) -> Result<CK_SESSION_INFO> {
        let mut a = self.session(&GET_SESSION_INFO, |r| r.ulong(session))?;
        Ok(CK_SESSION_INFO {
            slotID: a.ulong()?,
            state: a.ulong()?,
            flags: a.ulong()?,
            ulDeviceError: a.ulong()?,
        })
    }

    fn login(&self, session: CK_SESSION_HANDLE, user: CK_ULONG, pin: Option<&[u8]>) -> Result {
        self.session(&LOGIN, |r| {
            r.ulong(session);
            r.ulong(user);
            r.byte_array(pin);
        })
        .map(|_nothing| ())
    }

    fn destroy_object(&self, session: CK_SESSION_HANDLE, object: CK_OBJECT_HANDLE) -> Result {
        self.session(&DESTROY_OBJECT, |r| {
            r.ulong(session);
            r.ulong(object);
        })
        .map(|_nothing| ())
    }

    fn attributes(
        &self,
        session: CK_SESSION_HANDLE,
        object: CK_OBJECT_HANDLE,
        wanted: &mut [Wanted<'_>],
    ) -> (Result, Vec<CK_ULONG>) {
        let mut sizes = vec![CK_UNAVAILABLE_INFORMATION; wanted.len()];
        let mut run = || {
            let mut a = self.session(&GET_ATTRIBUTE_VALUE, |r| {
                r.ulong(session);
                r.ulong(object);
                r.u32(size(wanted.len()));
                for (kind, buffer) in wanted.iter() {
                    r.u32(u32::try_from(*kind).unwrap_or(u32::MAX));
                    r.u32(buffer.as_ref().map_or(0, |b| size(b.len())));
                }
            })?;
            if a.u32()? as usize != wanted.len() {
                log_debug!("received an attribute array with wrong number of attributes");
                return Err(PARSE_ERROR);
            }
            for ((expected, buffer), size) in wanted.iter_mut().zip(&mut sizes) {
                let (kind, length, value) = a.attribute()?;
                if kind != *expected {
                    log_debug!("returned attributes in invalid order");
                    return Err(PARSE_ERROR);
                }
                *size = length;
                let Some(buffer) = buffer else { continue };
                if length == CK_UNAVAILABLE_INFORMATION {
                    continue;
                }
                // What does not fit is an error of the module, or found out by who asked.
                let Some(buffer) = usize::try_from(length)
                    .ok()
                    .and_then(|n| buffer.get_mut(..n))
                else {
                    continue;
                };
                if !buffer.is_empty() {
                    if value.len() != buffer.len() {
                        return Err(PARSE_ERROR);
                    }
                    buffer.copy_from_slice(&value);
                }
            }
            Error::check(a.ulong()?)
        };
        (run(), sizes)
    }

    fn find_init(&self, session: CK_SESSION_HANDLE, attributes: &[Attribute]) -> Result {
        self.session(&FIND_OBJECTS_INIT, |r| {
            r.ulong(session);
            r.attributes(attributes);
        })
        .map(|_nothing| ())
    }

    fn find_next(&self, session: CK_SESSION_HANDLE) -> Result<Option<CK_OBJECT_HANDLE>> {
        let mut object = [0];
        let n = self
            .session(&FIND_OBJECTS, |r| {
                r.ulong(session);
                r.u32(1);
            })?
            .ulong_array(Some(&mut object))?;
        Ok((n != 0).then_some(object[0]))
    }

    fn find_final(&self, session: CK_SESSION_HANDLE) -> Result {
        self.session(&FIND_OBJECTS_FINAL, |r| r.ulong(session))
            .map(|_nothing| ())
    }

    fn decrypt_init(
        &self,
        session: CK_SESSION_HANDLE,
        mechanism: &Mechanism<'_>,
        key: CK_OBJECT_HANDLE,
    ) -> Result {
        self.session(&DECRYPT_INIT, |r| {
            r.ulong(session);
            r.mechanism(mechanism);
            r.ulong(key);
        })
        .map(|_nothing| ())
    }

    fn decrypt(
        &self,
        session: CK_SESSION_HANDLE,
        data: &[u8],
        out: &mut [u8],
    ) -> (Result, CK_ULONG) {
        let mut needed = 0;
        let mut run = || {
            let mut a = self.session(&DECRYPT, |r| {
                r.ulong(session);
                r.byte_array(Some(data));
                // No room is something else than the question for the size.
                r.u32(if out.is_empty() {
                    u32::MAX
                } else {
                    size(out.len())
                });
            })?;
            let too_small = match a.byte_array()? {
                Err(n) => n,
                Ok(value) => match out.get_mut(..value.len()) {
                    Some(out) => {
                        out.copy_from_slice(value);
                        needed = value.len() as CK_ULONG;
                        return Ok(());
                    }
                    None => value.len() as CK_ULONG,
                },
            };
            needed = too_small;
            Err(Error(CKR_BUFFER_TOO_SMALL))
        };
        (run(), needed)
    }

    fn derive_key(
        &self,
        session: CK_SESSION_HANDLE,
        mechanism: &Mechanism<'_>,
        key: CK_OBJECT_HANDLE,
        template: &[Attribute],
    ) -> Result<CK_OBJECT_HANDLE> {
        self.session(&DERIVE_KEY, |r| {
            r.ulong(session);
            r.mechanism(mechanism);
            r.ulong(key);
            r.attributes(template);
        })?
        .ulong()
    }

    fn random(&self, session: CK_SESSION_HANDLE, out: &mut [u8]) -> Result {
        let mut a = self.session(&GENERATE_RANDOM, |r| {
            r.ulong(session);
            r.u32(size(out.len()));
        })?;
        match a.byte_array()? {
            Ok(value) if value.len() == out.len() => {
                out.copy_from_slice(value);
                Ok(())
            }
            _ => Err(PARSE_ERROR),
        }
    }
}
