//! `rpc-client.c`, `rpc-transport.c`: a module that runs in another process, `p11-kit remote`, `p11-kit server` or systemd-driver-host, which is at the
//! other end of a socket.

use std::cell::{Cell, RefCell};
use std::ffi::{CStr, OsStr, OsString};
use std::io::ErrorKind;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Command;

use nix::sys::socket::{AddressFamily, SockFlag, SockType, VsockAddr, connect, socket};
use sd_basic::{log_debug, log_warning};
use sd_driver::host;
use sd_driver::{Connection, Ending, Limit};

use crate::capi::*;
use crate::config::is_space;
use crate::message::{
    Function, HANDSHAKE, Kind, PARSE_ERROR, Reader, VERSION, Writer, receive, send, size,
};
use crate::module::{Calls, Mechanism, Wanted};
use crate::uri::{Attribute, percent_decode};
use crate::{Error, Result};

const MAX_ARGUMENTS: usize = 128;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Address {
    /// `|COMMAND ARGUMENT...`
    Command(Vec<OsString>),
    /// `unix:path=/PATH`
    Unix(PathBuf),
    /// `vsock:cid=NUMBER;port=NUMBER`
    Vsock { cid: u32, port: u32 },
    /// Not in a configuration: a module that is loaded by systemd-driver-host
    #[cfg_attr(
        not(driver_host),
        expect(dead_code, reason = "with this option modules are loaded here")
    )]
    Host {
        module: PathBuf,
        server_address: Option<OsString>,
    },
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
        match self {
            Self::Command(arguments) => {
                let (program, rest) = arguments.split_first().ok_or(PARSE_ERROR)?;
                let mut command = Command::new(program);
                command.args(rest);
                // `rpc_exec_connect()`
                Connection::execute(command, Ending::Terminate).map_err(|e| {
                    log_debug!("couldn't execute program for rpc: {arguments:?}: {e}");
                    PARSE_ERROR
                })
            }
            Self::Unix(path) => {
                let s = UnixStream::connect(path).map_err(|e| nobody(&e))?;
                Ok(OwnedFd::from(s).into())
            }
            Self::Vsock { cid, port } => {
                let flags = SockFlag::SOCK_CLOEXEC;
                let s = socket(AddressFamily::Vsock, SockType::Stream, flags, None)
                    .map_err(|_e| Error(CKR_GENERAL_ERROR))?;
                connect(s.as_raw_fd(), &VsockAddr::new(*cid, *port)).map_err(|e| nobody(&e))?;
                Ok(s.into())
            }
            Self::Host {
                module,
                server_address,
            } => {
                let mut arguments = vec![OsStr::new("pkcs11")];
                if let Some(a) = server_address {
                    arguments.extend([OsStr::new("--server-address"), a]);
                }
                arguments.extend([OsStr::new("--"), module.as_os_str()]);
                host::start(&arguments).map_err(|_logged| Error(CKR_GENERAL_ERROR))
            }
        }
    }
}

/// `rpc_transport_authenticate()`: both say which version they know. The byte is also the place for credentials on some systems.
fn authenticate(connection: &Connection, version: u8, limit: Limit) -> Result {
    connection
        .write(&[version], limit)
        .and_then(|()| connection.read(1, limit))
        .map(|_version| ())
        .map_err(|e| {
            log_debug!("couldn't exchange socket credentials: {e}");
            PARSE_ERROR
        })
}

/// Sends a message and waits for the one with the same number.
fn exchange(
    connection: &Connection,
    number: u32,
    name: &[u8],
    request: &Writer,
    limit: Limit,
) -> std::io::Result<Reader> {
    send(connection, number, name, request.data(), limit)?;
    match receive(connection, limit)? {
        Some((n, answer)) if n == number => Ok(answer),
        Some(_) => Err(std::io::Error::other("invalid header")),
        None => Err(ErrorKind::UnexpectedEof.into()),
    }
}

pub struct Remote {
    /// The name of the module goes with every message.
    name: Vec<u8>,
    address: Address,
    /// `None` if there is nobody at the other end. Such a module has no slots.
    connection: RefCell<Option<Connection>>,
    /// Of the next message
    number: Cell<u32>,
}

impl Remote {
    fn with(address: Address, name: &[u8]) -> Self {
        Self {
            name: name.to_vec(),
            address,
            connection: RefCell::new(None),
            number: Cell::new(0x10),
        }
    }

    /// `p11_rpc_transport_new()`. `None` if nobody understands the address.
    pub fn new(remote: &[u8], name: &[u8]) -> Option<Self> {
        let address = Address::parse(remote);
        if address.is_none() {
            log_debug!("remote not supported: {}", String::from_utf8_lossy(remote));
        }
        Some(Self::with(address?, name))
    }

