//! `rpc-message.c`: the protocol of p11-kit for a module in another process, as far as systemd needs it.
//!
//! A message has the number of the function, a text that says which arguments there are, and the arguments. All numbers are in big endian. The
//! other side is not trusted, whichever it is.

use std::cell::Cell;
use std::io::ErrorKind;

use sd_basic::log_debug;
use sd_basic::memory_util::Erased;
use sd_driver::{Connection, Limit};

use crate::capi::*;
use crate::module::{MAX_VALUE, Mechanism};
use crate::uri::Attribute;
use crate::{Error, Result};

/// The first message, which tells the other side that this is the same protocol.
pub(crate) const HANDSHAKE: &[u8] = b"PRIVATE-GNOME-KEYRING-PKCS11-PROTOCOL-V-1";
/// Version 2 only changes functions that are not here, and one that is used as in version 1.
pub(crate) const VERSION: u8 = 1;
/// More than any answer needs. C takes up to 4 GiB.
const MAX_MESSAGE: usize = 2 * MAX_VALUE;
const MAX_ATTRIBUTES: usize = 1024;

pub(crate) const PARSE_ERROR: Error = Error(CKR_DEVICE_ERROR);

/// Each with its number, its arguments, and what comes back.
macro_rules! functions {
    ($($(#[$doc:meta])* $name:ident = $number:literal, $request:literal, $answer:literal;)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        #[repr(u32)]
        pub(crate) enum Function { $($(#[$doc])* $name = $number),* }

        impl Function {
            #[cfg(test)]
            pub(crate) const ALL: &[Self] = &[$(Self::$name),*];

            fn from_number(n: u32) -> Option<Self> {
                match n {
                    $($number => Some(Self::$name),)*
                    _ => None,
                }
            }

            pub(crate) fn request(self) -> &'static str {
                match self { $(Self::$name => $request),* }
            }

            pub(crate) fn answer(self) -> &'static str {
                match self { $(Self::$name => $answer),* }
            }
        }
    };
}

functions! {
    Error = 0, "", "u";
    Initialize = 1, "ayyay", "";
    Finalize = 2, "", "";
    GetInfo = 3, "", "vsusv";
    GetSlotList = 4, "yfu", "au";
    GetSlotInfo = 5, "u", "ssuvv";
    GetTokenInfo = 6, "u", "ssssuuuuuuuuuuuvvs";
    GetMechanismInfo = 8, "uu", "uuu";
    OpenSession = 10, "uu", "u";
    CloseSession = 11, "u", "";
    GetSessionInfo = 13, "u", "uuuu";
    Login = 18, "uuay", "";
    DestroyObject = 22, "uu", "";
    GetAttributeValue = 24, "uufA", "aAu";
    FindObjectsInit = 26, "uaA", "";
    FindObjects = 27, "ufu", "au";
    FindObjectsFinal = 28, "u", "";
    DecryptInit = 33, "uMu", "";
    Decrypt = 34, "uayfy", "ay";
    DeriveKey = 62, "uMuaA", "u";
    GenerateRandom = 64, "ufy", "ay";
    /// Of our own, for systemd-driver-host: whether the module could be loaded, which the program wants to know before it starts any.
    Loaded = 1000, "", "";
    /// The same: `C_Initialize()` without arguments, for the modules that do not like them.
    InitializeUnmanaged = 1001, "", "";
}

/// The last function that p11-kit 0.26 knows
const LAST_FUNCTION: u32 = 89;

pub(crate) fn size(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

#[derive(Default)]
pub(crate) struct Writer {
    data: Erased,
    len: usize,
}

impl Writer {
    pub(crate) fn request(f: Function) -> Self {
        Self::new(f, f.request())
    }

    pub(crate) fn answer(f: Function) -> Self {
        Self::new(f, f.answer())
    }

    fn new(f: Function, arguments: &str) -> Self {
        let mut w = Self::default();
        w.u32(f as u32);
        w.bytes(Some(arguments.as_bytes()));
        w
    }

    pub(crate) fn data(&self) -> &[u8] {
        &self.data[..self.len]
    }

    /// Where the data has to move, the old place is erased.
    fn add(&mut self, data: &[u8]) {
        let end = self.len + data.len();
        if end > self.data.len() {
            let mut new = vec![0; end.max(2 * self.data.len()).max(256)];
            new[..self.len].copy_from_slice(self.data());
            self.data = Erased::from(new);
        }
        self.data[self.len..end].copy_from_slice(data);
        self.len = end;
    }

    pub(crate) fn u8(&mut self, v: u8) {
        self.add(&[v]);
    }

    pub(crate) fn u32(&mut self, v: u32) {
        self.add(&v.to_be_bytes());
    }

    #[allow(clippy::useless_conversion, reason = "only on 64 bit")]
    pub(crate) fn ulong(&mut self, v: CK_ULONG) {
        self.add(&u64::from(v).to_be_bytes());
    }

    pub(crate) fn version(&mut self, v: CK_VERSION) {
        self.add(&[v.major, v.minor]);
    }

    pub(crate) fn bytes(&mut self, v: Option<&[u8]>) {
        match v {
            Some(v) => {
                self.u32(size(v.len()));
                self.add(v);
            }
            None => self.u32(u32::MAX),
        }
    }

    /// `ay`, where the first byte says that there is data and not only its size.
    pub(crate) fn byte_array(&mut self, v: Option<&[u8]>) {
        self.u8(1);
        self.bytes(v);
    }

    /// `ay` for data that does not fit into the buffer of the other side
    pub(crate) fn byte_array_size(&mut self, n: CK_ULONG) {
        self.u8(0);
        self.u32(u32::try_from(n).unwrap_or(u32::MAX));
    }

    /// `au`
    pub(crate) fn ulong_array(&mut self, v: &[CK_ULONG]) {
        self.u8(1);
        self.u32(size(v.len()));
        v.iter().for_each(|v| self.ulong(*v));
    }

    /// `au` for as many as there are, without telling which
    pub(crate) fn ulong_array_size(&mut self, n: CK_ULONG) {
        self.u8(0);
        self.u32(u32::try_from(n).unwrap_or(u32::MAX));
    }

    /// `aA`
    pub(crate) fn attributes(&mut self, attributes: &[Attribute]) {
        self.u32(size(attributes.len()));
        for a in attributes {
            self.attribute(a.kind, a.value.len() as CK_ULONG, Some(&a.value));
        }
    }

    /// One of `aA`. Without a value there is only its size. [`Kind::has_room`] for that size, if it is not that of an attribute that is not there.
    pub(crate) fn attribute(&mut self, kind: CK_ULONG, n: CK_ULONG, value: Option<&[u8]>) {
        self.u32(u32::try_from(kind).unwrap_or(u32::MAX));
        if n == CK_UNAVAILABLE_INFORMATION {
            self.u8(0);
            return;
        }
        self.u8(1);
        self.u32(u32::try_from(n).unwrap_or(u32::MAX));
        match Kind::of(kind) {
            Kind::Byte => self.u8(value.and_then(<[u8]>::first).copied().unwrap_or_default()),
            Kind::Ulong => {
                let mut native = [0; size_of::<CK_ULONG>()];
                let value = value.unwrap_or_default();
                native.iter_mut().zip(value).for_each(|(n, v)| *n = *v);
                self.ulong(CK_ULONG::from_ne_bytes(native));
            }
            Kind::Bytes => self.bytes(value),
        }
    }

    /// `M`
    pub(crate) fn mechanism(&mut self, m: &Mechanism<'_>) {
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
pub(crate) enum Kind {
    Byte,
    Ulong,
    Bytes,
}

impl Kind {
    pub(crate) fn of(kind: CK_ULONG) -> Self {
        match kind {
            CKA_TOKEN | CKA_SENSITIVE | CKA_DECRYPT | CKA_DERIVE | CKA_EXTRACTABLE => Self::Byte,
            CKA_CLASS | CKA_CERTIFICATE_TYPE | CKA_KEY_TYPE => Self::Ulong,
            _ => Self::Bytes,
        }
    }

    /// Whether a value of this size can be sent
    pub(crate) fn has_room(self, n: CK_ULONG) -> bool {
        match self {
            Self::Byte => n <= 1,
            Self::Ulong => n <= size_of::<CK_ULONG>() as CK_ULONG,
            Self::Bytes => n < u32::MAX.into(),
        }
    }
}

/// A message that has arrived. Every function fails at its end.
pub(crate) struct Reader {
    data: Erased,
    at: Cell<usize>,
}

impl Reader {
    pub(crate) fn new(data: impl Into<Erased>) -> Self {
        Self {
            data: data.into(),
            at: Cell::new(0),
        }
    }

    /// The function, if its arguments are those that it has here. An error is one that makes the message useless.
    pub(crate) fn function(&self, arguments: fn(Function) -> &'static str) -> Result<Function> {
        let n = self.u32()?;
        let text = self.bytes()?;
        match Function::from_number(n) {
            Some(f) if arguments(f).as_bytes() == text => Ok(f),
            None if n <= LAST_FUNCTION => Err(Error(CKR_FUNCTION_NOT_SUPPORTED)),
            _ => Err(PARSE_ERROR),
        }
    }

    pub(crate) fn end(&self) -> Result {
        if self.at.get() == self.data.len() {
            Ok(())
        } else {
            Err(PARSE_ERROR)
        }
    }

    fn take(&self, n: usize) -> Result<&[u8]> {
        let end = self.at.get().checked_add(n).ok_or(PARSE_ERROR)?;
        let data = self.data.get(self.at.get()..end).ok_or(PARSE_ERROR)?;
        self.at.set(end);
        Ok(data)
    }

    fn array<const N: usize>(&self) -> Result<[u8; N]> {
        self.take(N)?.try_into().map_err(|_size| PARSE_ERROR)
    }

    pub(crate) fn u8(&self) -> Result<u8> {
        self.array::<1>().map(|[b]| b)
    }

    pub(crate) fn u32(&self) -> Result<u32> {
        self.array().map(u32::from_be_bytes)
    }

    pub(crate) fn ulong(&self) -> Result<CK_ULONG> {
        let n = self.array().map(u64::from_be_bytes)?;
        CK_ULONG::try_from(n).map_err(|_e| PARSE_ERROR)
    }

    /// `None` stands for NULL.
    fn optional_bytes(&self) -> Result<Option<&[u8]>> {
        match self.u32()? {
            u32::MAX => Ok(None),
            n => self.take(n as usize).map(Some),
        }
    }

    /// Nothing for data that is not there
    pub(crate) fn bytes(&self) -> Result<&[u8]> {
        self.optional_bytes().map(Option::unwrap_or_default)
    }

    pub(crate) fn version(&self) -> Result<CK_VERSION> {
        let [major, minor] = self.array()?;
        Ok(CK_VERSION { major, minor })
    }

    /// A text that is padded to this size
    pub(crate) fn text<const N: usize>(&self) -> Result<[u8; N]> {
        self.bytes()?.try_into().map_err(|_size| {
            log_debug!("invalid length space padded string received");
            PARSE_ERROR
        })
    }

    /// `ay` as an answer. The error comes with the size that is needed.
    pub(crate) fn byte_array(&self) -> Result<std::result::Result<&[u8], CK_ULONG>> {
        if self.u8()? == 0 {
            return Ok(Err(self.u32()?.into()));
        }
        self.bytes().map(Ok)
    }

    /// `ay` as an argument
    pub(crate) fn input(&self) -> Result<Option<&[u8]>> {
        if self.u8()? == 0 {
            return self.u32().map(|_size| None);
        }
        self.optional_bytes()
    }

    /// `fy`: the room for an answer, `None` if only its size is asked for.
    pub(crate) fn room(&self) -> Result<Option<Erased>> {
        let n = match self.u32()? {
            0 => return Ok(None),
            u32::MAX => 0,
            n => n as usize,
        };
        if n > MAX_VALUE {
            return Err(Error(CKR_HOST_MEMORY));
        }
        Ok(Some(Erased::from(vec![0; n])))
    }

    /// `fA`
    pub(crate) fn wanted(&self) -> Result<Vec<(CK_ULONG, Option<Erased>)>> {
        let n = self.u32()? as usize;
        if n > MAX_ATTRIBUTES {
            return Err(Error(CKR_HOST_MEMORY));
        }
        let mut left = MAX_VALUE;
        (0..n)
            .map(|_| {
                let (kind, room) = (self.u32()?.into(), self.u32()? as usize);
                left = left.checked_sub(room).ok_or(Error(CKR_HOST_MEMORY))?;
                Ok((kind, (room != 0).then(|| Erased::from(vec![0; room]))))
            })
            .collect()
    }

    /// `au`. Returns how many there are.
    pub(crate) fn ulong_array(&self, out: Option<&mut [CK_ULONG]>) -> Result<CK_ULONG> {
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
    pub(crate) fn attribute(&self) -> Result<(CK_ULONG, CK_ULONG, Erased)> {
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

    /// `aA` as an argument, where each has its value.
    pub(crate) fn attributes(&self) -> Result<Vec<Attribute>> {
        let n = self.u32()? as usize;
        if n > MAX_ATTRIBUTES {
            return Err(Error(CKR_HOST_MEMORY));
        }
        (0..n)
            .map(|_| {
                let (kind, n, value) = self.attribute()?;
                if n != value.len() as CK_ULONG {
                    return Err(PARSE_ERROR);
                }
                Ok(Attribute::new(kind, &value))
            })
            .collect()
    }

    /// `M`, with the parameters that [`Mechanism`] has a place for
    pub(crate) fn mechanism(&self) -> Result<Mechanism<'_>> {
        let invalid = |ok: bool| ok.then_some(()).ok_or(Error(CKR_MECHANISM_PARAM_INVALID));
        match self.u32()?.into() {
            CKM_RSA_PKCS => Ok(Mechanism::RsaPkcs),
            CKM_RSA_PKCS_OAEP => {
                invalid(self.u8()? != 0)?;
                let (hash, mgf, source) = (self.ulong()?, self.ulong()?, self.ulong()?);
                invalid(self.bytes()?.is_empty() && source == CKZ_DATA_SPECIFIED)?;
                Ok(Mechanism::RsaPkcsOaep { hash, mgf })
            }
            CKM_ECDH1_DERIVE => {
                invalid(self.u8()? != 0)?;
                let (kdf, shared, public_data) = (self.ulong()?, self.bytes()?, self.bytes()?);
                invalid(kdf == CKD_NULL && shared.is_empty())?;
                Ok(Mechanism::Ecdh1Derive { public_data })
            }
            _ => Err(Error(CKR_MECHANISM_INVALID)),
        }
    }
}

/// `rpc_transport_write()`. `options` is the name of the module, and nothing in an answer.
pub(crate) fn send(
    connection: &Connection,
    number: u32,
    options: &[u8],
    data: &[u8],
    limit: Limit,
) -> std::io::Result<()> {
    if data.len() > MAX_MESSAGE {
        return Err(ErrorKind::InvalidInput.into());
    }
    let mut header = [0; 12];
    let fields = [number, size(options.len()), size(data.len())];
    for (h, n) in header.as_chunks_mut().0.iter_mut().zip(fields) {
        *h = n.to_be_bytes();
    }
    [&header, options, data]
        .iter()
        .try_for_each(|part| connection.write(part, limit))
}

/// `rpc_transport_read()`: the number of the message, and what is in it. `None` if the other side has hung up.
pub(crate) fn receive(
    connection: &Connection,
    limit: Limit,
) -> std::io::Result<Option<(u32, Reader)>> {
    let Some(header) = connection.read_or_end(12, limit)? else {
        return Ok(None);
    };
    let field = |i: usize| {
        header
            .get(i * 4..)
            .and_then(<[u8]>::first_chunk)
            .map_or(u32::MAX, |b| u32::from_be_bytes(*b))
    };
    let (options, data) = (field(1) as usize, field(2) as usize);
    if options > MAX_MESSAGE || data > MAX_MESSAGE {
        return Err(std::io::Error::other("invalid header"));
    }
    connection.read(options, limit)?;
    let data = connection.read(data, limit)?;
    Ok(Some((field(0), Reader::new(data))))
}
