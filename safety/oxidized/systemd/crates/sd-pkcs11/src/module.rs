//! What can be done with a module, no matter where it runs.

use std::borrow::Cow;
use std::cell::RefCell;
use std::ffi::CStr;

use sd_basic::log_debug;
use sd_basic::memory_util::Erased;

use crate::capi::*;
use crate::config::Settings;
use crate::uri::Attribute;
use crate::{Error, Result};

/// A larger attribute, or more data than this, is taken for a mistake of the module.
pub const MAX_VALUE: usize = 16 * 1024 * 1024;

/// The same for the number of slots.
pub(crate) const MAX_SLOTS: usize = 65536;

/// The same for the number of objects that a search returns.
const MAX_OBJECTS: u32 = if cfg!(test) { 1 << 16 } else { 1 << 20 };

/// Sizes that a module may return for these attributes. Any other is one of an attribute that is not there, and an error if the module says there is
/// none.
pub(crate) fn checked_sizes(
    mut r: Result,
    returned: &[CK_ULONG],
    wanted: &[Wanted<'_>],
) -> (Result, Vec<CK_ULONG>) {
    let check = |(returned, (_, buffer)): (&CK_ULONG, &Wanted<'_>)| {
        let limit = buffer.as_ref().map_or(MAX_VALUE, |b| b.len());
        if *returned == CK_UNAVAILABLE_INFORMATION
            || usize::try_from(*returned).is_ok_and(|n| n <= limit)
        {
            return *returned;
        }
        if r.is_ok() {
            log_debug!("An attribute has {returned} bytes, more than {limit}.");
            r = Err(Error(CKR_GENERAL_ERROR));
        }
        CK_UNAVAILABLE_INFORMATION
    };
    let sizes = returned.iter().zip(wanted).map(check).collect();
    (r, sizes)
}

#[derive(Debug)]
pub enum FindError<E> {
    Init(Error),
    Next(Error),
    Final(Error),
    /// The function that was called with the objects
    Other(E),
}

/// An attribute that is asked for: only its size, or its value too.
pub type Wanted<'b> = (CK_ULONG, Option<&'b mut [u8]>);

#[derive(Clone, Copy, Debug)]
pub enum Mechanism<'a> {
    RsaPkcs,
    /// The label is empty.
    RsaPkcsOaep {
        hash: CK_ULONG,
        mgf: CK_ULONG,
    },
    Ecdh1Derive {
        public_data: &'a [u8],
    },
}

/// The functions of a module as they are, which nothing outside of this crate calls but the C interfaces in `examples/`.
#[doc(hidden)]
pub trait Calls {
    fn initialize(&self, reserved: Option<&CStr>) -> Result;
    fn initialize_unmanaged(&self) -> Result;
    fn finalize(&self) -> Result;
    fn info(&self) -> Result<CK_INFO>;
    fn slot_count(&self) -> Result<CK_ULONG>;
    /// Returns how many there are.
    fn slots(&self, slots: &mut [CK_SLOT_ID]) -> Result<CK_ULONG>;
    fn slot_info(&self, slot: CK_SLOT_ID) -> Result<CK_SLOT_INFO>;
    fn token_info(&self, slot: CK_SLOT_ID) -> Result<CK_TOKEN_INFO>;
    fn mechanism_info(&self, slot: CK_SLOT_ID, mechanism: CK_ULONG) -> Result<CK_MECHANISM_INFO>;
    fn open_session(&self, slot: CK_SLOT_ID, flags: CK_ULONG) -> Result<CK_SESSION_HANDLE>;
    fn close_session(&self, session: CK_SESSION_HANDLE) -> Result;
    fn session_info(&self, session: CK_SESSION_HANDLE) -> Result<CK_SESSION_INFO>;
    fn login(&self, session: CK_SESSION_HANDLE, user: CK_ULONG, pin: Option<&[u8]>) -> Result;
    fn destroy_object(&self, session: CK_SESSION_HANDLE, object: CK_OBJECT_HANDLE) -> Result;
    /// Returns the sizes as well, whatever the module says there.
    fn attributes(
        &self,
        session: CK_SESSION_HANDLE,
        object: CK_OBJECT_HANDLE,
        wanted: &mut [Wanted<'_>],
    ) -> (Result, Vec<CK_ULONG>);
    fn find_init(&self, session: CK_SESSION_HANDLE, attributes: &[Attribute]) -> Result;
    fn find_next(&self, session: CK_SESSION_HANDLE) -> Result<Option<CK_OBJECT_HANDLE>>;
    fn find_final(&self, session: CK_SESSION_HANDLE) -> Result;
    fn decrypt_init(
        &self,
        session: CK_SESSION_HANDLE,
        mechanism: &Mechanism<'_>,
        key: CK_OBJECT_HANDLE,
    ) -> Result;
    /// Returns the size as well, also if it was too large for the buffer.
    fn decrypt(
        &self,
        session: CK_SESSION_HANDLE,
        data: &[u8],
        out: &mut [u8],
    ) -> (Result, CK_ULONG);
    fn derive_key(
        &self,
        session: CK_SESSION_HANDLE,
        mechanism: &Mechanism<'_>,
        key: CK_OBJECT_HANDLE,
        template: &[Attribute],
    ) -> Result<CK_OBJECT_HANDLE>;
    fn random(&self, session: CK_SESSION_HANDLE, out: &mut [u8]) -> Result;
}

/// A module that is loaded and ready, see [`Modules`](crate::Modules).
pub struct Module {
    pub(crate) name: Vec<u8>,
    pub(crate) settings: Settings,
    pub(crate) critical: bool,
    /// Whether it is started and ended with some care. Off for the few that do not like that, with `managed: no`.
    pub(crate) managed: bool,
    /// Whether it was us who started it
    pub(crate) started: bool,
    pub(crate) calls: Box<dyn Calls>,
    /// What is still open when it ends has to be closed first.
    pub(crate) sessions: RefCell<Vec<CK_SESSION_HANDLE>>,
}

impl Module {
    /// `p11_kit_module_get_name()`
    pub fn name(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.name)
    }