    /// Loads a module that is a file into systemd-driver-host.
    #[cfg(driver_host)]
    pub fn host(module: PathBuf, server_address: Option<&[u8]>, name: &[u8]) -> Result<Self> {
        let address = Address::Host {
            module,
            server_address: server_address.map(|a| OsStr::from_bytes(a).to_owned()),
        };
        let remote = Self::with(address, name);
        *remote.connection.borrow_mut() = Some(remote.connect()?);
        remote.request(Function::Loaded, |_| {})?;
        Ok(remote)
    }

    /// With a server that is there already, and whose module has been started.
    #[cfg(test)]
    pub fn connected(connection: Connection) -> Self {
        let remote = Self::with(Address::Command(Vec::new()), b"test");
        authenticate(&connection, VERSION, Limit::NONE).unwrap();
        *remote.connection.borrow_mut() = Some(connection);
        remote
    }

    pub fn is_host(&self) -> bool {
        matches!(self.address, Address::Host { .. })
    }

    /// Whether both are the same module of the host: the dynamic linker looks at the file as well, not at its name.
    pub fn is_same(&self, other: &Self) -> bool {
        let (Address::Host { module: a, .. }, Address::Host { module: b, .. }) =
            (&self.address, &other.address)
        else {
            return false;
        };
        let file = |p: &PathBuf| std::fs::metadata(p).map(|m| (m.dev(), m.ino())).ok();
        a == b || (file(a).is_some() && file(a) == file(b))
    }

    /// p11-kit waits for as long as it takes. A driver of the host gets a limit, since that is what the process is for.
    fn limit(&self, f: Function) -> Limit {
        if !self.is_host() {
            return Limit::NONE;
        }
        let with_user = matches!(f, Function::Login | Function::Decrypt | Function::DeriveKey);
        Limit::after(host::limit(with_user))
    }

    fn request(&self, f: Function, arguments: impl FnOnce(&mut Writer)) -> Result<Reader> {
        let mut request = Writer::request(f);
        arguments(&mut request);
        let mut connection = self.connection.borrow_mut();
        let connection = connection.as_mut().ok_or(Error(CKR_DEVICE_REMOVED))?;
        let number = self.number.get();
        self.number.set(number.wrapping_add(1).max(1));
        let limit = self.limit(f);
        let answer = exchange(connection, number, &self.name, &request, limit).map_err(|e| {
            if e.kind() == ErrorKind::TimedOut {
                log_warning!(
                    "The driver of module {} does not answer, giving up on it.",
                    String::from_utf8_lossy(&self.name)
                );
            }
            log_debug!("closing socket due to protocol failure: {e}");
            connection.close();
            PARSE_ERROR
        })?;

        match answer.function(Function::answer) {
            Ok(Function::Error) => {
                let e = answer.ulong()?;
                Err(if e == CKR_OK { PARSE_ERROR } else { Error(e) })
            }
            Ok(g) if g == f => Ok(answer),
            _ => {
                log_debug!("invalid rpc response: call mismatch");
                Err(PARSE_ERROR)
            }
        }
    }

    /// The same for a function that needs a slot or a session, which nobody can have without a connection.
    fn call(
        &self,
        f: Function,
        without: CK_RV,
        arguments: impl FnOnce(&mut Writer),
    ) -> Result<Reader> {
        let connected = self.connection.borrow().is_some();
        self.request(f, arguments)
            .map_err(|e| if connected { e } else { Error(without) })
    }

    fn slot(&self, f: Function, arguments: impl FnOnce(&mut Writer)) -> Result<Reader> {
        self.call(f, CKR_SLOT_ID_INVALID, arguments)
    }

    fn session(&self, f: Function, arguments: impl FnOnce(&mut Writer)) -> Result<Reader> {
        self.call(f, CKR_SESSION_HANDLE_INVALID, arguments)
    }

    /// An old server only knows version 0 and hangs up otherwise.
    fn connect(&self) -> Result<Connection> {
        let c = self.address.connect()?;
        let limit = self.limit(Function::Initialize);
        match authenticate(&c, VERSION, limit) {
            Ok(()) => return Ok(c),
            Err(e) if self.is_host() => return Err(e),
            Err(_) => drop(c),
        }
        let c = self.address.connect()?;
        authenticate(&c, 0, limit).map(|()| c)
    }
}

fn padded<const N: usize>(s: &str) -> [u8; N] {
    let mut text = [b' '; N];
    text.iter_mut().zip(s.bytes()).for_each(|(t, b)| *t = b);
    text
}

