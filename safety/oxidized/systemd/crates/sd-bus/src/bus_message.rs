//! Message construction, validation and (de)serialization (bus-message.c).

use crate::bus_internal::*;
use crate::bus_protocol::*;
use crate::bus_signature::*;
use crate::bus_type::*;
use crate::codec::{Decode, DecodeArgs, Encode, EncodeArgs};
use crate::error::{BusResult, Error};
use crate::sd_bus::{Bus, WeakBus};
use sd_basic::log::{LOG_DEBUG, log_get_max_level};
use sd_basic::time::Usec;
use sd_basic::{Errno, Result, log_debug};
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::rc::Rc;

pub(crate) const HEADER_SIZE: usize = 16;

/// The payload of an unsealed or received message, shared by all clones of it.
#[derive(Clone)]
struct Data {
    endian: u8,
    type_: u8,
    flags: u8,
    version: u8,
    serial: u32,
    /// The header fields without padding at the end.
    fields: Vec<u8>,
    body: Vec<u8>,
    fds: Vec<Rc<OwnedFd>>,

    path: Option<String>,
    interface: Option<String>,
    member: Option<String>,
    destination: Option<String>,
    sender: Option<String>,
    error: Option<Error>,
    reply_cookie: u64,
    signature: String,

    label: Option<String>,
    monotonic: Usec,
    realtime: Usec,
    seqnum: u64,
    timeout: Usec,
    read_counter: u64,

    sealed: bool,
    poisoned: bool,
    dont_send: bool,
    allow_fds: bool,
    /// Made up here on behalf of the sender, which has no unique name.
    own_sender: bool,
    /// The vtable may only learn after reception that a call is sensitive.
    sensitive: Cell<bool>,
    /// The reply to this message must carry this signature, it comes from the vtable.
    enforced_reply_signature: RefCell<Option<Rc<str>>>,

    bus: WeakBus,

    root_index: usize,
    containers: Vec<WriteContainer>,
}

impl Drop for Data {
    fn drop(&mut self) {
        if self.sensitive.get() {
            explicit_bzero(&mut self.body);
        }
    }
}

fn explicit_bzero(b: &mut [u8]) {
    // SAFETY: the slice is valid for writes over its length.
    unsafe { libc::explicit_bzero(b.as_mut_ptr().cast(), b.len()) }
}

#[derive(Clone)]
struct WriteContainer {
    enclosing: u8,
    signature: String,
    index: usize,
    /// Where the size of an array is stored, and where its first element begins.
    array: Option<(usize, usize)>,
}

#[derive(Clone)]
struct ReadContainer {
    enclosing: u8,
    signature: String,
    index: usize,
    /// The position in the enclosing container, to undo entering this one.
    parent_index: usize,
    before: usize,
    begin: usize,
    array_size: usize,
}

#[derive(Clone, Default)]
struct Cursor {
    rindex: usize,
    root_index: usize,
    containers: Vec<ReadContainer>,
}

/// What a connection contributes to the messages created for it.
pub(crate) struct MessageContext {
    pub bus: WeakBus,
    pub allow_fds: bool,
    pub allow_interactive_authorization: bool,
}

/// A bus message. Clones are cheap and share the content, but each has a read position of its own.
#[derive(Clone)]
pub struct Message {
    data: Rc<Data>,
    cursor: RefCell<Cursor>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageType {
    Invalid,
    MethodCall,
    MethodReturn,
    MethodError,
    Signal,
    Unknown(u8),
}

impl MessageType {
    pub fn from_u8(u: u8) -> Self {
        match u {
            0 => Self::Invalid,
            1 => Self::MethodCall,
            2 => Self::MethodReturn,
            3 => Self::MethodError,
            4 => Self::Signal,
            u => Self::Unknown(u),
        }
    }

    pub fn as_u8(self) -> u8 {
        match self {
            Self::Invalid => 0,
            Self::MethodCall => 1,
            Self::MethodReturn => 2,
            Self::MethodError => 3,
            Self::Signal => 4,
            Self::Unknown(u) => u,
        }
    }

    /// `bus_message_type_to_string()`
    pub fn as_str(self) -> Option<&'static str> {
        match self {
            Self::MethodCall => Some("method_call"),
            Self::MethodReturn => Some("method_return"),
            Self::MethodError => Some("error"),
            Self::Signal => Some("signal"),
            _ => None,
        }
    }

    /// `bus_message_type_from_string()`
    pub fn from_string(s: &str) -> Option<Self> {
        [
            Self::Signal,
            Self::MethodCall,
            Self::MethodError,
            Self::MethodReturn,
        ]
        .into_iter()
        .find(|t| t.as_str() == Some(s))
    }
}

/// One value of a basic type.
#[derive(Clone, Copy, Debug)]
pub enum Basic<'a> {
    Byte(u8),
    Boolean(bool),
    Int16(i16),
    Uint16(u16),
    Int32(i32),
    Uint32(u32),
    Int64(i64),
    Uint64(u64),
    Double(f64),
    String(&'a str),
    ObjectPath(&'a str),
    Signature(&'a str),
    UnixFd(BorrowedFd<'a>),
}

impl<'a> Basic<'a> {
    pub fn type_(&self) -> u8 {
        match self {
            Self::Byte(_) => SD_BUS_TYPE_BYTE,
            Self::Boolean(_) => SD_BUS_TYPE_BOOLEAN,
            Self::Int16(_) => SD_BUS_TYPE_INT16,
            Self::Uint16(_) => SD_BUS_TYPE_UINT16,
            Self::Int32(_) => SD_BUS_TYPE_INT32,
            Self::Uint32(_) => SD_BUS_TYPE_UINT32,
            Self::Int64(_) => SD_BUS_TYPE_INT64,
            Self::Uint64(_) => SD_BUS_TYPE_UINT64,
            Self::Double(_) => SD_BUS_TYPE_DOUBLE,
            Self::String(_) => SD_BUS_TYPE_STRING,
            Self::ObjectPath(_) => SD_BUS_TYPE_OBJECT_PATH,
            Self::Signature(_) => SD_BUS_TYPE_SIGNATURE,
            Self::UnixFd(_) => SD_BUS_TYPE_UNIX_FD,
        }
    }

    /// The text of a string, path or signature.
    pub fn as_str(&self) -> Option<&'a str> {
        match self {
            Self::String(s) | Self::ObjectPath(s) | Self::Signature(s) => Some(s),
            _ => None,
        }
    }
}

fn align_to(n: usize, align: usize) -> usize {
    n.next_multiple_of(align)
}

/// Stricter than `str`: noncharacters are refused too.
fn utf8_is_valid(b: &[u8]) -> Option<&str> {
    std::str::from_utf8(b)
        .ok()
        .filter(|s| !b.contains(&0) && sd_basic::utf8::utf8_is_valid(s))
}

/// Whether `signature` continues with exactly `contents` at `index`.
fn matches_at(signature: &str, index: usize, contents: &str) -> bool {
    signature
        .get(index..)
        .is_some_and(|s| s.starts_with(contents))
}

fn char_at(signature: &str, index: usize) -> u8 {
    signature.as_bytes().get(index).copied().unwrap_or(0)
}

/// Received bytes, either the header fields or the body, and how numbers in them are stored.
#[derive(Clone, Copy)]
struct Wire<'a> {
    endian: u8,
    b: &'a [u8],
}

impl<'a> Wire<'a> {
    fn u16_at(&self, i: usize) -> u16 {
        let b = [self.b[i], self.b[i + 1]];
        if self.endian == BUS_BIG_ENDIAN {
            u16::from_be_bytes(b)
        } else {
            u16::from_le_bytes(b)
        }
    }

    fn u32_at(&self, i: usize) -> u32 {
        let b = [self.b[i], self.b[i + 1], self.b[i + 2], self.b[i + 3]];
        if self.endian == BUS_BIG_ENDIAN {
            u32::from_be_bytes(b)
        } else {
            u32::from_le_bytes(b)
        }
    }

    fn u64_at(&self, i: usize) -> u64 {
        let (hi, lo) = if self.endian == BUS_BIG_ENDIAN {
            (i, i + 4)
        } else {
            (i + 4, i)
        };
        u64::from(self.u32_at(hi)) << 32 | u64::from(self.u32_at(lo))
    }

    /// Checks padding and bounds, moves `rindex` behind the item and returns where it starts.
    fn peek(&self, rindex: &mut usize, align: usize, nbytes: usize) -> Result<usize> {
        let start = align_to(*rindex, align);
        let end = start.checked_add(nbytes).ok_or(Errno::EBADMSG)?;
        if end > self.b.len() || self.b[*rindex..start].iter().any(|x| *x != 0) {
            return Err(Errno::EBADMSG);
        }
        *rindex = end;
        Ok(start)
    }

    /// The text that follows a length of `l`, without its terminator.
    fn peek_text(&self, rindex: &mut usize, l: usize) -> Result<&'a [u8]> {
        let start = self.peek(rindex, 1, l + 1)?;
        let s = &self.b[start..start + l];
        if self.b[start + l] != 0 || s.contains(&0) {
            return Err(Errno::EBADMSG);
        }
        Ok(s)
    }

    fn peek_uint32(&self, rindex: &mut usize) -> Result<u32> {
        self.peek(rindex, 4, 4).map(|at| self.u32_at(at))
    }

    fn peek_string(&self, rindex: &mut usize, validate: fn(&str) -> bool) -> Result<&'a str> {
        let l = self.peek_uint32(rindex)?;
        if l == u32::MAX {
            return Err(Errno::EBADMSG);
        }
        utf8_is_valid(self.peek_text(rindex, l as usize)?)
            .filter(|s| validate(s))
            .ok_or(Errno::EBADMSG)
    }

    fn peek_signature(&self, rindex: &mut usize) -> Result<&'a str> {
        let at = self.peek(rindex, 1, 1)?;
        let l = self.b[at];
        if l == u8::MAX {
            return Err(Errno::EBADMSG);
        }
        utf8_is_valid(self.peek_text(rindex, l as usize)?)
            .filter(|s| signature_is_valid(s, true))
            .ok_or(Errno::EBADMSG)
    }

    /// Skips a header field nobody knows. Upstream accepts no structures here and only looks at the
    /// first element of an array.
    fn skip_fields(
        &self,
        ri: &mut usize,
        array_size: Option<usize>,
        mut signature: &str,
        depth: usize,
    ) -> Result {
        if depth >= BUS_CONTAINER_DEPTH {
            return Err(Errno::EBADMSG);
        }

        let original_index = *ri;
        while !signature.is_empty() && array_size.is_none_or(|n| n > *ri - original_index) {
            let mut l = 1;
            match char_at(signature, 0) {
                SD_BUS_TYPE_STRING => {
                    self.peek_string(ri, |_| true)?;
                }
                SD_BUS_TYPE_OBJECT_PATH => {
                    self.peek_string(ri, object_path_is_valid)?;
                }
                SD_BUS_TYPE_SIGNATURE => {
                    self.peek_signature(ri)?;
                }
                SD_BUS_TYPE_ARRAY => {
                    l += signature_element_length(&signature[1..])?;
                    let element = &signature[1..l];
                    let alignment =
                        bus_type_get_alignment(char_at(element, 0)).ok_or(Errno::EINVAL)?;
                    let nas = self.peek_uint32(ri)? as usize;
                    if nas > BUS_ARRAY_MAX_SIZE {
                        return Err(Errno::EBADMSG);
                    }
                    self.peek(ri, alignment, 0)?;
                    self.skip_fields(ri, Some(nas), element, depth + 1)?;
                }
                SD_BUS_TYPE_VARIANT => {
                    let s = self.peek_signature(ri)?;
                    self.skip_fields(ri, None, s, depth + 1)?;
                }
                t => {
                    let k = bus_type_get_size(t).ok_or(Errno::EBADMSG)?;
                    self.peek(ri, k, k)?;
                }
            }
            signature = &signature[l..];
        }
        Ok(())
    }
}