    #[doc(hidden)]
    pub fn calls(&self) -> &dyn Calls {
        &*self.calls
    }

    #[doc(hidden)]
    pub fn setting(&self, name: &[u8]) -> Option<&[u8]> {
        self.settings.get(name).map(Vec::as_slice)
    }

    pub fn info(&self) -> Result<CK_INFO> {
        self.calls.info()
    }

    /// Those without a token as well.
    pub fn slots(&self) -> Result<Vec<CK_SLOT_ID>> {
        for _ in 0..16 {
            let n = usize::try_from(self.calls.slot_count()?).unwrap_or(usize::MAX);
            if n == 0 {
                return Ok(Vec::new());
            }
            if n > MAX_SLOTS {
                log_debug!("Module {} claims to have {n} slots.", self.name());
                return Err(Error(CKR_HOST_MEMORY));
            }
            let mut slots = vec![0; n];
            match self.calls.slots(&mut slots) {
                Ok(n) => {
                    slots.truncate(usize::try_from(n).unwrap_or(usize::MAX));
                    return Ok(slots);
                }
                // Somebody plugged something in in between.
                Err(Error(CKR_BUFFER_TOO_SMALL)) => {}
                Err(e) => return Err(e),
            }
        }
        Err(Error(CKR_BUFFER_TOO_SMALL))
    }

    pub fn slot_info(&self, slot: CK_SLOT_ID) -> Result<CK_SLOT_INFO> {
        self.calls.slot_info(slot)
    }

    pub fn token_info(&self, slot: CK_SLOT_ID) -> Result<CK_TOKEN_INFO> {
        self.calls.token_info(slot)
    }

    pub fn mechanism_info(
        &self,
        slot: CK_SLOT_ID,
        mechanism: CK_ULONG,
    ) -> Result<CK_MECHANISM_INFO> {
        self.calls.mechanism_info(slot, mechanism)
    }

    /// One that only reads.
    pub fn open_session(&self, slot: CK_SLOT_ID) -> Result<Session<'_>> {
        let handle = self.calls.open_session(slot, CKF_SERIAL_SESSION)?;
        self.sessions.borrow_mut().push(handle);
        Ok(Session {
            module: self,
            handle,
        })
    }

    /// `C_Initialize()`, for which it is no error if somebody else did it already.
    pub(crate) fn start(&mut self) -> Result {
        let reserved = self
            .settings
            .get(b"x-init-reserved".as_slice())
            .and_then(|r| std::ffi::CString::new(r.as_slice()).ok());
        let r = if self.managed {
            self.calls.initialize(reserved.as_deref())
        } else {
            self.calls.initialize_unmanaged()
        };
        match r {
            Ok(()) => self.started = true,
            Err(Error(CKR_CRYPTOKI_ALREADY_INITIALIZED)) => {
                log_debug!("{}: module was already initialized", self.name());
                self.started = !self.managed;
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }

    pub(crate) fn stop(&mut self) {
        if self.managed {
            for session in self.sessions.take() {
                if let Err(e) = self.calls.close_session(session) {
                    log_debug!("couldn't close session: {e}");
                }
            }
        }
        if std::mem::take(&mut self.started)
            && let Err(e) = self.calls.finalize()
        {
            log_debug!("{}: module failed to finalize: {e}", self.name());
        }
    }
}

/// The connection to a token. Ends with the module at the latest.
pub struct Session<'a> {
    module: &'a Module,
    handle: CK_SESSION_HANDLE,
}