impl Calls for Remote {
    fn initialize(&self, reserved: Option<&CStr>) -> Result {
        if !self.is_host() {
            let connected = self.connect();
            match connected {
                Ok(c) => *self.connection.borrow_mut() = Some(c),
                Err(Error(CKR_DEVICE_REMOVED)) => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        self.request(Function::Initialize, |r| {
            r.byte_array(Some(HANDSHAKE));
            r.u8(reserved.is_some().into());
            r.byte_array(Some(reserved.unwrap_or_default().to_bytes_with_nul()));
        })
        .map(|_nothing| ())
        .inspect_err(|_e| {
            // One in the host may say that it has been initialized already, and works, see Module::start().
            if !self.is_host() {
                *self.connection.borrow_mut() = None;
            }
        })
    }

    fn initialize_unmanaged(&self) -> Result {
        if self.is_host() {
            self.request(Function::InitializeUnmanaged, |_| {})
                .map(|_nothing| ())
        } else {
            Err(Error(CKR_FUNCTION_NOT_SUPPORTED))
        }
    }

    fn finalize(&self) -> Result {
        if self.connection.borrow().is_none() {
            return Ok(());
        }
        let r = self.request(Function::Finalize, |_| {});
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
        let a = self.request(Function::GetInfo, |_| {})?;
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
        self.request(Function::GetSlotList, |r| {
            r.u8(0);
            r.u32(0);
        })?
        .ulong_array(None)
    }

    fn slots(&self, slots: &mut [CK_SLOT_ID]) -> Result<CK_ULONG> {
        self.request(Function::GetSlotList, |r| {
            r.u8(0);
            r.u32(size(slots.len()));
        })?
        .ulong_array(Some(slots))
    }

    fn slot_info(&self, slot: CK_SLOT_ID) -> Result<CK_SLOT_INFO> {
        let a = self.slot(Function::GetSlotInfo, |r| r.ulong(slot))?;
        Ok(CK_SLOT_INFO {
            slotDescription: a.text()?,
            manufacturerID: a.text()?,
            flags: a.ulong()?,
            hardwareVersion: a.version()?,
            firmwareVersion: a.version()?,
        })
    }

    fn token_info(&self, slot: CK_SLOT_ID) -> Result<CK_TOKEN_INFO> {
        let a = self.slot(Function::GetTokenInfo, |r| r.ulong(slot))?;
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
        let a = self.slot(Function::GetMechanismInfo, |r| {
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
        self.slot(Function::OpenSession, |r| {
            r.ulong(slot);
            r.ulong(flags);
        })?
        .ulong()
    }

    fn close_session(&self, session: CK_SESSION_HANDLE) -> Result {
        self.session(Function::CloseSession, |r| r.ulong(session))
            .map(|_nothing| ())
    }

    fn session_info(&self, session: CK_SESSION_HANDLE) -> Result<CK_SESSION_INFO> {
        let a = self.session(Function::GetSessionInfo, |r| r.ulong(session))?;
        Ok(CK_SESSION_INFO {
            slotID: a.ulong()?,
            state: a.ulong()?,
            flags: a.ulong()?,
            ulDeviceError: a.ulong()?,
        })
    }

    fn login(&self, session: CK_SESSION_HANDLE, user: CK_ULONG, pin: Option<&[u8]>) -> Result {
        self.session(Function::Login, |r| {
            r.ulong(session);
            r.ulong(user);
            r.byte_array(pin);
        })
        .map(|_nothing| ())
    }

    fn destroy_object(&self, session: CK_SESSION_HANDLE, object: CK_OBJECT_HANDLE) -> Result {
        self.session(Function::DestroyObject, |r| {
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
            let a = self.session(Function::GetAttributeValue, |r| {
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
                    // Numbers always have eight bytes here. p11-kit fails if the module says that there are less, but it may be about a key
                    // that nobody wants.
                    let value = value
                        .get(..buffer.len())
                        .filter(|_| self.is_host() && Kind::of(kind) == Kind::Ulong)
                        .unwrap_or(&value);
                    if value.len() != buffer.len() {
                        return Err(PARSE_ERROR);
                    }
                    buffer.copy_from_slice(value);
                }
            }
            Error::check(a.ulong()?)
        };
        (run(), sizes)
    }

    fn find_init(&self, session: CK_SESSION_HANDLE, attributes: &[Attribute]) -> Result {
        self.session(Function::FindObjectsInit, |r| {
            r.ulong(session);
            r.attributes(attributes);
        })
        .map(|_nothing| ())
    }

    fn find_next(&self, session: CK_SESSION_HANDLE) -> Result<Option<CK_OBJECT_HANDLE>> {
        let mut object = [0];
        let n = self
            .session(Function::FindObjects, |r| {
                r.ulong(session);
                r.u32(1);
            })?
            .ulong_array(Some(&mut object))?;
        Ok((n != 0).then_some(object[0]))
    }

    fn find_final(&self, session: CK_SESSION_HANDLE) -> Result {
        self.session(Function::FindObjectsFinal, |r| r.ulong(session))
            .map(|_nothing| ())
    }

    fn decrypt_init(
        &self,
        session: CK_SESSION_HANDLE,
        mechanism: &Mechanism<'_>,
        key: CK_OBJECT_HANDLE,
    ) -> Result {
        self.session(Function::DecryptInit, |r| {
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
            let a = self.session(Function::Decrypt, |r| {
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
        self.session(Function::DeriveKey, |r| {
            r.ulong(session);
            r.mechanism(mechanism);
            r.ulong(key);
            r.attributes(template);
        })?
        .ulong()
    }

    fn random(&self, session: CK_SESSION_HANDLE, out: &mut [u8]) -> Result {
        let a = self.session(Function::GenerateRandom, |r| {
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
