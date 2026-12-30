//! A module that is loaded into this process: of the program that needs it, or of systemd-driver-host. What it returns is checked, so that a mistake
//! of a module, or a token with strange contents, is an error and no more than that.

use std::any::Any;
use std::ffi::{CStr, c_uchar, c_void};
use std::mem::MaybeUninit;
use std::ptr::{NonNull, null, null_mut};

use crate::capi::*;
use crate::module::{Calls, Mechanism, Wanted};
use crate::uri::Attribute;
use crate::{Error, Result};

/// The locks that a module may use if it has none of its own.
mod mutex {
    use std::ffi::c_void;

    use crate::capi::{CK_RV, CKR_ARGUMENTS_BAD, CKR_MUTEX_BAD, CKR_OK};

    type Mutex = libc::pthread_mutex_t;

    pub unsafe extern "C" fn create(result: *mut *mut c_void) -> CK_RV {
        if result.is_null() {
            return CKR_ARGUMENTS_BAD;
        }
        let mutex: *mut Mutex = Box::into_raw(Box::new(libc::PTHREAD_MUTEX_INITIALIZER));
        // SAFETY: the module gives a place for the result.
        unsafe { result.write(mutex.cast()) };
        CKR_OK
    }

    pub unsafe extern "C" fn destroy(mutex: *mut c_void) -> CK_RV {
        let mutex = mutex.cast::<Mutex>();
        if mutex.is_null() {
            return CKR_MUTEX_BAD;
        }
        // SAFETY: the module gives back what it got from create().
        unsafe { libc::pthread_mutex_destroy(mutex) };
        // SAFETY: as above, and nobody uses it any more.
        drop(unsafe { Box::from_raw(mutex) });
        CKR_OK
    }

    pub unsafe extern "C" fn lock(mutex: *mut c_void) -> CK_RV {
        if mutex.is_null() {
            return CKR_MUTEX_BAD;
        }
        // SAFETY: as above.
        unsafe { libc::pthread_mutex_lock(mutex.cast()) };
        CKR_OK
    }

    pub unsafe extern "C" fn unlock(mutex: *mut c_void) -> CK_RV {
        if mutex.is_null() {
            return CKR_MUTEX_BAD;
        }
        // SAFETY: as above.
        unsafe { libc::pthread_mutex_unlock(mutex.cast()) };
        CKR_OK
    }
}

pub struct Library {
    functions: NonNull<CK_FUNCTION_LIST>,
    /// The functions are gone without it.
    _owner: Box<dyn Any>,
}

/// A function that the module does not have is an error, not a crash.
macro_rules! call {
    ($library:expr, $function:ident, $($argument:expr),* $(,)?) => {
        Error::check(match $library.functions().$function {
            // SAFETY: as PKCS#11 says: pointers to structures, or to buffers whose sizes come with them, which are valid during the call.
            Some(f) => unsafe { f($($argument),*) },
            None => CKR_FUNCTION_NOT_SUPPORTED,
        })
    };
}

fn attribute(a: &Attribute) -> CK_ATTRIBUTE {
    CK_ATTRIBUTE {
        kind: a.kind,
        pValue: a.value.as_ptr().cast_mut().cast(),
        ulValueLen: a.value.len() as CK_ULONG,
    }
}

/// The pointer is only valid as long as the function runs.
fn with_mechanism<T>(m: &Mechanism<'_>, f: impl FnOnce(*mut CK_MECHANISM) -> T) -> T {
    let with = |mechanism, parameter: *mut c_void, size: usize| {
        let mut m = CK_MECHANISM {
            mechanism,
            pParameter: parameter,
            ulParameterLen: size as CK_ULONG,
        };
        f(&raw mut m)
    };
    match *m {
        Mechanism::RsaPkcs => with(CKM_RSA_PKCS, null_mut(), 0),
        Mechanism::RsaPkcsOaep { hash, mgf } => {
            let mut params = CK_RSA_PKCS_OAEP_PARAMS {
                hashAlg: hash,
                mgf,
                source: CKZ_DATA_SPECIFIED,
                pSourceData: null_mut(),
                ulSourceDataLen: 0,
            };
            let size = size_of_val(&params);
            with(CKM_RSA_PKCS_OAEP, (&raw mut params).cast(), size)
        }
        Mechanism::Ecdh1Derive { public_data } => {
            let mut params = CK_ECDH1_DERIVE_PARAMS {
                kdf: CKD_NULL,
                ulSharedDataLen: 0,
                pSharedData: null_mut(),
                ulPublicDataLen: public_data.len() as CK_ULONG,
                pPublicData: public_data.as_ptr().cast_mut(),
            };
            let size = size_of_val(&params);
            with(CKM_ECDH1_DERIVE, (&raw mut params).cast(), size)
        }
    }
}