impl Data {
    fn new(type_: MessageType) -> Self {
        Self {
            endian: BUS_NATIVE_ENDIAN,
            type_: type_.as_u8(),
            flags: 0,
            version: 1,
            serial: 0,
            fields: Vec::new(),
            body: Vec::new(),
            fds: Vec::new(),
            path: None,
            interface: None,
            member: None,
            destination: None,
            sender: None,
            error: None,
            reply_cookie: 0,
            signature: String::new(),
            label: None,
            monotonic: 0,
            realtime: 0,
            seqnum: 0,
            timeout: 0,
            read_counter: 0,
            sealed: false,
            poisoned: false,
            dont_send: false,
            allow_fds: true,
            own_sender: false,
            sensitive: Cell::new(false),
            enforced_reply_signature: RefCell::default(),
            bus: WeakBus::default(),
            root_index: 0,
            containers: Vec::new(),
        }
    }

    // Writing

    fn field_header(&mut self, id: u8, type_: u8) {
        self.fields.resize(align_to(self.fields.len(), 8), 0);
        self.fields.extend_from_slice(&[id, 1, type_, 0]);
    }

    fn append_field_string(&mut self, id: u8, type_: u8, s: &str) -> Result {
        let Ok(l) = u32::try_from(s.len()) else {
            return Err(Errno::EINVAL);
        };
        self.field_header(id, type_);
        self.fields.extend_from_slice(&l.to_ne_bytes());
        self.fields.extend_from_slice(s.as_bytes());
        self.fields.push(0);
        Ok(())
    }

    fn append_field_signature(&mut self, id: u8, s: &str) -> Result {
        if s.len() > SD_BUS_MAXIMUM_SIGNATURE_LENGTH {
            return Err(Errno::EINVAL);
        }
        self.field_header(id, SD_BUS_TYPE_SIGNATURE);
        self.fields.push(s.len() as u8);
        self.fields.extend_from_slice(s.as_bytes());
        self.fields.push(0);
        Ok(())
    }

    fn append_field_uint32(&mut self, id: u8, x: u32) {
        self.field_header(id, SD_BUS_TYPE_UINT32);
        self.fields.extend_from_slice(&x.to_ne_bytes());
    }

    fn append_reply_cookie(&mut self, cookie: u64) -> Result {
        // 64 bit cookies do not fit into the header.
        let Ok(c) = u32::try_from(cookie) else {
            return Err(Errno::EOPNOTSUPP);
        };
        self.append_field_uint32(BUS_MESSAGE_HEADER_REPLY_SERIAL, c);
        self.reply_cookie = cookie;
        Ok(())
    }

    fn set_destination(&mut self, destination: &str) -> Result {
        self.append_field_string(
            BUS_MESSAGE_HEADER_DESTINATION,
            SD_BUS_TYPE_STRING,
            destination,
        )?;
        self.destination = Some(destination.into());
        Ok(())
    }

    fn set_sender(&mut self, sender: &str) -> Result {
        self.append_field_string(BUS_MESSAGE_HEADER_SENDER, SD_BUS_TYPE_STRING, sender)?;
        self.sender = Some(sender.into());
        Ok(())
    }

    /// Extends the body by padding and room for `sz` bytes. Nothing can be done with the message
    /// once it outgrew what the header can express.
    fn extend_body(&mut self, align: usize, sz: usize) -> Result {
        let start = align_to(self.body.len(), align);
        if start + sz > u32::MAX as usize {
            self.poisoned = true;
            return Err(Errno::ENOMEM);
        }
        self.body.resize(start, 0);
        Ok(())
    }

    /// The signature of the innermost container, the position in it, and what encloses it.
    fn write_position(&self) -> (&str, usize, u8) {
        match self.containers.last() {
            Some(c) => (&c.signature, c.index, c.enclosing),
            None => (&self.signature, self.root_index, 0),
        }
    }

    /// Checks that `contents` may come next. The top-level signature grows as needed, that of a
    /// container was fixed when it was opened.
    fn expect_signature(&self, contents: &str) -> Result {
        let (signature, index, enclosing) = self.write_position();
        if index < signature.len() {
            if !matches_at(signature, index, contents) {
                return Err(Errno::ENXIO);
            }
        } else if enclosing != 0 {
            return Err(Errno::ENXIO);
        }
        Ok(())
    }

    fn advance_signature(&mut self, contents: &str) {
        match self.containers.last_mut() {
            Some(c) if c.enclosing == SD_BUS_TYPE_ARRAY => (),
            Some(c) => c.index += contents.len(),
            None => {
                if self.root_index == self.signature.len() {
                    self.signature.push_str(contents);
                }
                self.root_index += contents.len();
            }
        }
    }

    fn append_basic(&mut self, v: Basic<'_>) -> Result {
        let type_ = [v.type_()];
        // The type codes are ASCII.
        let Ok(contents) = std::str::from_utf8(&type_) else {
            return Err(Errno::EINVAL);
        };
        self.expect_signature(contents)?;

        match v {
            Basic::String(s) | Basic::ObjectPath(s) => {
                let valid = match v {
                    Basic::String(_) => utf8_is_valid(s.as_bytes()).is_some(),
                    _ => object_path_is_valid(s),
                };
                if !valid {
                    return Err(Errno::EINVAL);
                }
                self.extend_body(4, 4 + s.len() + 1)?;
                self.body.extend_from_slice(&(s.len() as u32).to_ne_bytes());
                self.body.extend_from_slice(s.as_bytes());
                self.body.push(0);
            }
            Basic::Signature(s) => {
                if !signature_is_valid(s, true) {
                    return Err(Errno::EINVAL);
                }
                self.extend_body(1, 1 + s.len() + 1)?;
                self.body.push(s.len() as u8);
                self.body.extend_from_slice(s.as_bytes());
                self.body.push(0);
            }
            Basic::UnixFd(fd) => {
                if !self.allow_fds {
                    return Err(Errno::EOPNOTSUPP);
                }
                // SAFETY: the descriptor is valid while it is borrowed.
                let copy = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
                if copy < 0 {
                    return Err(Errno::last());
                }
                // SAFETY: fcntl() just returned it, nobody else owns it.
                let copy = unsafe { OwnedFd::from_raw_fd(copy) };
                self.append_fixed(&(self.fds.len() as u32).to_ne_bytes())?;
                self.fds.push(Rc::new(copy));
            }
            Basic::Byte(x) => self.append_fixed(&[x])?,
            Basic::Boolean(x) => self.append_fixed(&u32::from(x).to_ne_bytes())?,
            Basic::Int16(x) => self.append_fixed(&x.to_ne_bytes())?,
            Basic::Uint16(x) => self.append_fixed(&x.to_ne_bytes())?,
            Basic::Int32(x) => self.append_fixed(&x.to_ne_bytes())?,
            Basic::Uint32(x) => self.append_fixed(&x.to_ne_bytes())?,
            Basic::Int64(x) => self.append_fixed(&x.to_ne_bytes())?,
            Basic::Uint64(x) => self.append_fixed(&x.to_ne_bytes())?,
            Basic::Double(x) => self.append_fixed(&x.to_ne_bytes())?,
        }

        self.advance_signature(contents);
        Ok(())
    }

    /// Fixed size types are aligned to their size.
    fn append_fixed(&mut self, b: &[u8]) -> Result {
        self.extend_body(b.len(), b.len())?;
        self.body.extend_from_slice(b);
        Ok(())
    }

    fn open_container(&mut self, type_: u8, contents: &str) -> Result {
        let mut array = None;

        match type_ {
            SD_BUS_TYPE_ARRAY => {
                if !signature_is_single(contents, true) {
                    return Err(Errno::EINVAL);
                }
                let full = format!("a{contents}");
                self.expect_signature(&full)?;

                let alignment =
                    bus_type_get_alignment(char_at(contents, 0)).ok_or(Errno::EINVAL)?;
                self.append_fixed(&0u32.to_ne_bytes())?;
                let size_at = self.body.len() - 4;
                self.extend_body(alignment, 0)?;
                array = Some((size_at, self.body.len()));

                self.advance_signature(&full);
            }
            SD_BUS_TYPE_VARIANT => {
                if !signature_is_single(contents, false)
                    || contents.len() > SD_BUS_MAXIMUM_SIGNATURE_LENGTH
                {
                    return Err(Errno::EINVAL);
                }
                self.expect_signature("v")?;

                self.extend_body(1, 1 + contents.len() + 1)?;
                self.body.push(contents.len() as u8);
                self.body.extend_from_slice(contents.as_bytes());
                self.body.push(0);

                self.advance_signature("v");
            }
            SD_BUS_TYPE_STRUCT => {
                if contents.is_empty() || !signature_is_valid(contents, false) {
                    return Err(Errno::EINVAL);
                }
                let full = format!("({contents})");
                self.expect_signature(&full)?;
                self.extend_body(8, 0)?;
                self.advance_signature(&full);
            }
            SD_BUS_TYPE_DICT_ENTRY => {
                if !signature_is_pair(contents) {
                    return Err(Errno::EINVAL);
                }
                if self
                    .containers
                    .last()
                    .is_none_or(|c| c.enclosing != SD_BUS_TYPE_ARRAY)
                {
                    return Err(Errno::ENXIO);
                }
                self.expect_signature(&format!("{{{contents}}}"))?;
                self.extend_body(8, 0)?;
            }
            _ => return Err(Errno::EINVAL),
        }

        self.containers.push(WriteContainer {
            enclosing: type_,
            signature: contents.into(),
            index: 0,
            array,
        });
        Ok(())
    }

    fn close_container(&mut self) -> Result {
        let c = self.containers.last().ok_or(Errno::EINVAL)?;
        if let Some((size_at, begin)) = c.array {
            let size = (self.body.len() - begin) as u32;
            self.body[size_at..size_at + 4].copy_from_slice(&size.to_ne_bytes());
        } else if c.index != c.signature.len() {
            return Err(Errno::EINVAL);
        }
        self.containers.pop();
        Ok(())
    }

    // Reading

