//! `rpc-server.c`: the end that has the module, for what systemd calls. p11-kit's other clients are told that the rest is not supported.

use std::ffi::CStr;
use std::io::ErrorKind;

use sd_basic::log_debug;
use sd_basic::memory_util::Erased;
use sd_driver::{Connection, Limit};

use crate::capi::*;
use crate::library::Library;
use crate::message::{
    Function, HANDSHAKE, Kind, PARSE_ERROR, Reader, VERSION, Writer, receive, send, size,
};
use crate::module::{Calls, MAX_SLOTS, checked_sizes};
use crate::{Error, Result};

/// Objects in one answer
const MAX_FOUND: usize = 1024;

/// `p11_kit_remote_serve_module()`. Returns when the other side hangs up. Whoever asks for something from a module that could not be loaded is told
/// why.
pub fn serve(connection: &Connection, library: &Result<Library>) -> std::io::Result<()> {
    Server(library.as_ref().map(|l| l as &dyn Calls).map_err(|e| *e)).run(connection)
}

/// The answer to one request, for the C interface in `examples/p11_rpc_server.rs`.
#[doc(hidden)]
pub fn answer(library: &Library, request: &[u8]) -> Option<Vec<u8>> {
    let answer = Server(Ok(library)).answer(&Reader::new(request.to_vec()))?;
    Some(answer.data().to_vec())
}

pub(crate) struct Server<'a>(pub(crate) Result<&'a dyn Calls>);