impl Library {
    /// # Safety
    ///
    /// The pointer is what `C_GetFunctionList()` of a module has returned, and is valid as long as its owner is there.
    pub unsafe fn new(functions: NonNull<c_void>, owner: Box<dyn Any>) -> Self {
        Self {
            functions: functions.cast(),
            _owner: owner,
        }
    }

    #[cfg(not(driver_host))]
    pub(crate) fn open(path: &std::path::Path, server_address: Option<&CStr>) -> Result<Self> {
        let strerror = |rv| Error(rv).to_string();
        let driver = sd_driver_loader::pkcs11::Driver::open(path, server_address, strerror)
            .map_err(Error)?;
        // SAFETY: that is what the driver has, and it owns them.
        Ok(unsafe { Self::new(driver.functions(), Box::new(driver)) })
    }

    /// Two files may be the same module.
    #[cfg(not(driver_host))]
    pub(crate) fn is_same(&self, other: &Self) -> bool {
        self.functions == other.functions
    }

    fn functions(&self) -> &CK_FUNCTION_LIST {
        // SAFETY: it belongs to the module, which stays loaded as long as this structure is there.
        unsafe { self.functions.as_ref() }
    }

    fn get<T>(f: impl FnOnce(*mut T) -> Result) -> Result<T> {
        let mut t = MaybeUninit::zeroed();
        f(t.as_mut_ptr())?;
        // SAFETY: the structures of PKCS#11 are plain data, which zeroes are valid for.
        Ok(unsafe { t.assume_init() })
    }
}

impl Calls for Library {
    fn initialize(&self, reserved: Option<&CStr>) -> Result {
        let mut arguments = CK_C_INITIALIZE_ARGS {
            CreateMutex: Some(mutex::create),
            DestroyMutex: Some(mutex::destroy),
            LockMutex: Some(mutex::lock),
            UnlockMutex: Some(mutex::unlock),
            flags: CKF_OS_LOCKING_OK,
            pReserved: reserved.map_or(null_mut(), |r| r.as_ptr().cast_mut().cast()),
        };
        call!(self, C_Initialize, (&raw mut arguments).cast())
    }

    fn initialize_unmanaged(&self) -> Result {
        call!(self, C_Initialize, null_mut())
    }

    fn finalize(&self) -> Result {
        call!(self, C_Finalize, null_mut())
    }

    fn info(&self) -> Result<CK_INFO> {
        Self::get(|info| call!(self, C_GetInfo, info))
    }

    fn slot_count(&self) -> Result<CK_ULONG> {
        Self::get(|n| call!(self, C_GetSlotList, 0, null_mut(), n))
    }

    fn slots(&self, slots: &mut [CK_SLOT_ID]) -> Result<CK_ULONG> {
        let mut n = slots.len() as CK_ULONG;
        call!(self, C_GetSlotList, 0, slots.as_mut_ptr(), &raw mut n)?;
        Ok(n)
    }

    fn slot_info(&self, slot: CK_SLOT_ID) -> Result<CK_SLOT_INFO> {
        Self::get(|info| call!(self, C_GetSlotInfo, slot, info))
    }

    fn token_info(&self, slot: CK_SLOT_ID) -> Result<CK_TOKEN_INFO> {
        Self::get(|info| call!(self, C_GetTokenInfo, slot, info))
    }

    fn mechanism_info(&self, slot: CK_SLOT_ID, mechanism: CK_ULONG) -> Result<CK_MECHANISM_INFO> {
        Self::get(|info| call!(self, C_GetMechanismInfo, slot, mechanism, info))
    }

    fn open_session(&self, slot: CK_SLOT_ID, flags: CK_ULONG) -> Result<CK_SESSION_HANDLE> {
        // Nobody wants to be notified, so there is no function and no argument for it.
        Self::get(|s| call!(self, C_OpenSession, slot, flags, null_mut(), null(), s))
    }