    fn wire_body(&self) -> Wire<'_> {
        Wire {
            endian: self.endian,
            b: &self.body,
        }
    }

    fn parse_fields(&mut self, got_ctrunc: bool) -> Result {
        let mut n_unix_fds_declared = None;
        let mut signature = None;
        let mut error_name = None;
        let mut reply_cookie = None;

        fn once<T>(slot: &mut Option<T>, v: T) -> Result {
            if slot.is_some() {
                return Err(Errno::EBADMSG);
            }
            *slot = Some(v);
            Ok(())
        }

        let w = Wire {
            endian: self.endian,
            b: &self.fields,
        };
        let mut index = 0;
        while index < w.b.len() {
            let ri = &mut index;
            let at = w.peek(ri, 8, 1)?;
            let field_type = w.b[at];
            let sig = w.peek_signature(ri)?;

            let expected = match field_type {
                BUS_MESSAGE_HEADER_INVALID => return Err(Errno::EBADMSG),
                BUS_MESSAGE_HEADER_PATH => "o",
                BUS_MESSAGE_HEADER_SIGNATURE => "g",
                BUS_MESSAGE_HEADER_REPLY_SERIAL | BUS_MESSAGE_HEADER_UNIX_FDS => "u",
                BUS_MESSAGE_HEADER_INTERFACE
                | BUS_MESSAGE_HEADER_MEMBER
                | BUS_MESSAGE_HEADER_ERROR_NAME
                | BUS_MESSAGE_HEADER_DESTINATION
                | BUS_MESSAGE_HEADER_SENDER => "s",
                _ => {
                    w.skip_fields(ri, None, sig, 0)?;
                    continue;
                }
            };
            if sig != expected {
                return Err(Errno::EBADMSG);
            }

            let mut string = |validate| w.peek_string(ri, validate).map(String::from);
            match field_type {
                BUS_MESSAGE_HEADER_PATH => once(&mut self.path, string(object_path_is_valid)?)?,
                BUS_MESSAGE_HEADER_INTERFACE => {
                    once(&mut self.interface, string(interface_name_is_valid)?)?;
                }
                BUS_MESSAGE_HEADER_MEMBER => {
                    once(&mut self.member, string(member_name_is_valid)?)?;
                }
                BUS_MESSAGE_HEADER_ERROR_NAME => {
                    once(&mut error_name, string(error_name_is_valid)?)?;
                }
                BUS_MESSAGE_HEADER_DESTINATION => {
                    once(&mut self.destination, string(service_name_is_valid)?)?;
                }
                BUS_MESSAGE_HEADER_SENDER => {
                    once(&mut self.sender, string(service_name_is_valid)?)?;
                }
                BUS_MESSAGE_HEADER_SIGNATURE => {
                    once(&mut signature, w.peek_signature(ri)?.to_owned())?;
                }
                BUS_MESSAGE_HEADER_REPLY_SERIAL => {
                    let serial = w.peek_uint32(ri)?;
                    if serial == 0 {
                        return Err(Errno::EBADMSG);
                    }
                    once(&mut reply_cookie, u64::from(serial))?;
                }
                _ => once(&mut n_unix_fds_declared, w.peek_uint32(ri)? as usize)?,
            }
        }
        self.reply_cookie = reply_cookie.unwrap_or(0);
        self.signature = signature.unwrap_or_default();

        // With MSG_CTRUNC the kernel may have dropped fds, for example because an LSM objected. Using
        // a dropped one fails later, when its index turns out to be out of range.
        let declared = n_unix_fds_declared.unwrap_or(0);
        let received = self.fds.len();
        let counts = format!("{received} received vs. {declared} declared.");
        let problem = match received.cmp(&declared) {
            Ordering::Greater => format!("too many fds: {counts}"),
            Ordering::Less if !got_ctrunc => format!("too few fds: {counts}"),
            Ordering::Equal if got_ctrunc => "truncated control data, refusing.".into(),
            Ordering::Less | Ordering::Equal => String::new(),
        };
        if !problem.is_empty() {
            log_debug!("Received a bus message with {problem}");
            return Err(Errno::EBADMSG);
        }
        if got_ctrunc {
            log_debug!(
                "Received a bus message with MSG_CTRUNC set with {received} fds received vs. {declared} declared."
            );
        }

        let complete = match MessageType::from_u8(self.type_) {
            MessageType::Signal => {
                self.path.is_some()
                    && self.interface.is_some()
                    && self.member.is_some()
                    && self.reply_cookie == 0
            }
            MessageType::MethodCall => {
                self.path.is_some() && self.member.is_some() && self.reply_cookie == 0
            }
            MessageType::MethodReturn => self.reply_cookie != 0,
            MessageType::MethodError => self.reply_cookie != 0 && error_name.is_some(),
            _ => true,
        };
        if !complete {
            return Err(Errno::EBADMSG);
        }

        // Refuse messages that claim to be local.
        if self.path.as_deref() == Some("/org/freedesktop/DBus/Local")
            || self.interface.as_deref() == Some("org.freedesktop.DBus.Local")
            || self.sender.as_deref() == Some("org.freedesktop.DBus.Local")
        {
            return Err(Errno::EBADMSG);
        }

        self.error = error_name.map(|n| Error::new(n, ""));
        Ok(())
    }
}

impl Message {
    fn from_data(data: Data) -> Self {
        Self {
            data: Rc::new(data),
            cursor: RefCell::default(),
        }
    }

    fn mutable(&mut self) -> Result<&mut Data> {
        if self.data.sealed {
            return Err(Errno::EPERM);
        }
        Ok(Rc::make_mut(&mut self.data))
    }

    fn writable(&mut self) -> Result<&mut Data> {
        let d = self.mutable()?;
        if d.poisoned {
            return Err(Errno::ESTALE);
        }
        Ok(d)
    }

    fn readable(&self) -> Result<&Data> {
        if !self.data.sealed {
            return Err(Errno::EPERM);
        }
        Ok(&self.data)
    }

    // Construction

    pub fn new(type_: MessageType) -> Self {
        Self::from_data(Data::new(type_))
    }

    /// Ties the message to a connection, whose abilities and settings apply from then on.
    pub(crate) fn for_bus(mut self, bus: &Bus) -> Self {
        self.apply_context(&bus.message_context());
        self
    }

    pub(crate) fn apply_context(&mut self, c: &MessageContext) {
        let d = Rc::make_mut(&mut self.data);
        d.bus = c.bus.clone();
        d.allow_fds = c.allow_fds;
        if c.allow_interactive_authorization {
            d.flags |= BUS_MESSAGE_ALLOW_INTERACTIVE_AUTHORIZATION;
        }
    }

    pub(crate) fn set_no_reply_expected(&mut self) -> Result {
        self.set_flag(BUS_MESSAGE_NO_REPLY_EXPECTED, true)
    }

    /// `destination` turns the broadcast into a unicast.
    pub fn new_signal_to(
        destination: Option<&str>,
        path: &str,
        interface: &str,
        member: &str,
    ) -> Result<Self> {
        if destination.is_some_and(|d| !service_name_is_valid(d))
            || !object_path_is_valid(path)
            || !interface_name_is_valid(interface)
            || !member_name_is_valid(member)
        {
            return Err(Errno::EINVAL);
        }

        let mut d = Data::new(MessageType::Signal);
        d.flags |= BUS_MESSAGE_NO_REPLY_EXPECTED;
        d.append_field_string(BUS_MESSAGE_HEADER_PATH, SD_BUS_TYPE_OBJECT_PATH, path)?;
        d.append_field_string(BUS_MESSAGE_HEADER_INTERFACE, SD_BUS_TYPE_STRING, interface)?;
        d.append_field_string(BUS_MESSAGE_HEADER_MEMBER, SD_BUS_TYPE_STRING, member)?;
        d.path = Some(path.into());
        d.interface = Some(interface.into());
        d.member = Some(member.into());
        if let Some(destination) = destination {
            d.set_destination(destination)?;
        }
        Ok(Self::from_data(d))
    }

    pub fn new_signal(path: &str, interface: &str, member: &str) -> Result<Self> {
        Self::new_signal_to(None, path, interface, member)
    }

    pub fn new_method_call(
        destination: Option<&str>,
        path: &str,
        interface: Option<&str>,
        member: &str,
    ) -> Result<Self> {
        if destination.is_some_and(|d| !service_name_is_valid(d))
            || !object_path_is_valid(path)
            || interface.is_some_and(|i| !interface_name_is_valid(i))
            || !member_name_is_valid(member)
        {
            return Err(Errno::EINVAL);
        }

        let mut d = Data::new(MessageType::MethodCall);
        d.append_field_string(BUS_MESSAGE_HEADER_PATH, SD_BUS_TYPE_OBJECT_PATH, path)?;
        d.append_field_string(BUS_MESSAGE_HEADER_MEMBER, SD_BUS_TYPE_STRING, member)?;
        d.path = Some(path.into());
        d.member = Some(member.into());
        if let Some(interface) = interface {
            d.append_field_string(BUS_MESSAGE_HEADER_INTERFACE, SD_BUS_TYPE_STRING, interface)?;
            d.interface = Some(interface.into());
        }
        if let Some(destination) = destination {
            d.set_destination(destination)?;
        }
        Ok(Self::from_data(d))
    }

    fn new_reply(&self, type_: MessageType) -> Result<Data> {
        let call = self.readable()?;
        if self.type_() != MessageType::MethodCall {
            return Err(Errno::EINVAL);
        }
        if call.serial == 0 {
            return Err(Errno::EOPNOTSUPP);
        }

        let mut d = Data::new(type_);
        d.bus = call.bus.clone();
        d.allow_fds = call.allow_fds;
        d.flags |= BUS_MESSAGE_NO_REPLY_EXPECTED;
        d.append_reply_cookie(call.serial.into())?;
        if let Some(sender) = &call.sender {
            d.set_destination(sender)?;
        }
        d.dont_send = call.flags & BUS_MESSAGE_NO_REPLY_EXPECTED != 0;
        d.enforced_reply_signature = call.enforced_reply_signature.clone();
        // The whole transaction is sensitive if the call was.
        d.sensitive = call.sensitive.clone();
        Ok(d)
    }

    pub fn new_method_return(&self) -> Result<Self> {
        self.new_reply(MessageType::MethodReturn)
            .map(Self::from_data)
    }

    pub fn new_method_error(&self, e: &Error) -> Result<Self> {
        let mut d = self.new_reply(MessageType::MethodError)?;
        Self::fill_error(&mut d, e)?;
        Ok(Self::from_data(d))
    }

    fn fill_error(d: &mut Data, e: &Error) -> Result {
        d.append_field_string(BUS_MESSAGE_HEADER_ERROR_NAME, SD_BUS_TYPE_STRING, &e.name)?;
        if !e.message.is_empty() {
            d.append_basic(Basic::String(&e.message))?;
        }
        d.error = Some(e.clone());
        Ok(())
    }

    /// An error reply that did not come from the peer: a timeout or a lost connection.
    pub(crate) fn new_synthetic_error(
        unique_name: Option<&str>,
        cookie: u64,
        e: &Error,
    ) -> Result<Self> {
        let mut d = Data::new(MessageType::MethodError);
        d.flags |= BUS_MESSAGE_NO_REPLY_EXPECTED;
        d.append_reply_cookie(cookie)?;
        if let Some(name) = unique_name {
            d.set_destination(name)?;
        }
        Self::fill_error(&mut d, e)?;
        d.sender = Some("org.freedesktop.DBus".into());
        d.own_sender = true;
        Ok(Self::from_data(d))
    }

    /// Names a sender without adding the header field, for messages that never left the process.
    pub(crate) fn set_sender_name(&mut self, sender: &str) {
        let d = Rc::make_mut(&mut self.data);
        d.sender = Some(sender.into());
        d.own_sender = true;
    }

    pub(crate) fn has_own_sender(&self) -> bool {
        self.data.own_sender
    }