impl Server<'_> {
    pub(crate) fn run(&self, connection: &Connection) -> std::io::Result<()> {
        let Some(version) = connection.read_or_end(1, Limit::NONE)? else {
            return Ok(());
        };
        let version = version.first().map_or(0, |v| VERSION.min(*v));
        connection.write(&[version], Limit::NONE)?;
        while let Some((number, request)) = receive(connection, Limit::NONE)? {
            let answer = self
                .answer(&request)
                .ok_or(std::io::Error::from(ErrorKind::InvalidData))?;
            send(connection, number, &[], answer.data(), Limit::NONE)?;
        }
        Ok(())
    }

    /// `p11_rpc_server_handle()`. `None` if the request makes no sense, after which there is nothing to be expected from the other side.
    pub(crate) fn answer(&self, request: &Reader) -> Option<Writer> {
        let r = match request.function(Function::request) {
            Ok(Function::Error) => return None,
            Ok(f) => self.call(f, request),
            Err(PARSE_ERROR) => return None,
            Err(e) => Err(e),
        };
        Some(r.unwrap_or_else(|Error(rv)| {
            let mut w = Writer::answer(Function::Error);
            w.ulong(rv);
            w
        }))
    }

    fn initialize(&self, r: &Reader) -> Result {
        let handshake = r.input()?;
        let has_reserved = r.u8()? != 0;
        let reserved = r.input()?;
        r.end()?;
        if handshake != Some(HANDSHAKE) {
            log_debug!("invalid handshake received from connecting module");
            return Err(Error(CKR_GENERAL_ERROR));
        }
        let calls = self.0?;
        let reserved = reserved
            .filter(|_| has_reserved)
            .map(CStr::from_bytes_until_nul)
            .transpose()
            .map_err(|_e| Error(CKR_GENERAL_ERROR))?;
        calls.initialize(reserved)
    }

    /// Reads all of the request before the module is called.
    fn call(&self, function: Function, r: &Reader) -> Result<Writer> {
        let mut w = Writer::answer(function);
        if function == Function::Initialize {
            return self.initialize(r).map(|()| w);
        }
        let calls = self.0?;
        match function {
            Function::Error | Function::Initialize => return Err(PARSE_ERROR),
            Function::Loaded => r.end()?,
            Function::InitializeUnmanaged => {
                r.end()?;
                calls.initialize_unmanaged()?;
            }
            Function::Finalize => {
                r.end()?;
                calls.finalize()?;
            }
            Function::GetInfo => {
                r.end()?;
                let info = calls.info()?;
                w.version(info.cryptokiVersion);
                w.bytes(Some(&info.manufacturerID));
                w.ulong(info.flags);
                w.bytes(Some(&info.libraryDescription));
                w.version(info.libraryVersion);
            }
            Function::GetSlotList => slots(calls, r, &mut w)?,
            Function::GetSlotInfo => {
                let slot = r.ulong()?;
                r.end()?;
                let info = calls.slot_info(slot)?;
                w.bytes(Some(&info.slotDescription));
                w.bytes(Some(&info.manufacturerID));
                w.ulong(info.flags);
                w.version(info.hardwareVersion);
                w.version(info.firmwareVersion);
            }
            Function::GetTokenInfo => {
                let slot = r.ulong()?;
                r.end()?;
                write_token_info(&calls.token_info(slot)?, &mut w);
            }
            Function::GetMechanismInfo => {
                let (slot, mechanism) = (r.ulong()?, r.ulong()?);
                r.end()?;
                let info = calls.mechanism_info(slot, mechanism)?;
                for n in [info.ulMinKeySize, info.ulMaxKeySize, info.flags] {
                    w.ulong(n);
                }
            }
            Function::OpenSession => {
                let (slot, flags) = (r.ulong()?, r.ulong()?);
                r.end()?;
                w.ulong(calls.open_session(slot, flags)?);
            }
            Function::CloseSession => {
                let session = r.ulong()?;
                r.end()?;
                calls.close_session(session)?;
            }
            Function::GetSessionInfo => {
                let session = r.ulong()?;
                r.end()?;
                let info = calls.session_info(session)?;
                for n in [info.slotID, info.state, info.flags, info.ulDeviceError] {
                    w.ulong(n);
                }
            }
            Function::Login => {
                let (session, user, pin) = (r.ulong()?, r.ulong()?, r.input()?);
                r.end()?;
                calls.login(session, user, pin)?;
            }
            Function::DestroyObject => {
                let (session, object) = (r.ulong()?, r.ulong()?);
                r.end()?;
                calls.destroy_object(session, object)?;
            }
            Function::GetAttributeValue => attribute_values(calls, r, &mut w)?,
            Function::FindObjectsInit => {
                let (session, attributes) = (r.ulong()?, r.attributes()?);
                r.end()?;
                calls.find_init(session, &attributes)?;
            }
            Function::FindObjects => find_objects(calls, r, &mut w)?,
            Function::FindObjectsFinal => {
                let session = r.ulong()?;
                r.end()?;
                calls.find_final(session)?;
            }
            Function::DecryptInit => {
                let (session, mechanism, key) = (r.ulong()?, r.mechanism()?, r.ulong()?);
                r.end()?;
                calls.decrypt_init(session, &mechanism, key)?;
            }
            Function::Decrypt => decrypt(calls, r, &mut w)?,
            Function::DeriveKey => {
                let (session, mechanism, key) = (r.ulong()?, r.mechanism()?, r.ulong()?);
                let template = r.attributes()?;
                r.end()?;
                w.ulong(calls.derive_key(session, &mechanism, key, &template)?);
            }
            Function::GenerateRandom => {
                let (session, room) = (r.ulong()?, r.room()?);
                r.end()?;
                let mut out = room.unwrap_or_default();
                calls.random(session, &mut out)?;
                w.byte_array(Some(&out));
            }
        }
        Ok(w)
    }
}