    fn close_session(&self, session: CK_SESSION_HANDLE) -> Result {
        call!(self, C_CloseSession, session)
    }

    fn session_info(&self, session: CK_SESSION_HANDLE) -> Result<CK_SESSION_INFO> {
        Self::get(|info| call!(self, C_GetSessionInfo, session, info))
    }

    fn login(&self, session: CK_SESSION_HANDLE, user: CK_ULONG, pin: Option<&[u8]>) -> Result {
        let (p, size) = pin.map_or((null(), 0), |pin| (pin.as_ptr(), pin.len()));
        call!(self, C_Login, session, user, p.cast_mut(), size as CK_ULONG)
    }

    fn destroy_object(&self, session: CK_SESSION_HANDLE, object: CK_OBJECT_HANDLE) -> Result {
        call!(self, C_DestroyObject, session, object)
    }

    fn attributes(
        &self,
        session: CK_SESSION_HANDLE,
        object: CK_OBJECT_HANDLE,
        wanted: &mut [Wanted<'_>],
    ) -> (Result, Vec<CK_ULONG>) {
        let mut attributes: Vec<_> = wanted
            .iter_mut()
            .map(|(kind, buffer)| match buffer {
                Some(b) => CK_ATTRIBUTE {
                    kind: *kind,
                    pValue: b.as_mut_ptr().cast(),
                    ulValueLen: b.len() as CK_ULONG,
                },
                None => CK_ATTRIBUTE {
                    kind: *kind,
                    pValue: null_mut(),
                    ulValueLen: 0,
                },
            })
            .collect();
        let r = call!(
            self,
            C_GetAttributeValue,
            session,
            object,
            attributes.as_mut_ptr(),
            attributes.len() as CK_ULONG
        );
        (r, attributes.iter().map(|a| a.ulValueLen).collect())
    }

    fn find_init(&self, session: CK_SESSION_HANDLE, attributes: &[Attribute]) -> Result {
        let mut attributes: Vec<_> = attributes.iter().map(attribute).collect();
        let n = attributes.len() as CK_ULONG;
        call!(self, C_FindObjectsInit, session, attributes.as_mut_ptr(), n)
    }

    fn find_next(&self, session: CK_SESSION_HANDLE) -> Result<Option<CK_OBJECT_HANDLE>> {
        let (mut object, mut n) = (0, 0);
        call!(self, C_FindObjects, session, &raw mut object, 1, &raw mut n)?;
        Ok((n != 0).then_some(object))
    }

    fn find_final(&self, session: CK_SESSION_HANDLE) -> Result {
        call!(self, C_FindObjectsFinal, session)
    }

    fn decrypt_init(
        &self,
        session: CK_SESSION_HANDLE,
        mechanism: &Mechanism<'_>,
        key: CK_OBJECT_HANDLE,
    ) -> Result {
        with_mechanism(mechanism, |m| call!(self, C_DecryptInit, session, m, key))
    }

    fn decrypt(
        &self,
        session: CK_SESSION_HANDLE,
        data: &[u8],
        out: &mut [u8],
    ) -> (Result, CK_ULONG) {
        let mut size = out.len() as CK_ULONG;
        let data: (*mut c_uchar, CK_ULONG) = (data.as_ptr().cast_mut(), data.len() as CK_ULONG);
        let r = call!(
            self,
            C_Decrypt,
            session,
            data.0,
            data.1,
            out.as_mut_ptr(),
            &raw mut size
        );
        (r, size)
    }

    fn derive_key(
        &self,
        session: CK_SESSION_HANDLE,
        mechanism: &Mechanism<'_>,
        key: CK_OBJECT_HANDLE,
        template: &[Attribute],
    ) -> Result<CK_OBJECT_HANDLE> {
        let mut template: Vec<_> = template.iter().map(attribute).collect();
        let n = template.len() as CK_ULONG;
        let template = template.as_mut_ptr();
        with_mechanism(mechanism, |m| {
            Self::get(|o| call!(self, C_DeriveKey, session, m, key, template, n, o))
        })
    }

    fn random(&self, session: CK_SESSION_HANDLE, out: &mut [u8]) -> Result {
        let n = out.len() as CK_ULONG;
        call!(self, C_GenerateRandom, session, out.as_mut_ptr(), n)
    }
}