    /// Takes apart what came in from a socket or a file: header, fields and body in one buffer.
    pub fn from_buffer(
        mut buffer: Vec<u8>,
        fds: Vec<OwnedFd>,
        got_ctrunc: bool,
        label: Option<String>,
    ) -> Result<Self> {
        if buffer.len() < HEADER_SIZE {
            return Err(Errno::EBADMSG);
        }

        let [endian, type_, flags, version] = [buffer[0], buffer[1], buffer[2], buffer[3]];
        // Unknown flags are fine.
        if !matches!(version, 1 | 2)
            || type_ == MessageType::Invalid.as_u8()
            || !matches!(endian, BUS_LITTLE_ENDIAN | BUS_BIG_ENDIAN)
        {
            return Err(Errno::EBADMSG);
        }

        let mut d = Data::new(MessageType::from_u8(type_));
        d.endian = endian;
        d.flags = flags;
        d.version = version;
        d.label = label;
        d.sealed = true;

        let w = Wire { endian, b: &buffer };
        let body_size = w.u32_at(4) as usize;
        d.serial = w.u32_at(8);
        let fields_size = w.u32_at(12) as usize;
        if d.serial == 0 {
            return Err(Errno::EBADMSG);
        }

        let body_begin = HEADER_SIZE + align_to(fields_size, 8);
        if body_begin > buffer.len() || body_size != buffer.len() - body_begin {
            return Err(Errno::EBADMSG);
        }

        d.body = buffer.split_off(body_begin);
        buffer.truncate(HEADER_SIZE + fields_size);
        d.fields = buffer.split_off(HEADER_SIZE);
        d.fds = fds.into_iter().map(Rc::new).collect();
        d.parse_fields(got_ctrunc)?;

        let mut m = Self::from_data(d);
        if m.type_() == MessageType::MethodError {
            // Without a readable text there is just none.
            let text = m.read::<String>().unwrap_or_default();
            if let Some(e) = &mut Rc::make_mut(&mut m.data).error {
                e.message = text;
            }
        }
        Ok(m)
    }

    /// A line for the debug log. What is received has one more space than what is sent, as upstream has it.
    pub(crate) fn log_debug(&self, what: &str, space: &str, suffix: &str) {
        if log_get_max_level() < LOG_DEBUG {
            return;
        }
        let na = |s: Option<&str>| s.filter(|s| !s.is_empty()).unwrap_or("n/a").to_owned();
        log_debug!(
            "{what} message type={} sender={} destination={} path={} interface={} member={}{space} \
             cookie={} reply_cookie={} signature={} error-name={} error-message={}{suffix}",
            na(self.type_().as_str()),
            na(self.sender()),
            na(self.destination()),
            na(self.path()),
            na(self.interface()),
            na(self.member()),
            self.cookie(),
            self.reply_cookie(),
            na(Some(&self.data.signature)),
            na(self.error().map(|e| e.name.as_str())),
            na(self.error().map(|e| e.message.as_str())),
        );
    }

    pub(crate) fn received(&mut self, c: &MessageContext, read_counter: u64) {
        let d = Rc::make_mut(&mut self.data);
        d.bus = c.bus.clone();
        d.allow_fds = c.allow_fds;
        d.read_counter = read_counter;
    }

    pub(crate) fn set_timestamp(&mut self, monotonic: Usec, realtime: Usec, seqnum: u64) {
        let d = Rc::make_mut(&mut self.data);
        d.monotonic = monotonic;
        d.realtime = realtime;
        d.seqnum = seqnum;
    }

    // Header

    pub fn type_(&self) -> MessageType {
        MessageType::from_u8(self.data.type_)
    }

    pub fn endian(&self) -> u8 {
        self.data.endian
    }

    pub fn flags(&self) -> u8 {
        self.data.flags
    }

    pub fn version(&self) -> u8 {
        self.data.version
    }

    /// Also known as the serial. 0 before the message was sealed.
    pub fn cookie(&self) -> u64 {
        self.data.serial.into()
    }

    /// The cookie of the call this is the reply to, or 0.
    pub fn reply_cookie(&self) -> u64 {
        self.data.reply_cookie
    }

    pub fn expect_reply(&self) -> bool {
        self.type_() == MessageType::MethodCall
            && self.data.flags & BUS_MESSAGE_NO_REPLY_EXPECTED == 0
    }

    pub fn auto_start(&self) -> bool {
        self.data.flags & BUS_MESSAGE_NO_AUTO_START == 0
    }

    pub fn allow_interactive_authorization(&self) -> bool {
        self.type_() == MessageType::MethodCall
            && self.data.flags & BUS_MESSAGE_ALLOW_INTERACTIVE_AUTHORIZATION != 0
    }

    pub fn path(&self) -> Option<&str> {
        self.data.path.as_deref()
    }

    pub fn interface(&self) -> Option<&str> {
        self.data.interface.as_deref()
    }

    pub fn member(&self) -> Option<&str> {
        self.data.member.as_deref()
    }

    pub fn destination(&self) -> Option<&str> {
        self.data.destination.as_deref()
    }

    pub fn sender(&self) -> Option<&str> {
        self.data.sender.as_deref()
    }

    /// The error of an error reply.
    pub fn error(&self) -> Option<&Error> {
        self.data.error.as_ref()
    }

    /// The error of an error reply, or the message itself.
    pub fn into_result(self) -> BusResult<Self> {
        match self.error() {
            Some(e) => Err(e.clone()),
            None => Ok(self),
        }
    }

    pub fn monotonic_usec(&self) -> Option<Usec> {
        Some(self.data.monotonic).filter(|t| *t > 0)
    }

    pub fn realtime_usec(&self) -> Option<Usec> {
        Some(self.data.realtime).filter(|t| *t > 0)
    }

    pub fn seqnum(&self) -> Option<u64> {
        Some(self.data.seqnum).filter(|t| *t > 0)
    }

    pub fn selinux_label(&self) -> Option<&str> {
        self.data.label.as_deref()
    }

    pub fn fds(&self) -> &[Rc<OwnedFd>] {
        &self.data.fds
    }

    /// Which message of the connection it is. Every one that comes in has a higher number.
    pub fn read_counter(&self) -> u64 {
        self.data.read_counter
    }

    pub(crate) fn timeout(&self) -> Usec {
        self.data.timeout
    }

    pub(crate) fn dont_send(&self) -> bool {
        self.data.dont_send
    }

