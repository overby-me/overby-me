//! `libtss2-tcti-*.so`, of the TSS or of anybody else: what `Tss2_TctiLdr_Initialize()` does.

use std::ffi::{CStr, c_char, c_void};

use sd_basic::dlfcn_util::Library;
use sd_basic::errno::strerror;
use sd_basic::log::LOG_DEBUG;
use sd_basic::memory_util::Erased;
use sd_basic::{log_debug, log_debug_errno_field};
use sd_driver::tcti::{OpenError, RC_NOT_IMPLEMENTED, Transport};

/// `TSS2_MAX_RESPONSE_SIZE`
const MAX_RESPONSE_SIZE: usize = 4096;

/// `TSS2_TCTI_INFO` of tss2_tcti.h
#[repr(C)]
struct Info {
    version: u32,
    name: *const c_char,
    description: *const c_char,
    config_help: *const c_char,
    init: Option<unsafe extern "C" fn(*mut Common, *mut usize, *const c_char) -> u32>,
}

/// `TSS2_TCTI_CONTEXT_COMMON_V1`, how the context of every module begins
#[repr(C)]
struct Common {
    magic: u64,
    version: u32,
    transmit: Option<unsafe extern "C" fn(*mut Common, usize, *const u8) -> u32>,
    receive: Option<unsafe extern "C" fn(*mut Common, *mut usize, *mut u8, i32) -> u32>,
    finalize: Option<unsafe extern "C" fn(*mut Common)>,
    cancel: Option<unsafe extern "C" fn(*mut Common) -> u32>,
    get_poll_handles: Option<unsafe extern "C" fn(*mut Common, *mut c_void, *mut usize) -> u32>,
    set_locality: Option<unsafe extern "C" fn(*mut Common, u8) -> u32>,
}

fn check(rc: u32) -> Result<(), u32> {
    if rc == 0 { Ok(()) } else { Err(rc) }
}

pub struct Module {
    /// As large as the module wants it, and aligned for everything.
    context: Vec<u128>,
}

impl Module {
    pub fn open(file: &str, param: Option<&CStr>) -> Result<Self, OpenError> {
        const SYMBOL: &str = "Tss2_Tcti_Info";
        let library = Library::open(file).map_err(|(e, error)| {
            let error = error.unwrap_or_else(|| strerror(e));
            log_debug_errno_field!(e, "Failed to load {file}: {error}");
            OpenError::NoModule
        })?;
        log_debug!("Loaded '{file}' via dlopen()");
        let info = library
            .symbol(SYMBOL, LOG_DEBUG)
            .map_err(|_e| OpenError::BadModule)?;
        // SAFETY: this is the type of the function with this name.
        let info: unsafe extern "C" fn() -> *const Info = unsafe { std::mem::transmute(info) };
        // SAFETY: it takes nothing.
        let info = unsafe { info() };
        // SAFETY: NULL, or a structure in the module, which stays loaded.
        let Some(info) = (unsafe { info.as_ref() }) else {
            log_debug!("Unable to get TCTI info data.");
            return Err(OpenError::BadModule);
        };
        // SAFETY: what the module says about itself.
        unsafe { Self::new(info, param) }
    }

    /// # Safety
    ///
    /// The strings are valid or NULL, and the functions are like tss2_tcti.h says.
    unsafe fn new(info: &Info, param: Option<&CStr>) -> Result<Self, OpenError> {
        let text = |s: *const c_char| {
            // SAFETY: NULL or a string in the module.
            (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) }.to_string_lossy())
        };
        log_debug!(
            "Loaded TCTI module '{}' ({}) [Version {}]",
            text(info.name).unwrap_or_default(),
            text(info.description).unwrap_or_default(),
            info.version
        );
        let init = info.init.ok_or(OpenError::BadModule)?;
        let check = |rc| check(rc).map_err(OpenError::Failed);

        let mut size = 0;
        // SAFETY: without a context the module only says how large it has to be.
        check(unsafe { init(std::ptr::null_mut(), &raw mut size, std::ptr::null()) })?;
        let units = size.max(size_of::<Common>()).div_ceil(size_of::<u128>());
        let mut context = vec![0u128; units];
        let param = param.map_or(std::ptr::null(), CStr::as_ptr);
        // SAFETY: a context of this size, full of zeros, and a string or NULL.
        check(unsafe { init(context.as_mut_ptr().cast(), &raw mut size, param) })?;
        Ok(Self { context })
    }

    fn context(&mut self) -> *mut Common {
        self.context.as_mut_ptr().cast()
    }

    fn common(&self) -> &Common {
        // SAFETY: open() has made it, it is large enough, and init() of the module has filled it in.
        unsafe { &*self.context.as_ptr().cast() }
    }
}

impl Drop for Module {
    fn drop(&mut self) {
        if let Some(finalize) = self.common().finalize {
            // SAFETY: a context that was initialized, and is not used after this.
            unsafe { finalize(self.context()) };
        }
    }
}

impl Transport for Module {
    fn transmit(&mut self, command: &[u8]) -> Result<(), u32> {
        let transmit = self.common().transmit.ok_or(RC_NOT_IMPLEMENTED)?;
        // SAFETY: the context, and a command of this size.
        check(unsafe { transmit(self.context(), command.len(), command.as_ptr()) })
    }

    fn receive(&mut self, timeout: i32) -> Result<Erased, u32> {
        let receive = self.common().receive.ok_or(RC_NOT_IMPLEMENTED)?;
        let mut response = Erased::from(vec![0; MAX_RESPONSE_SIZE]);
        let mut size = response.len();
        // SAFETY: the context, and a buffer of this size.
        check(unsafe {
            receive(
                self.context(),
                &raw mut size,
                response.as_mut_ptr(),
                timeout,
            )
        })?;
        // Whatever it says, there was no more room.
        let response = &response[..size.min(MAX_RESPONSE_SIZE)];
        Ok(Erased::from(response.to_vec()))
    }

    fn cancel(&mut self) -> Result<(), u32> {
        let cancel = self.common().cancel.ok_or(RC_NOT_IMPLEMENTED)?;
        // SAFETY: the context.
        check(unsafe { cancel(self.context()) })
    }

    fn set_locality(&mut self, locality: u8) -> Result<(), u32> {
        let set = self.common().set_locality.ok_or(RC_NOT_IMPLEMENTED)?;
        // SAFETY: the context.
        check(unsafe { set(self.context(), locality) })
    }
}

#[cfg(test)]
#[path = "tests/tcti.rs"]
mod tests;
