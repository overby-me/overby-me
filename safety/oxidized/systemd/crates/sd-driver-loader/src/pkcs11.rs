//! `dlopen_and_get_function_list()` in p11-kit's `modules.c`, under the license in `../sd-pkcs11/src/LICENSE`.

#![allow(non_camel_case_types, non_snake_case, clippy::upper_case_acronyms)]

use std::ffi::{CStr, CString, c_char, c_ulong, c_void};
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{NonNull, null_mut};

use sd_basic::dlfcn_util::dlopen_blocked;
use sd_basic::log_debug;

/// Number of an error, which `sd-pkcs11` has the texts for
pub type CK_RV = c_ulong;

const CKR_GENERAL_ERROR: CK_RV = 5;
const CKR_FUNCTION_FAILED: CK_RV = 6;
const CKR_FUNCTION_NOT_SUPPORTED: CK_RV = 0x54;

#[repr(C)]
struct CK_INTERFACE {
    pInterfaceName: *const c_char,
    pFunctionList: *mut c_void,
    flags: c_ulong,
}

type C_GetFunctionList = unsafe extern "C" fn(*mut *mut c_void) -> CK_RV;
type C_GetInterface =
    unsafe extern "C" fn(*const c_char, *mut c_void, *mut *mut CK_INTERFACE, c_ulong) -> CK_RV;

/// What `dlopen()` returned, and is closed at the end.
struct Handle(NonNull<c_void>);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is ours, and all that comes from it is gone.
        unsafe { libc::dlclose(self.0.as_ptr()) };
    }
}

fn dlerror() -> String {
    // SAFETY: it takes nothing, and its state belongs to this thread.
    let e = unsafe { libc::dlerror() };
    if e.is_null() {
        return String::new();
    }
    // SAFETY: a string that is valid until the next call of such a function in this thread.
    unsafe { CStr::from_ptr(e) }.to_string_lossy().into_owned()
}

impl Handle {
    fn open(path: &Path) -> Result<Self, CK_RV> {
        let failed = |e: &str| {
            log_debug!("couldn't load module: {}: {e}", path.display());
            CKR_GENERAL_ERROR
        };
        if dlopen_blocked() {
            return Err(failed("loading further dlopen() modules has been blocked"));
        }
        let name = CString::new(path.as_os_str().as_bytes())
            .map_err(|_has_nul| failed("not a valid path"))?;
        // SAFETY: the name is a string. The administrator wants the constructors of this library to run.
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_LOCAL | libc::RTLD_NOW) };
        NonNull::new(handle)
            .map(Self)
            .ok_or_else(|| failed(&dlerror()))
    }

    /// A symbol of the library, or of one that it is linked against.
    fn symbol(&self, name: &CStr) -> Option<NonNull<c_void>> {
        // SAFETY: the handle is valid and the name a string.
        NonNull::new(unsafe { libc::dlsym(self.0.as_ptr(), name.as_ptr()) })
    }

    /// Whether the function is that of libp11-kit, which a module may be linked against. It is the way to all modules at once and not to this
    /// one.
    fn is_of_p11_kit(&self, function: NonNull<c_void>) -> bool {
        let library = |address: NonNull<c_void>| {
            let mut info = MaybeUninit::<libc::Dl_info>::zeroed();
            // SAFETY: any address is allowed, and there is room for the result.
            let r = unsafe { libc::dladdr(address.as_ptr(), info.as_mut_ptr()) };
            // SAFETY: the structure is plain data, which zeroes are valid for.
            (r != 0).then(|| unsafe { info.assume_init() }.dli_fbase)
        };
        self.symbol(c"p11_kit_modules_load_and_initialize")
            .is_some_and(|kit| library(kit).is_some() && library(kit) == library(function))
    }
}

/// `struct p11_client_function_list`, of p11-kit-client.so
#[repr(C)]
struct ClientInterface {
    /// `CK_VERSION`
    version: [u8; 2],
    set_server_address: Option<unsafe extern "C" fn(*const c_char)>,
}

/// A module of version 3 has several lists of functions, others have one.
fn function_list(
    handle: &Handle,
    path: &Path,
    server_address: Option<&CStr>,
    strerror: fn(CK_RV) -> String,
) -> Result<NonNull<c_void>, CK_RV> {
    let failed = |function: &str, rv: CK_RV| {
        log_debug!(
            "call to {function} failed in module: {}: {}",
            path.display(),
            strerror(rv)
        );
        rv
    };
    let check = |rv| if rv == 0 { Ok(()) } else { Err(rv) };
    let interface = |get: C_GetInterface, name: &CStr| {
        let mut interface = null_mut::<CK_INTERFACE>();
        // SAFETY: the name is a string that is only read, any version will do, and there is room for the result.
        check(unsafe { get(name.as_ptr(), null_mut(), &raw mut interface, 0) })?;
        // SAFETY: it is NULL, or belongs to the module, which stays loaded.
        let interface = unsafe { interface.as_ref() }.ok_or(CKR_GENERAL_ERROR)?;
        NonNull::new(interface.pFunctionList).ok_or(CKR_GENERAL_ERROR)
    };

    if let Some(get) = handle
        .symbol(c"C_GetInterface")
        .filter(|f| !handle.is_of_p11_kit(*f))
    {
        // SAFETY: a function of this name has this type.
        let get = unsafe { std::mem::transmute::<NonNull<c_void>, C_GetInterface>(get) };
        if let Some(address) = server_address
            && let Ok(client) = interface(get, c"Vendor p11-kit client")
        {
            // SAFETY: that is what the interface of this name consists of.
            let client = unsafe { client.cast::<ClientInterface>().as_ref() };
            if let Some(set) = client.set_server_address {
                // SAFETY: the address is a string that the module copies.
                unsafe { set(address.as_ptr()) };
            }
        }
        match interface(get, c"PKCS 11") {
            Err(CKR_FUNCTION_NOT_SUPPORTED) => {}
            r => return r.map_err(|e| failed("C_GetInterface", e)),
        }
    }

    let get = handle.symbol(c"C_GetFunctionList").ok_or_else(|| {
        log_debug!(
            "couldn't find C_GetFunctionList entry point in module: {}: {}",
            path.display(),
            dlerror()
        );
        CKR_GENERAL_ERROR
    })?;
    if handle.is_of_p11_kit(get) {
        log_debug!("refusing to load the p11-kit-proxy.so module as a registered module");
        return Err(CKR_FUNCTION_FAILED);
    }
    // SAFETY: a function of this name has this type.
    let get = unsafe { std::mem::transmute::<NonNull<c_void>, C_GetFunctionList>(get) };
    let mut functions = null_mut();
    // SAFETY: there is room for the result.
    check(unsafe { get(&raw mut functions) })
        .and_then(|()| NonNull::new(functions).ok_or(CKR_GENERAL_ERROR))
        .map_err(|e| failed("C_GetFunctionList", e))
}

pub struct Driver {
    functions: NonNull<c_void>,
    _handle: Handle,
}

impl Driver {
    pub fn open(
        path: &Path,
        server_address: Option<&CStr>,
        strerror: fn(CK_RV) -> String,
    ) -> Result<Self, CK_RV> {
        let handle = Handle::open(path)?;
        let functions = function_list(&handle, path, server_address, strerror)?;
        log_debug!("opened module: {}", path.display());
        Ok(Self {
            functions,
            _handle: handle,
        })
    }

    /// Its `CK_FUNCTION_LIST`, which is there as long as this structure is.
    pub fn functions(&self) -> NonNull<c_void> {
        self.functions
    }
}