    /// Whether both are clones of one message, not just equal.
    pub fn is_same(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.data, &other.data)
    }

    /// The connection this message belongs to, if it is still around.
    pub fn bus(&self) -> Option<Bus> {
        self.data.bus.upgrade()
    }

    pub fn is_sealed(&self) -> bool {
        self.data.sealed
    }

    pub fn is_signal(&self, interface: Option<&str>, member: Option<&str>) -> bool {
        self.type_() == MessageType::Signal
            && interface.is_none_or(|i| self.interface() == Some(i))
            && member.is_none_or(|m| self.member() == Some(m))
    }

    pub fn is_method_call(&self, interface: Option<&str>, member: Option<&str>) -> bool {
        self.type_() == MessageType::MethodCall
            && interface.is_none_or(|i| self.interface() == Some(i))
            && member.is_none_or(|m| self.member() == Some(m))
    }

    pub fn is_method_error(&self, name: Option<&str>) -> bool {
        self.type_() == MessageType::MethodError
            && name.is_none_or(|n| self.error().is_some_and(|e| e.name == n))
    }

    fn set_flag(&mut self, flag: u8, b: bool) -> Result {
        let d = self.mutable()?;
        if b {
            d.flags |= flag;
        } else {
            d.flags &= !flag;
        }
        Ok(())
    }

    pub fn set_expect_reply(&mut self, b: bool) -> Result {
        if self.type_() != MessageType::MethodCall {
            return Err(Errno::EPERM);
        }
        self.set_flag(BUS_MESSAGE_NO_REPLY_EXPECTED, !b)
    }

    pub fn set_auto_start(&mut self, b: bool) -> Result {
        self.set_flag(BUS_MESSAGE_NO_AUTO_START, !b)
    }

    pub fn set_allow_interactive_authorization(&mut self, b: bool) -> Result {
        self.set_flag(BUS_MESSAGE_ALLOW_INTERACTIVE_AUTHORIZATION, b)
    }

    pub fn set_destination(&mut self, destination: &str) -> Result {
        if !service_name_is_valid(destination) {
            return Err(Errno::EINVAL);
        }
        let d = self.mutable()?;
        if d.destination.is_some() {
            return Err(Errno::EEXIST);
        }
        d.set_destination(destination)
    }

    pub fn set_sender(&mut self, sender: &str) -> Result {
        if !service_name_is_valid(sender) {
            return Err(Errno::EINVAL);
        }
        let d = self.mutable()?;
        if d.sender.is_some() {
            return Err(Errno::EEXIST);
        }
        d.set_sender(sender)
    }

    /// Has the content erased from memory when the last clone goes away, in replies as well.
    pub fn sensitive(&self) {
        self.data.sensitive.set(true);
    }

    pub fn is_sensitive(&self) -> bool {
        self.data.sensitive.get()
    }

    pub(crate) fn enforce_reply_signature(&self, signature: impl Into<Rc<str>>) {
        *self.data.enforced_reply_signature.borrow_mut() = Some(signature.into());
    }

    // Writing

    /// Appends one value, a tuple becomes a structure.
    pub fn append<T: Encode + ?Sized>(&mut self, value: &T) -> Result {
        value.encode(self)
    }

    /// Appends the elements of a tuple one after the other, like the arguments of a method.
    pub fn append_args<T: EncodeArgs>(&mut self, args: &T) -> Result {
        args.encode_args(self)
    }

    pub fn append_basic(&mut self, v: Basic<'_>) -> Result {
        self.writable()?.append_basic(v)
    }

    pub fn append_string(&mut self, s: &str) -> Result {
        self.append_basic(Basic::String(s))
    }

    /// `contents` is the signature of what goes in, without the enclosing brackets.
    pub fn open_container(&mut self, type_: u8, contents: &str) -> Result {
        self.writable()?.open_container(type_, contents)
    }

    pub fn close_container(&mut self) -> Result {
        self.writable()?.close_container()
    }

    /// Runs `f` between `open_container()` and `close_container()`.
    pub fn with_container<E: From<Errno>>(
        &mut self,
        type_: u8,
        contents: &str,
        f: impl FnOnce(&mut Self) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        self.open_container(type_, contents)?;
        f(self)?;
        Ok(self.close_container()?)
    }

    /// Appends an array of a fixed size type from its representation in memory.
    pub fn append_array(&mut self, type_: u8, bytes: &[u8]) -> Result {
        let sz = bus_type_get_size(type_)
            .filter(|_| bus_type_is_trivial(type_) && type_ != SD_BUS_TYPE_BOOLEAN)
            .ok_or(Errno::EINVAL)?;
        if !bytes.len().is_multiple_of(sz) {
            return Err(Errno::EINVAL);
        }
        let d = self.writable()?;
        d.open_container(SD_BUS_TYPE_ARRAY, &(type_ as char).to_string())?;
        d.extend_body(1, bytes.len())?;
        d.body.extend_from_slice(bytes);
        d.close_container()
    }

    /// Copies the next element, or with `all` the rest of the container, from `source`. Returns
    /// whether there was any.
    pub fn copy(&mut self, source: &Message, all: bool) -> Result<bool> {
        let mut done_something = false;

        while let Some((type_, contents)) = source.peek_type()? {
            done_something = true;

            if let Some(contents) = contents {
                // An array of numbers can be taken as a whole.
                if type_ == SD_BUS_TYPE_ARRAY
                    && contents.len() == 1
                    && let t = char_at(&contents, 0)
                    && bus_type_is_trivial(t)
                    && t != SD_BUS_TYPE_BOOLEAN
                    && source.endian() == BUS_NATIVE_ENDIAN
                {
                    let bytes = source.read_array(t)?.ok_or(Errno::ENXIO)?;
                    self.append_array(t, bytes)?;
                    if all { continue } else { break }
                }

                source.enter_container(type_, Some(&contents))?;
                self.open_container(type_, &contents)?;
                self.copy(source, true)?;
                self.close_container()?;
                source.exit_container()?;
            } else {
                let v = source.read_basic(type_)?.ok_or(Errno::ENXIO)?;
                self.append_basic(v)?;
            }

            if !all {
                break;
            }
        }

        Ok(done_something)
    }

    /// Finishes construction. This is what makes a message sendable and readable.
    pub fn seal(&mut self, cookie: u64, timeout_usec: Usec) -> Result {
        if self.data.sealed {
            return Err(Errno::EPERM);
        }
        let d = Rc::make_mut(&mut self.data);
        if !d.containers.is_empty() {
            return Err(Errno::EBADMSG);
        }
        if d.poisoned {
            return Err(Errno::ESTALE);
        }
        let Ok(serial) = u32::try_from(cookie) else {
            return Err(Errno::EOPNOTSUPP);
        };

        if d.type_ == MessageType::MethodReturn.as_u8()
            && d.enforced_reply_signature
                .borrow()
                .as_ref()
                .is_some_and(|s| **s != *d.signature)
        {
            return Err(Errno::ENOMSG);
        }

        if !d.signature.is_empty() {
            let s = std::mem::take(&mut d.signature);
            let r = d.append_field_signature(BUS_MESSAGE_HEADER_SIGNATURE, &s);
            d.signature = s;
            r?;
        }
        if !d.fds.is_empty() {
            let n = d.fds.len() as u32;
            d.append_field_uint32(BUS_MESSAGE_HEADER_UNIX_FDS, n);
        }

        d.serial = serial;
        d.timeout = if d.flags & BUS_MESSAGE_NO_REPLY_EXPECTED != 0 {
            0
        } else {
            timeout_usec
        };
        d.sealed = true;
        *self.cursor.get_mut() = Cursor::default();
        Ok(())
    }

    /// The wire format up to where the body begins.
    pub(crate) fn header_blob(&self) -> Vec<u8> {
        let d = &self.data;
        let u32_bytes = |x: usize| {
            if d.endian == BUS_BIG_ENDIAN {
                (x as u32).to_be_bytes()
            } else {
                (x as u32).to_le_bytes()
            }
        };
        let mut b = Vec::with_capacity(self.size());
        b.extend_from_slice(&[d.endian, d.type_, d.flags, d.version]);
        b.extend_from_slice(&u32_bytes(d.body.len()));
        b.extend_from_slice(&u32_bytes(d.serial as usize));
        b.extend_from_slice(&u32_bytes(d.fields.len()));
        b.extend_from_slice(&d.fields);
        b.resize(align_to(b.len(), 8), 0);
        b
    }

    /// `bus_message_get_blob()`: the wire format.
    pub fn blob(&self) -> Vec<u8> {
        let mut b = self.header_blob();
        b.extend_from_slice(&self.data.body);
        b
    }

    pub fn fields_size(&self) -> usize {
        self.data.fields.len()
    }

    pub(crate) fn body(&self) -> &[u8] {
        &self.data.body
    }

    pub fn body_size(&self) -> usize {
        self.data.body.len()
    }

    /// The size on the wire.
    pub fn size(&self) -> usize {
        HEADER_SIZE + align_to(self.data.fields.len(), 8) + self.data.body.len()
    }

    // Reading

    /// Reads one value, a tuple reads a structure. ENXIO if something else comes next, or nothing.
    pub fn read<'a, T: Decode<'a>>(&'a self) -> Result<T> {
        T::decode(self)
    }

    /// Reads as many values as the tuple has elements.
    pub fn read_args<'a, T: DecodeArgs<'a>>(&'a self) -> Result<T> {
        T::decode_args(self)
    }

    /// Reads the next element of an array, `None` at its end.
    pub fn read_next<'a, T: Decode<'a>>(&'a self) -> Result<Option<T>> {
        if self.at_end(false)? {
            return Ok(None);
        }
        T::decode(self).map(Some)
    }

    /// The position in the signature of the innermost container, and its kind.
    fn read_position<R>(&self, f: impl FnOnce(&str, usize, u8) -> R) -> R {
        let c = self.cursor.borrow();
        match c.containers.last() {
            Some(c) => f(&c.signature, c.index, c.enclosing),
            None => f(&self.data.signature, c.root_index, 0),
        }
    }

    fn end_of_signature(&self) -> bool {
        self.read_position(|s, i, _| i >= s.len())
    }

    fn end_of_array(&self) -> bool {
        let c = self.cursor.borrow();
        c.containers
            .last()
            .is_some_and(|k| k.enclosing == SD_BUS_TYPE_ARRAY && c.rindex >= k.begin + k.array_size)
    }

    /// Whether the current container has nothing more, with `complete` whether the message has not.
    pub fn at_end(&self, complete: bool) -> Result<bool> {
        self.readable()?;
        if complete && !self.cursor.borrow().containers.is_empty() {
            return Ok(false);
        }
        Ok(self.end_of_signature() || self.end_of_array())
    }

    fn advance_read_signature(&self, n: usize) {
        let mut c = self.cursor.borrow_mut();
        match c.containers.last_mut() {
            Some(k) if k.enclosing == SD_BUS_TYPE_ARRAY => (),
            Some(k) => k.index += n,
            None => c.root_index += n,
        }
    }

    /// Reads one value of a basic type, `None` at the end of an array.
    pub fn read_basic(&self, type_: u8) -> Result<Option<Basic<'_>>> {
        let d = self.readable()?;
        if !bus_type_is_basic(type_) {
            return Err(Errno::EINVAL);
        }
        if self.end_of_signature() {
            return Err(Errno::ENXIO);
        }
        if self.end_of_array() {
            return Ok(None);
        }
        if self.read_position(|s, i, _| char_at(s, i)) != type_ {
            return Err(Errno::ENXIO);
        }

        let w = d.wire_body();
        let mut rindex = self.cursor.borrow().rindex;
        let v = match type_ {
            SD_BUS_TYPE_STRING => Basic::String(w.peek_string(&mut rindex, |_| true)?),
            SD_BUS_TYPE_OBJECT_PATH => {
                Basic::ObjectPath(w.peek_string(&mut rindex, object_path_is_valid)?)
            }
            SD_BUS_TYPE_SIGNATURE => Basic::Signature(w.peek_signature(&mut rindex)?),
            _ => {
                let align = bus_type_get_alignment(type_).ok_or(Errno::EINVAL)?;
                let sz = bus_type_get_size(type_).ok_or(Errno::EINVAL)?;
                let at = w.peek(&mut rindex, align, sz)?;
                match type_ {
                    SD_BUS_TYPE_BYTE => Basic::Byte(w.b[at]),
                    SD_BUS_TYPE_BOOLEAN => Basic::Boolean(w.u32_at(at) != 0),
                    SD_BUS_TYPE_INT16 => Basic::Int16(w.u16_at(at) as i16),
                    SD_BUS_TYPE_UINT16 => Basic::Uint16(w.u16_at(at)),
                    SD_BUS_TYPE_INT32 => Basic::Int32(w.u32_at(at) as i32),
                    SD_BUS_TYPE_UINT32 => Basic::Uint32(w.u32_at(at)),
                    SD_BUS_TYPE_INT64 => Basic::Int64(w.u64_at(at) as i64),
                    SD_BUS_TYPE_UINT64 => Basic::Uint64(w.u64_at(at)),
                    SD_BUS_TYPE_DOUBLE => Basic::Double(f64::from_bits(w.u64_at(at))),
                    _ => {
                        let fd = d.fds.get(w.u32_at(at) as usize);
                        Basic::UnixFd(fd.ok_or(Errno::EBADMSG)?.as_fd())
                    }
                }
            }
        };

        self.cursor.borrow_mut().rindex = rindex;
        self.advance_read_signature(1);
        Ok(Some(v))
    }

    /// The type that comes next and, for a container, the signature of its contents. `None` at the
    /// end of the current container.
    pub fn peek_type(&self) -> Result<Option<(u8, Option<String>)>> {
        let d = self.readable()?;
        if self.end_of_signature() || self.end_of_array() {
            return Ok(None);
        }

        self.read_position(|s, i, _| {
            let s = &s[i..];
            let t = char_at(s, 0);
            if bus_type_is_basic(t) {
                return Ok(Some((t, None)));
            }
            match t {
                SD_BUS_TYPE_ARRAY => {
                    let l = signature_element_length(&s[1..])?;
                    Ok(Some((t, Some(s[1..1 + l].into()))))
                }
                SD_BUS_TYPE_STRUCT_BEGIN | SD_BUS_TYPE_DICT_ENTRY_BEGIN => {
                    let l = signature_element_length(s)?;
                    let t = if t == SD_BUS_TYPE_STRUCT_BEGIN {
                        SD_BUS_TYPE_STRUCT
                    } else {
                        SD_BUS_TYPE_DICT_ENTRY
                    };
                    Ok(Some((t, Some(s[1..l - 1].into()))))
                }
                SD_BUS_TYPE_VARIANT => {
                    let mut rindex = self.cursor.borrow().rindex;
                    let contents = d.wire_body().peek_signature(&mut rindex)?;
                    Ok(Some((t, Some(contents.into()))))
                }
                _ => Err(Errno::EINVAL),
            }
        })
    }

    /// Enters a container, returns false at the end of an array. `contents` of `None` accepts any.
    pub fn enter_container(&self, type_: u8, contents: Option<&str>) -> Result<bool> {
        let d = self.readable()?;

        let peeked;
        let contents = match contents {
            Some(c) => c,
            None => match self.peek_type()? {
                Some((tt, Some(cc))) if tt == type_ => {
                    peeked = cc;
                    &peeked
                }
                None if self.end_of_array() => return Ok(false),
                _ => return Err(Errno::ENXIO),
            },
        };

        // The 32/32 limit of the specification is checked with the signature. It says nothing about
        // stacked variants, hence this one.
        if self.cursor.borrow().containers.len() >= BUS_CONTAINER_DEPTH {
            return Err(Errno::EBADMSG);
        }
        if self.end_of_signature() {
            return Err(Errno::ENXIO);
        }
        if self.end_of_array() {
            return Ok(false);
        }

        let (before, parent_index) = {
            let c = self.cursor.borrow();
            (
                c.rindex,
                c.containers.last().map_or(c.root_index, |k| k.index),
            )
        };
        let expect = |full: &str| {
            if self.read_position(|s, i, _| matches_at(s, i, full)) {
                Ok(())
            } else {
                Err(Errno::ENXIO)
            }
        };

        let w = d.wire_body();
        let mut rindex = before;
        let mut array_size = 0;
        let consumed = match type_ {
            SD_BUS_TYPE_ARRAY => {
                if !signature_is_single(contents, true) {
                    return Err(Errno::EINVAL);
                }
                expect(&format!("a{contents}"))?;
                array_size = w.peek_uint32(&mut rindex)? as usize;
                if array_size > BUS_ARRAY_MAX_SIZE {
                    return Err(Errno::EBADMSG);
                }
                let alignment =
                    bus_type_get_alignment(char_at(contents, 0)).ok_or(Errno::EINVAL)?;
                w.peek(&mut rindex, alignment, 0)?;
                1 + contents.len()
            }
            SD_BUS_TYPE_VARIANT => {
                if !signature_is_single(contents, false) {
                    return Err(Errno::EINVAL);
                }
                expect("v")?;
                if w.peek_signature(&mut rindex)? != contents {
                    return Err(Errno::ENXIO);
                }
                1
            }
            SD_BUS_TYPE_STRUCT => {
                if contents.is_empty() || !signature_is_valid(contents, false) {
                    return Err(Errno::EINVAL);
                }
                expect(&format!("({contents})"))?;
                w.peek(&mut rindex, 8, 0)?;
                contents.len() + 2
            }
            SD_BUS_TYPE_DICT_ENTRY => {
                if !signature_is_pair(contents) {
                    return Err(Errno::EINVAL);
                }
                if self.read_position(|_, _, e| e) != SD_BUS_TYPE_ARRAY {
                    return Err(Errno::ENXIO);
                }
                expect(&format!("{{{contents}}}"))?;
                w.peek(&mut rindex, 8, 0)?;
                0
            }
            _ => return Err(Errno::EINVAL),
        };

        self.advance_read_signature(consumed);
        let mut c = self.cursor.borrow_mut();
        c.rindex = rindex;
        c.containers.push(ReadContainer {
            enclosing: type_,
            signature: contents.into(),
            index: 0,
            parent_index,
            before,
            begin: rindex,
            array_size,
        });
        Ok(true)
    }

    /// EBUSY if the container was not read completely.
    pub fn exit_container(&self) -> Result {
        self.readable()?;
        let mut c = self.cursor.borrow_mut();
        let rindex = c.rindex;
        let k = c.containers.last().ok_or(Errno::ENXIO)?;
        let complete = if k.enclosing == SD_BUS_TYPE_ARRAY {
            k.begin + k.array_size == rindex
        } else {
            k.index >= k.signature.len()
        };
        if !complete {
            return Err(Errno::EBUSY);
        }
        c.containers.pop();
        Ok(())
    }

    /// Goes back to the beginning of the message, or only of the current container.
    pub fn rewind(&self, complete: bool) -> Result<bool> {
        self.readable()?;
        let mut c = self.cursor.borrow_mut();
        if complete {
            *c = Cursor::default();
        } else if let Some(k) = c.containers.last_mut() {
            k.index = 0;
            c.rindex = k.begin;
        } else {
            c.root_index = 0;
            c.rindex = 0;
        }
        drop(c);
        Ok(self.read_position(|s, _, _| !s.is_empty()))
    }

    /// Skips values of the given types, or one of whatever comes next. False at the end of an array.
    pub fn skip(&self, types: Option<&str>) -> Result<bool> {
        self.readable()?;

        let next;
        let types = match types {
            Some(t) => t,
            None => {
                if self.end_of_signature() {
                    return Err(Errno::ENXIO);
                }
                if self.end_of_array() {
                    return Ok(false);
                }
                next = self.read_position(|s, i, _| {
                    signature_element_length(&s[i..]).map(|l| s[i..i + l].to_owned())
                })?;
                &next
            }
        };

        let mut types = types;
        let mut first = true;
        while !types.is_empty() {
            let l = self.skip_one(types)?;
            if l == 0 {
                // Only the first of several values can be missing.
                return if first { Ok(false) } else { Ok(true) };
            }
            types = &types[l..];
            first = false;
        }
        Ok(!first)
    }

    /// Returns how much of the signature was dealt with, 0 at the end of an array.
    fn skip_one(&self, types: &str) -> Result<usize> {
        let t = char_at(types, 0);
        if bus_type_is_basic(t) {
            return Ok(usize::from(self.read_basic(t)?.is_some()));
        }

        match t {
            SD_BUS_TYPE_ARRAY => {
                let k = signature_element_length(&types[1..])?;
                let s = &types[1..1 + k];
                if !self.enter_container(SD_BUS_TYPE_ARRAY, Some(s))? {
                    return Ok(0);
                }
                while self.skip(Some(s))? {}
                self.exit_container()?;
                Ok(1 + k)
            }
            SD_BUS_TYPE_VARIANT => {
                let Some((x, contents)) = self.peek_type()? else {
                    return Ok(0);
                };
                if x != SD_BUS_TYPE_VARIANT {
                    return Err(Errno::ENXIO);
                }
                self.enter_container(SD_BUS_TYPE_VARIANT, contents.as_deref())?;
                self.skip(contents.as_deref())?;
                self.exit_container()?;
                Ok(1)
            }
            SD_BUS_TYPE_STRUCT_BEGIN | SD_BUS_TYPE_DICT_ENTRY_BEGIN => {
                let k = signature_element_length(types)?;
                let s = &types[1..k - 1];
                let c = if t == SD_BUS_TYPE_STRUCT_BEGIN {
                    SD_BUS_TYPE_STRUCT
                } else {
                    SD_BUS_TYPE_DICT_ENTRY
                };
                if !self.enter_container(c, Some(s))? {
                    return Ok(0);
                }
                self.skip(Some(s))?;
                self.exit_container()?;
                Ok(k)
            }
            _ => Err(Errno::EINVAL),
        }
    }

    /// The memory of an array of a fixed size type, `None` at the end of an array of arrays. Only
    /// for messages in native byte order.
    pub fn read_array(&self, type_: u8) -> Result<Option<&[u8]>> {
        let d = self.readable()?;
        if !bus_type_is_trivial(type_) {
            return Err(Errno::EINVAL);
        }
        if d.endian != BUS_NATIVE_ENDIAN && type_ != SD_BUS_TYPE_BYTE {
            return Err(Errno::EOPNOTSUPP);
        }
        if !self.enter_container(SD_BUS_TYPE_ARRAY, Some(&(type_ as char).to_string()))? {
            return Ok(None);
        }

        let r = {
            let mut c = self.cursor.borrow_mut();
            let sz = c.containers.last().map_or(0, |k| k.array_size);
            let r = d.wire_body().peek(&mut c.rindex, 1, sz);
            r.map(|at| &d.body[at..at + sz])
        };
        match r.and_then(|s| self.exit_container().map(|()| s)) {
            Ok(s) => Ok(Some(s)),
            Err(e) => {
                self.quit_container();
                Err(e)
            }
        }
    }

    /// `read_array()` of bytes, which have no byte order.
    pub fn read_bytes(&self) -> Result<Option<&[u8]>> {
        self.read_array(SD_BUS_TYPE_BYTE)
    }

    /// Leaves a container as if it had never been entered.
    fn quit_container(&self) {
        let mut c = self.cursor.borrow_mut();
        let Some(k) = c.containers.pop() else {
            return;
        };
        c.rindex = k.before;
        match c.containers.last_mut() {
            Some(parent) => parent.index = k.parent_index,
            None => c.root_index = k.parent_index,
        }
    }

    /// Whether `type_` comes next, with `contents` if given. A `type_` of 0 accepts any.
    pub fn verify_type(&self, type_: u8, contents: Option<&str>) -> Result<bool> {
        Ok(self.peek_type()?.is_some_and(|(t, c)| {
            (type_ == 0 || t == type_) && (contents.is_none() || c.as_deref() == contents)
        }))
    }

    /// The signature of the whole message, or of the current container.
    pub fn signature(&self, complete: bool) -> String {
        if complete || !self.data.sealed {
            return self.data.signature.clone();
        }
        self.read_position(|s, _, _| s.into())
    }

    pub fn is_empty(&self) -> bool {
        self.data.signature.is_empty()
    }

    pub fn has_signature(&self, signature: &str) -> bool {
        self.data.signature == signature
    }

    /// Positions the cursor at argument `i`. Arguments are only looked at up to the first that is
    /// neither a string nor an array of strings, as match rules do.
    fn get_arg_skip(&self, i: usize) -> Result<(u8, Option<String>)> {
        self.rewind(true)?;
        for j in 0.. {
            let (t, contents) = self.peek_type()?.ok_or(Errno::ENXIO)?;
            let stringy = match t {
                SD_BUS_TYPE_STRING | SD_BUS_TYPE_OBJECT_PATH | SD_BUS_TYPE_SIGNATURE => true,
                SD_BUS_TYPE_ARRAY => matches!(contents.as_deref(), Some("s" | "o" | "g")),
                _ => false,
            };
            if !stringy {
                return Err(Errno::ENXIO);
            }
            if j == i {
                return Ok((t, contents));
            }
            self.skip(None)?;
        }
        Err(Errno::ENXIO)
    }

    pub(crate) fn get_arg(&self, i: usize) -> Result<&str> {
        let (t, contents) = self.get_arg_skip(i)?;
        if contents.is_some() {
            return Err(Errno::ENXIO);
        }
        self.read_basic(t)?
            .and_then(|v| v.as_str())
            .ok_or(Errno::ENXIO)
    }

    pub(crate) fn get_arg_strv(&self, i: usize) -> Result<Vec<&str>> {
        let (t, _) = self.get_arg_skip(i)?;
        if t != SD_BUS_TYPE_ARRAY {
            return Err(Errno::ENXIO);
        }
        self.read_strv()
    }

    /// Reads an array of strings, paths or signatures.
    pub fn read_strv(&self) -> Result<Vec<&str>> {
        let Some((SD_BUS_TYPE_ARRAY, Some(contents))) = self.peek_type()? else {
            return Err(Errno::ENXIO);
        };
        if !matches!(contents.as_str(), "s" | "o" | "g") {
            return Err(Errno::ENXIO);
        }
        self.enter_container(SD_BUS_TYPE_ARRAY, Some(&contents))?;
        let mut l = Vec::new();
        while let Some(v) = self.read_basic(char_at(&contents, 0))? {
            l.extend(v.as_str());
        }
        self.exit_container()?;
        Ok(l)
    }

    /// `bus_message_remarshal()`: the same message in our version and byte order.
    pub(crate) fn remarshal(&self, method_call_timeout: Usec) -> Result<Self> {
        let d = self.readable()?;
        let reader = self.clone();
        reader.rewind(true)?;

        let mut n = match self.type_() {
            MessageType::Signal => Self::new_signal(
                d.path.as_deref().unwrap_or(""),
                d.interface.as_deref().unwrap_or(""),
                d.member.as_deref().unwrap_or(""),
            )?,
            MessageType::MethodCall => Self::new_method_call(
                d.destination.as_deref(),
                d.path.as_deref().unwrap_or(""),
                d.interface.as_deref(),
                d.member.as_deref().unwrap_or(""),
            )?,
            t @ (MessageType::MethodReturn | MessageType::MethodError) => {
                let mut n = Data::new(t);
                n.append_reply_cookie(d.reply_cookie)?;
                if let Some(e) = &d.error {
                    n.append_field_string(
                        BUS_MESSAGE_HEADER_ERROR_NAME,
                        SD_BUS_TYPE_STRING,
                        &e.name,
                    )?;
                    n.error = Some(e.clone());
                }
                Self::from_data(n)
            }
            _ => return Err(Errno::EINVAL),
        };

        let nd = n.mutable()?;
        nd.bus = d.bus.clone();
        if let (Some(destination), None) = (&d.destination, &nd.destination) {
            nd.set_destination(destination)?;
        }
        if let Some(sender) = &d.sender {
            nd.set_sender(sender)?;
        }
        nd.flags |= d.flags & (BUS_MESSAGE_NO_REPLY_EXPECTED | BUS_MESSAGE_NO_AUTO_START);

        n.copy(&reader, true)?;

        let timeout = if d.timeout == 0 && d.flags & BUS_MESSAGE_NO_REPLY_EXPECTED == 0 {
            method_call_timeout
        } else {
            d.timeout
        };
        n.seal(d.serial.into(), timeout)?;
        Ok(n)
    }

    /// `bus_message_make_log_fields()`
    pub fn log_fields(&self) -> Vec<String> {
        let mut l = Vec::new();
        let mut add = |k: &str, v: Option<&str>| {
            if let Some(v) = v {
                l.push(format!("{k}={v}"));
            }
        };
        add("DBUS_MESSAGE_TYPE", self.type_().as_str());
        add("DBUS_SENDER", self.sender());
        add("DBUS_DESTINATION", self.destination());
        add("DBUS_PATH", self.path());
        add("DBUS_INTERFACE", self.interface());
        add("DBUS_MEMBER", self.member());
        add("DBUS_MESSAGE_COOKIE", Some(&self.cookie().to_string()));
        if self.reply_cookie() != 0 {
            let c = self.reply_cookie().to_string();
            add("DBUS_MESSAGE_REPLY_COOKIE", Some(&c));
        }
        add(
            "DBUS_SIGNATURE",
            Some(self.data.signature.as_str()).filter(|s| !s.is_empty()),
        );
        add("DBUS_ERROR_NAME", self.error().map(|e| e.name.as_str()));
        add(
            "DBUS_ERROR_MESSAGE",
            self.error().map(|e| e.message.as_str()),
        );
        l
    }
}