impl<'a> Session<'a> {
    pub fn module(&self) -> &'a Module {
        self.module
    }

    pub fn close(self) -> Result {
        self.module.calls.close_session(self.handle)?;
        let mut sessions = self.module.sessions.borrow_mut();
        sessions.retain(|s| *s != self.handle);
        Ok(())
    }

    pub fn info(&self) -> Result<CK_SESSION_INFO> {
        self.module.calls.session_info(self.handle)
    }

    /// Without a PIN through the protected authentication path.
    pub fn login(&self, pin: Option<&[u8]>) -> Result {
        self.module.calls.login(self.handle, CKU_USER, pin)
    }

    pub fn destroy_object(&self, object: CK_OBJECT_HANDLE) -> Result {
        self.module.calls.destroy_object(self.handle, object)
    }

    /// Returns the sizes as well, [`CK_UNAVAILABLE_INFORMATION`] for an attribute that the object does not have, in which case the result is
    /// `CKR_ATTRIBUTE_TYPE_INVALID`. A value has never more than its buffer.
    pub fn attribute_values<const N: usize>(
        &self,
        object: CK_OBJECT_HANDLE,
        mut wanted: [Wanted<'_>; N],
    ) -> (Result, [CK_ULONG; N]) {
        let (r, returned) = self
            .module
            .calls
            .attributes(self.handle, object, &mut wanted);
        let (r, checked) = checked_sizes(r, &returned, &wanted);
        let mut sizes = [CK_UNAVAILABLE_INFORMATION; N];
        sizes
            .iter_mut()
            .zip(checked)
            .for_each(|(size, checked)| *size = checked);
        (r, sizes)
    }

    /// The value of an attribute that has this size.
    pub fn attribute(
        &self,
        object: CK_OBJECT_HANDLE,
        kind: CK_ULONG,
        size: CK_ULONG,
    ) -> Result<Erased> {
        let size = usize::try_from(size)
            .ok()
            .filter(|n| *n <= MAX_VALUE)
            .ok_or(Error(CKR_HOST_MEMORY))?;
        let mut buffer = Erased::from(vec![0; size]);
        let (r, [read]) = self.attribute_values(object, [(kind, Some(&mut buffer))]);
        r?;
        match usize::try_from(read) {
            Ok(n) if n == size => Ok(buffer),
            Ok(n) if n < size => Ok(Erased::from(buffer[..n].to_vec())),
            // It has none any more.
            _ => Err(Error(CKR_ATTRIBUTE_TYPE_INVALID)),
        }
    }

    /// Calls the function for each object with these attributes until it returns false.
    pub fn find<E>(
        &self,
        attributes: &[Attribute],
        mut f: impl FnMut(CK_OBJECT_HANDLE) -> std::result::Result<bool, E>,
    ) -> std::result::Result<(), FindError<E>> {
        let calls = &self.module.calls;
        calls
            .find_init(self.handle, attributes)
            .map_err(FindError::Init)?;
        let r = (0..MAX_OBJECTS)
            .find_map(|_| match calls.find_next(self.handle) {
                Ok(Some(object)) => match f(object) {
                    Ok(true) => None,
                    Ok(false) => Some(Ok(())),
                    Err(e) => Some(Err(FindError::Other(e))),
                },
                Ok(None) => Some(Ok(())),
                Err(e) => Some(Err(FindError::Next(e))),
            })
            .unwrap_or(Err(FindError::Next(Error(CKR_GENERAL_ERROR))));
        let ended = calls.find_final(self.handle).map_err(FindError::Final);
        r.and(ended)
    }

    pub fn decrypt_init(&self, mechanism: &Mechanism<'_>, key: CK_OBJECT_HANDLE) -> Result {
        self.module.calls.decrypt_init(self.handle, mechanism, key)
    }

    pub fn decrypt(&self, data: &[u8]) -> Result<Erased> {
        let mut size = data.len();
        // Once more if the module wants more room.
        for last in [false, true] {
            let mut buffer = Erased::from(vec![0; size]);
            let (r, n) = self.module.calls.decrypt(self.handle, data, &mut buffer);
            let n = usize::try_from(n).unwrap_or(usize::MAX);
            match r {
                Ok(()) if n <= buffer.len() => return Ok(Erased::from(buffer[..n].to_vec())),
                Err(Error(CKR_BUFFER_TOO_SMALL)) if !last && n <= MAX_VALUE => size = n,
                Ok(()) => {
                    log_debug!(
                        "Module {} returned {n} bytes, more than {size}.",
                        self.module.name()
                    );
                    return Err(Error(CKR_GENERAL_ERROR));
                }
                Err(e) => return Err(e),
            }
        }
        Err(Error(CKR_BUFFER_TOO_SMALL))
    }

    pub fn derive_key(
        &self,
        mechanism: &Mechanism<'_>,
        key: CK_OBJECT_HANDLE,
        template: &[Attribute],
    ) -> Result<CK_OBJECT_HANDLE> {
        self.module
            .calls
            .derive_key(self.handle, mechanism, key, template)
    }

    pub fn random(&self, out: &mut [u8]) -> Result {
        self.module.calls.random(self.handle, out)
    }
}