fn slots(calls: &dyn Calls, r: &Reader, w: &mut Writer) -> Result {
    let (only_with_token, room) = (r.u8()?, r.u32()? as usize);
    r.end()?;
    // Nobody here asks for that.
    if only_with_token != 0 {
        return Err(Error(CKR_FUNCTION_NOT_SUPPORTED));
    }
    if room == 0 {
        w.ulong_array_size(calls.slot_count()?);
        return Ok(());
    }
    if room > MAX_SLOTS {
        return Err(Error(CKR_HOST_MEMORY));
    }
    let mut slots = vec![0; room];
    let n = match calls.slots(&mut slots) {
        Ok(n) => n,
        Err(Error(CKR_BUFFER_TOO_SMALL)) => {
            w.ulong_array_size(room as CK_ULONG);
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    // Whatever the module says, there was no more room.
    slots.truncate(usize::try_from(n).unwrap_or(usize::MAX));
    w.ulong_array(&slots);
    Ok(())
}

/// As many as there is room for on the other side. An error after the first one comes with the next call.
fn find_objects(calls: &dyn Calls, r: &Reader, w: &mut Writer) -> Result {
    let (session, room) = (r.ulong()?, r.u32()? as usize);
    r.end()?;
    let mut found = Vec::new();
    while found.len() < room.min(MAX_FOUND) {
        match calls.find_next(session) {
            Ok(Some(object)) => found.push(object),
            Ok(None) => break,
            Err(e) if found.is_empty() => return Err(e),
            Err(_) => break,
        }
    }
    w.ulong_array(&found);
    Ok(())
}

fn write_token_info(info: &CK_TOKEN_INFO, w: &mut Writer) {
    w.bytes(Some(&info.label));
    w.bytes(Some(&info.manufacturerID));
    w.bytes(Some(&info.model));
    w.bytes(Some(&info.serialNumber));
    for n in [
        info.flags,
        info.ulMaxSessionCount,
        info.ulSessionCount,
        info.ulMaxRwSessionCount,
        info.ulRwSessionCount,
        info.ulMaxPinLen,
        info.ulMinPinLen,
        info.ulTotalPublicMemory,
        info.ulFreePublicMemory,
        info.ulTotalPrivateMemory,
        info.ulFreePrivateMemory,
    ] {
        w.ulong(n);
    }
    w.version(info.hardwareVersion);
    w.version(info.firmwareVersion);
    w.bytes(Some(&info.utcTime));
}

/// Some errors come along with the sizes, all others without anything.
fn attribute_values(calls: &dyn Calls, r: &Reader, w: &mut Writer) -> Result {
    let (session, object, mut buffers) = (r.ulong()?, r.ulong()?, r.wanted()?);
    r.end()?;
    let mut wanted: Vec<_> = buffers
        .iter_mut()
        .map(|(kind, room)| (*kind, room.as_deref_mut()))
        .collect();
    let (result, sizes) = calls.attributes(session, object, &mut wanted);
    let (mut result, mut sizes) = checked_sizes(result, &sizes, &wanted);
    for (n, (kind, _)) in sizes.iter_mut().zip(&wanted) {
        if *n != CK_UNAVAILABLE_INFORMATION && !Kind::of(*kind).has_room(*n) {
            log_debug!("An attribute of type {kind:#x} has {n} bytes, which cannot be right.");
            *n = CK_UNAVAILABLE_INFORMATION;
            result = result.and(Err(Error(CKR_GENERAL_ERROR)));
        }
    }
    let rv = match result {
        Ok(()) => CKR_OK,
        Err(Error(
            rv @ (CKR_ATTRIBUTE_SENSITIVE | CKR_ATTRIBUTE_TYPE_INVALID | CKR_BUFFER_TOO_SMALL),
        )) => rv,
        Err(e) => return Err(e),
    };
    w.u32(size(buffers.len()));
    for ((kind, room), n) in buffers.iter().zip(sizes) {
        let value = usize::try_from(n)
            .ok()
            .and_then(|n| room.as_ref()?.get(..n));
        w.attribute(*kind, n, value);
    }
    w.ulong(rv);
    Ok(())
}

fn decrypt(calls: &dyn Calls, r: &Reader, w: &mut Writer) -> Result {
    let (session, data, room) = (r.ulong()?, r.input()?.unwrap_or_default(), r.room()?);
    r.end()?;
    let only_size = room.is_none();
    let mut out: Erased = room.unwrap_or_default();
    let (result, n) = calls.decrypt(session, data, &mut out);
    match result {
        Ok(()) if !only_size => {
            let value = usize::try_from(n).ok().and_then(|n| out.get(..n));
            // It has written past the end, or says so.
            w.byte_array(Some(value.ok_or(Error(CKR_GENERAL_ERROR))?));
        }
        Ok(()) | Err(Error(CKR_BUFFER_TOO_SMALL)) => w.byte_array_size(n),
        Err(e) => return Err(e),
    }
    Ok(())
}