impl std::fmt::Debug for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Message")
            .field("type", &self.type_())
            .field("cookie", &self.cookie())
            .field("reply_cookie", &self.reply_cookie())
            .field("sender", &self.sender())
            .field("destination", &self.destination())
            .field("path", &self.path())
            .field("interface", &self.interface())
            .field("member", &self.member())
            .field("error", &self.error())
            .field("signature", &self.data.signature)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::*;
    use std::collections::BTreeMap;

    type AnyResult = std::result::Result<(), Box<dyn std::error::Error>>;

    /// The message of test-bus-marshal.c.
    fn piep(cookie: u64) -> Message {
        let mut m =
            Message::new_method_call(Some("foobar.waldo"), "/", Some("foobar.waldo"), "Piep")
                .unwrap();
        fill(&mut m).unwrap();
        m.seal(cookie, 0).unwrap();
        m
    }

    fn fill(m: &mut Message) -> Result {
        m.append_args(&())?;
        m.append("a string")?;
        m.append(&None::<&str>)?;
        m.append_args(&(["string #1", "string #2"], Signature::new("sba(tt)ss")))?;
        m.append_args(&("foobar", ["foo", "bar", "waldo", "piep", "pap"], "after"))?;
        m.append(&BTreeMap::from([
            (3u8, Variant("foo")),
            (5u8, Variant("waldo")),
        ]))?;
        m.append_args(&(8u8, (777u64, 7u8), 9u8, (77u8, 7777u64), 10u8))?;
        assert_eq!(m.open_container(b'r', ""), Err(Errno::EINVAL));
        m.append_args(&(true, [("aaa", "1"), ("bbb", "2"), ("ccc", "3")]))?;
        m.open_container(b'a', "s")?;
        m.append_basic(Basic::String("foobar"))?;
        m.append_basic(Basic::String("waldo"))?;
        m.close_container()?;
        m.append_string("hallo")?;
        m.append(&[-1, -2, 0, 1, 2])?;
        m.append(&[0u32; 0])?;
        m.append(&[("foo", 815u64, 47.0, ObjectPath::new("/"))])
    }

    fn check(m: &Message) -> AnyResult {
        let (x, x2, l, s): (&str, &str, Vec<&str>, Signature<'_>) = m.read_args()?;
        assert_eq!((x, x2, s.as_str()), ("a string", "", "sba(tt)ss"));
        assert_eq!(l, ["string #1", "string #2"]);

        let (x, l, d): (&str, Vec<String>, String) = m.read_args()?;
        assert_eq!((x, d.as_str()), ("foobar", "after"));
        assert_eq!(l, ["foo", "bar", "waldo", "piep", "pap"]);

        let d: BTreeMap<u8, Variant<&str>> = m.read()?;
        assert_eq!(
            d.into_iter().collect::<Vec<_>>(),
            [(3, Variant("foo")), (5, Variant("waldo"))]
        );

        assert_eq!(m.read_args::<(u8, (u64, u8))>()?, (8, (777, 7)));
        assert_eq!(m.read_args::<(u8, (u8, u64))>()?, (9, (77, 7777)));
        assert_eq!(m.read::<u8>()?, 10);
        assert_eq!(m.enter_container(b'r', Some("")), Err(Errno::EINVAL));

        assert!(m.read::<bool>()?);
        assert_eq!(
            m.read::<Vec<(&str, &str)>>()?,
            [("aaa", "1"), ("bbb", "2"), ("ccc", "3")]
        );
        assert!(m.verify_type(b'a', Some("s"))?);
        assert_eq!(m.read::<Vec<&str>>()?, ["foobar", "waldo"]);
        assert_eq!(m.read_basic(b's')?.and_then(|b| b.as_str()), Some("hallo"));
        if m.endian() == BUS_NATIVE_ENDIAN {
            let bytes: Vec<u8> = [-1i32, -2, 0, 1, 2]
                .iter()
                .flat_map(|x| x.to_ne_bytes())
                .collect();
            assert_eq!(m.read_array(b'i')?, Some(bytes.as_slice()));
            assert_eq!(m.read_array(b'u')?, Some([].as_slice()));
        } else {
            assert_eq!(m.read_array(b'i'), Err(Errno::EOPNOTSUPP));
            assert_eq!(m.read::<Vec<i32>>()?, [-1, -2, 0, 1, 2]);
            assert!(m.read::<Vec<u32>>()?.is_empty());
        }
        assert_eq!(
            m.read::<Vec<(&str, u64, f64, ObjectPath<'_>)>>()?,
            [("foo", 815, 47.0, "/".into())]
        );
        assert_eq!(m.peek_type()?, None);
        assert!(m.at_end(true)?);
        assert_eq!(m.read::<&str>(), Err(Errno::ENXIO));
        Ok(())
    }

    #[test]
    fn marshal() -> AnyResult {
        let m = piep(4711);
        check(&m)?;

        // What the C library makes of the same calls.
        assert_eq!(m.blob(), include_bytes!("../testdata/marshal.bin"));

        let m = Message::from_buffer(m.blob(), vec![], false, None)?;
        assert_eq!(m.cookie(), 4711);
        assert_eq!(m.destination(), Some("foobar.waldo"));
        assert_eq!(m.path(), Some("/"));
        assert_eq!(m.interface(), Some("foobar.waldo"));
        assert_eq!(m.member(), Some("Piep"));
        assert!(m.expect_reply());
        check(&m)?;

        let mut copy =
            Message::new_method_call(Some("foobar.waldo"), "/", Some("foobar.waldo"), "Piep")?;
        m.rewind(true)?;
        assert!(copy.copy(&m, true)?);
        copy.seal(4712, 0)?;
        assert_eq!(copy.body(), m.body());
        check(&copy)
    }

    #[test]
    fn skip() -> AnyResult {
        let m = piep(1);
        assert!(m.verify_type(b's', None)?);
        assert!(m.skip(Some("ssasg"))?);
        assert!(m.verify_type(b's', None)?);
        assert!(m.skip(Some("sass"))?);
        assert!(m.verify_type(b'a', Some("{yv}"))?);
        assert!(m.skip(Some("a{yv}y(ty)y(yt)y"))?);
        assert!(m.verify_type(b'b', None)?);
        assert!(m.read::<bool>()?);

        assert!(m.enter_container(b'a', None)?);
        let mut l = Vec::new();
        while let Some(x) = m.read_next::<(&str, &str)>()? {
            l.push(x);
        }
        m.exit_container()?;
        assert_eq!(l, [("aaa", "1"), ("bbb", "2"), ("ccc", "3")]);

        // One at a time, up to the end.
        m.rewind(true)?;
        let mut n = 0;
        while !m.at_end(true)? {
            assert!(m.skip(None)?);
            n += 1;
        }
        assert_eq!(n, 20);
        Ok(())
    }

    /// Swaps the byte order of a message that is known to be the one of `piep()`.
    fn swap(m: &Message) -> Vec<u8> {
        fn swap_at(b: &mut [u8], i: usize, n: usize) {
            b[i..i + n].reverse();
        }
        let mut b = m.blob();
        b[0] = if BUS_NATIVE_ENDIAN == b'l' {
            b'B'
        } else {
            b'l'
        };
        for i in [4, 8, 12] {
            swap_at(&mut b, i, 4);
        }
        // Each string field of the header has its length behind id and signature.
        let fields = m.fields_size();
        let mut i = 16;
        while i < 16 + fields {
            let id = b[i];
            if id == BUS_MESSAGE_HEADER_SIGNATURE {
                break;
            }
            let l = u32::from_ne_bytes([b[i + 4], b[i + 5], b[i + 6], b[i + 7]]) as usize;
            swap_at(&mut b, i + 4, 4);
            i = align_to(i + 8 + l + 1, 8);
        }

        fn body(m: &Message, b: &mut [u8], base: usize) {
            while let Some((t, contents)) = m.peek_type().unwrap() {
                let at = m.cursor.borrow().rindex;
                let align = bus_type_get_alignment(t).unwrap();
                let at = base + align_to(at, align);
                match contents {
                    Some(c) => {
                        m.enter_container(t, Some(&c)).unwrap();
                        body(m, b, base);
                        m.exit_container().unwrap();
                        if t == b'a' {
                            swap_at(b, at, 4);
                        }
                    }
                    None => {
                        m.read_basic(t).unwrap();
                        match t {
                            b's' | b'o' => swap_at(b, at, 4),
                            b'g' => (),
                            _ => swap_at(b, at, bus_type_get_size(t).unwrap()),
                        }
                    }
                }
            }
        }
        m.rewind(true).unwrap();
        let base = m.header_blob().len();
        body(m, &mut b, base);
        b
    }

    #[test]
    fn foreign_endian() -> AnyResult {
        let native = piep(4711);
        let m = Message::from_buffer(swap(&native), vec![], false, None)?;
        assert_ne!(m.endian(), BUS_NATIVE_ENDIAN);
        assert_eq!(m.cookie(), 4711);
        check(&m)?;

        let back = m.remarshal(0)?;
        assert_eq!(back.body(), native.body());
        assert_eq!(back.endian(), BUS_NATIVE_ENDIAN);
        Ok(())
    }

    #[test]
    fn dynamic_values() -> AnyResult {
        let m = piep(1);
        let mut values = Vec::new();
        while let Some(v) = Value::read_value(&m)? {
            values.push(v);
        }

        let mut n = Message::new_method_call(None, "/", None, "Foo")?;
        for v in &values {
            v.append_value(&mut n)?;
        }
        n.seal(1, 0)?;
        assert_eq!(n.body(), m.body());

        let mut n = Message::new_method_call(None, "/", None, "Foo")?;
        n.append(&values)?;
        n.seal(1, 0)?;
        assert!(n.has_signature("av"));
        assert_eq!(n.read::<Vec<Value>>()?, values);
        Ok(())
    }

    #[test]
    fn types_have_to_match() -> AnyResult {
        let mut m = Message::new_method_call(None, "/", None, "Foo")?;
        assert_eq!(m.close_container(), Err(Errno::EINVAL));
        assert_eq!(m.open_container(b'e', "sv"), Err(Errno::ENXIO));
        m.open_container(b'a', "{sv}")?;
        assert_eq!(m.append("foo"), Err(Errno::ENXIO));
        assert_eq!(m.open_container(b'e', "si"), Err(Errno::ENXIO));
        m.open_container(b'e', "sv")?;
        assert_eq!(m.append(&1u32), Err(Errno::ENXIO));
        m.append("key")?;
        assert_eq!(m.close_container(), Err(Errno::EINVAL));
        m.append(&Variant(1u32))?;
        assert_eq!(m.append(&1u32), Err(Errno::ENXIO));
        m.close_container()?;
        assert_eq!(m.clone().seal(1, 0), Err(Errno::EBADMSG));
        m.close_container()?;

        for (v, e) in [
            (Basic::ObjectPath("foo"), Errno::EINVAL),
            (Basic::String("a\0b"), Errno::EINVAL),
            (Basic::String("\u{fffe}"), Errno::EINVAL),
            (Basic::Signature("("), Errno::EINVAL),
        ] {
            assert_eq!(m.append_basic(v), Err(e));
        }
        assert_eq!(m.read::<u8>(), Err(Errno::EPERM));
        m.seal(1, 0)?;
        assert_eq!(m.append("foo"), Err(Errno::EPERM));
        assert_eq!(m.seal(2, 0), Err(Errno::EPERM));
        assert!(m.has_signature("a{sv}"));

        assert_eq!(m.enter_container(b'a', Some("{ss}")), Err(Errno::ENXIO));
        assert!(m.enter_container(b'a', Some("{sv}"))?);
        assert_eq!(m.exit_container(), Err(Errno::EBUSY));
        assert!(m.enter_container(b'e', None)?);
        assert_eq!(m.read::<&str>()?, "key");
        assert_eq!(m.enter_container(b'v', Some("s")), Err(Errno::ENXIO));
        assert_eq!(m.read::<Variant<u32>>()?.0, 1);
        m.exit_container()?;
        assert!(!m.enter_container(b'e', Some("sv"))?);
        m.rewind(false)?;
        assert_eq!(
            m.read::<DictEntry<&str, Variant<u32>>>()?,
            DictEntry("key", Variant(1))
        );
        m.exit_container()?;
        assert!(m.at_end(true)?);
        Ok(())
    }

    #[test]
    fn replies() -> AnyResult {
        let mut call = Message::new_method_call(Some("a.b"), "/", None, "Foo")?;
        call.set_sender("c.d")?;
        assert_eq!(call.new_method_return().err(), Some(Errno::EPERM));
        call.seal(7, 0)?;
        call.enforce_reply_signature("u");
        call.sensitive();

        let mut r = call.new_method_return()?;
        assert_eq!((r.reply_cookie(), r.destination()), (7, Some("c.d")));
        assert!(!r.dont_send() && r.is_sensitive());
        assert_eq!(r.clone().seal(8, 0), Err(Errno::ENOMSG));
        r.append(&1u32)?;
        r.seal(8, 0)?;

        let mut e = call.new_method_error(&Error::new("foo.Bar", "message"))?;
        e.seal(9, 0)?;
        let e = Message::from_buffer(e.blob(), vec![], false, None)?;
        assert_eq!(e.error(), Some(&Error::new("foo.Bar", "message")));
        assert!(e.is_method_error(Some("foo.Bar")));
        assert_eq!(e.into_result().unwrap_err().message, "message");
        Ok(())
    }

    // A bus disconnects who sends these, although `str` allows them.
    #[test]
    fn noncharacters() -> AnyResult {
        let planes = (0..=16).flat_map(|p| [p << 16 | 0xfffe, p << 16 | 0xffff]);
        let invalid: Vec<String> = (0xfdd0..=0xfdef)
            .chain(planes)
            .map(|c| format!("a{}b", char::from_u32(c).unwrap()))
            .collect();
        assert_eq!(invalid.len(), 66);

        let new = || Message::new_method_call(Some("foo.bar"), "/", Some("foo.bar"), "Ping");
        for s in &invalid {
            let einval = Err(Errno::EINVAL);
            assert_eq!(new()?.append(s.as_str()), einval, "{s:?}");
            assert_eq!(new()?.append(&Some(s.as_str())), einval);
            assert_eq!(new()?.append_string(s), einval);
            assert_eq!(new()?.append(&vec!["fine", s]), einval);
            assert_eq!(new()?.append(&Variant(s.as_str())), einval);
            assert_eq!(new()?.append(&vec![DictEntry(s.as_str(), 1u32)]), einval);
            assert_eq!(Value::String(s.clone()).append_value(&mut new()?), einval);
            assert_eq!(new()?.set_destination(s), einval);
            assert!(Message::new_signal("/", "foo.bar", s).is_err());

            // Text from somebody else is escaped, text we made ourselves has to be right.
            let mut call = new()?;
            call.seal(1, 0)?;
            assert!(
                call.new_method_error(&Error::new("foo.Bar", s.as_str()))
                    .is_ok()
            );
            let e = Error::from_errno(Errno::EIO, s.as_str());
            assert_eq!(call.new_method_error(&e).err(), Some(Errno::EINVAL));

            // The same bytes as they could come in, in place of a valid string of that length.
            let valid = "x".repeat(s.len());
            let mut m = new()?;
            m.append(valid.as_str())?;
            m.seal(1, 0)?;
            let mut blob = m.blob();
            let at = blob.len() - 1 - s.len();
            assert_eq!(&blob[at..at + s.len()], valid.as_bytes());
            blob[at..at + s.len()].copy_from_slice(s.as_bytes());
            let m = Message::from_buffer(blob, vec![], false, None)?;
            assert_eq!(m.read::<&str>(), Err(Errno::EBADMSG));
            assert_eq!(m.skip(None), Err(Errno::EBADMSG));
            assert_eq!(new()?.copy(&m, true), Err(Errno::EBADMSG));
        }

        for s in [
            "\u{fdcf}",
            "\u{fdf0}",
            "\u{fffd}",
            "\u{1fffd}",
            "\u{10fffd}",
            "\u{feff}",
        ] {
            let mut m = new()?;
            m.append(s)?;
            m.seal(1, 0)?;
            let m = Message::from_buffer(m.blob(), vec![], false, None)?;
            assert_eq!(m.read::<&str>()?, s);
        }
        Ok(())
    }

    #[test]
    fn fds_truncated() -> AnyResult {
        let file = |n: &str| -> std::result::Result<OwnedFd, std::io::Error> {
            Ok(std::fs::File::open(n)?.into())
        };
        let ino = |fd: BorrowedFd<'_>| {
            let f = std::fs::File::from(fd.try_clone_to_owned().unwrap());
            std::os::unix::fs::MetadataExt::ino(&f.metadata().unwrap())
        };
        let (a, b) = (file("/dev/null")?, file("/proc/self/exe")?);

        let mut m = Message::new_method_call(Some("foo.bar"), "/", Some("foo.bar"), "Ping")?;
        m.append_args(&(a.as_fd(), b.as_fd()))?;
        m.seal(1, 0)?;
        let blob = m.blob();
        let parse = |fds: Vec<&OwnedFd>, ctrunc| {
            let fds = fds.into_iter().map(|f| f.try_clone().unwrap()).collect();
            Message::from_buffer(blob.clone(), fds, ctrunc, None)
        };

        let m = parse(vec![&a, &b], false)?;
        assert_eq!(ino(m.read::<BorrowedFd<'_>>()?), ino(a.as_fd()));
        assert_eq!(ino(m.read::<UnixFd>()?.0.as_fd()), ino(b.as_fd()));

        assert_eq!(parse(vec![&a], false).err(), Some(Errno::EBADMSG));

        let m = parse(vec![&a], true)?;
        assert_eq!(ino(m.read::<BorrowedFd<'_>>()?), ino(a.as_fd()));
        assert_eq!(m.read::<BorrowedFd<'_>>().err(), Some(Errno::EBADMSG));

        assert_eq!(parse(vec![&a, &b, &a], true).err(), Some(Errno::EBADMSG));
        assert_eq!(
            parse(vec![], true)?.read::<BorrowedFd<'_>>().err(),
            Some(Errno::EBADMSG)
        );
        Ok(())
    }

    #[test]
    fn nested_variant_depth_limit() {
        let message = |depth: usize| {
            let mut fields = vec![0xff, 1, b'v', 0];
            for _ in 0..depth {
                fields.extend_from_slice(&[1, b'v', 0]);
            }
            fields.extend_from_slice(&[1, b'y', 0, 0]);
            let l = (fields.len() as u32).to_ne_bytes();
            let mut b = vec![BUS_NATIVE_ENDIAN, 2, 0, 1, 0, 0, 0, 0];
            b.extend_from_slice(&1u32.to_ne_bytes());
            b.extend_from_slice(&l);
            b.extend_from_slice(&fields);
            b.resize(align_to(b.len(), 8), 0);
            Message::from_buffer(b, vec![], false, None)
        };
        // Both are refused, but the first only for not saying what it is a reply to.
        assert_eq!(message(BUS_CONTAINER_DEPTH + 1).err(), Some(Errno::EBADMSG));

        let w = |depth: usize| {
            let mut b = [1, b'v', 0].repeat(depth);
            b.extend_from_slice(&[1, b'y', 0, 0]);
            Wire {
                endian: BUS_NATIVE_ENDIAN,
                b: &b,
            }
            .skip_fields(&mut 0, None, "v", 0)
        };
        assert_eq!(w(BUS_CONTAINER_DEPTH - 2), Ok(()));
        assert_eq!(w(BUS_CONTAINER_DEPTH - 1), Err(Errno::EBADMSG));
    }

    /// Whatever comes in must neither panic nor be accepted with garbage in the header.
    #[test]
    fn corrupted_messages() {
        let blob = piep(4711).blob();
        for i in 0..blob.len() {
            assert!(Message::from_buffer(blob[..i].to_vec(), vec![], false, None).is_err());
            for x in [0, 1, 0x7f, 0x80, 0xff] {
                let mut b = blob.clone();
                b[i] = x;
                let Ok(m) = Message::from_buffer(b, vec![], false, None) else {
                    continue;
                };
                while m.skip(None) == Ok(true) {}
            }
        }
    }
}
