//! Finds and calls modules, from `pam_dynamic.c` and `pam_handlers.c`.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::os::unix::ffi::OsStrExt;
use std::ptr;
use std::sync::OnceLock;

use sd_basic::config::PAM_MODULES_IN_RUST;
use sd_basic::dlfcn_util::Library;
use sd_basic::log::{LOG_DEBUG, LOG_ERR};
use sd_basic::pam_util::*;

use crate::config::Kind;
use crate::dispatch::Choice;
use crate::handle::Handle;
use crate::modules::Builtin;

type ServiceFn = unsafe extern "C" fn(*mut PamHandle, c_int, c_int, *const *const c_char) -> c_int;

/// The functions for a kind of entry.
fn symbols(kind: Kind) -> &'static [&'static CStr] {
    match kind {
        Kind::Auth => &[c"pam_sm_authenticate", c"pam_sm_setcred"],
        Kind::Session => &[c"pam_sm_open_session", c"pam_sm_close_session"],
        Kind::Account => &[c"pam_sm_acct_mgmt"],
        Kind::Password => &[c"pam_sm_chauthtok"],
    }
}

/// From `dlopen()`.
struct Shared(*mut c_void);

impl Drop for Shared {
    fn drop(&mut self) {
        // SAFETY: open, and nothing of it is used any more: the data of modules is gone, and no function of them runs.
        unsafe { libc::dlclose(self.0) };
    }
}

/// `struct loaded_module`
pub(crate) enum Module {
    C(CLibrary),
    /// One that is linked in.
    Rust(&'static Builtin),
    /// What cannot be loaded has no functions.
    Faulty,
    /// One in C in a program without a C library, which has to leave the stack to another program: [`crate::Transaction::needs_c_library`].
    Foreign,
}

pub(crate) struct CLibrary(Shared);

fn dlerror() -> String {
    // SAFETY: returns NULL or a string that is valid until the next call.
    let e = unsafe { libc::dlerror() };
    if e.is_null() {
        return "(null)".to_owned();
    }
    // SAFETY: as above.
    unsafe { CStr::from_ptr(e) }.to_string_lossy().into_owned()
}

/// Modules in C get this program's functions only if it is linked as libpam.so.0, and nothing has loaded the real one. The functions of that one would
/// take our handle for theirs.
fn stands_in_for_libpam() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| {
        Library::open_loaded("libpam.so.0", LOG_DEBUG)
            .and_then(|l| l.symbol("pam_get_item", LOG_DEBUG))
            .is_ok_and(|p| p.cast_const() == crate::capi::pam_get_item as *const c_void)
    })
}

/// Whether there is a libpam among the shared libraries of this process. The program itself has no name there.
fn has_other_libpam() -> bool {
    unsafe extern "C" fn look(
        info: *mut libc::dl_phdr_info,
        _size: libc::size_t,
        _data: *mut c_void,
    ) -> c_int {
        // SAFETY: valid during the call.
        let name = unsafe { (*info).dlpi_name };
        if name.is_null() {
            return 0;
        }
        // SAFETY: a string that lives as long as the library is loaded.
        let name = unsafe { CStr::from_ptr(name) }.to_bytes();
        let file = name.rsplit(|c| *c == b'/').next().unwrap_or_default();
        c_int::from(file.starts_with(b"libpam.so"))
    }
    // SAFETY: the function only reads what it is given.
    unsafe { libc::dl_iterate_phdr(Some(look), ptr::null_mut()) != 0 }
}

impl CLibrary {
    fn open(path: &CStr) -> Result<Self, String> {
        if !stands_in_for_libpam() {
            return Err("this program does not take the place of libpam.so.0".to_owned());
        }
        // SAFETY: the administrator wants the code of this file to run.
        let library = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW) };
        if library.is_null() {
            return Err(dlerror());
        }
        let library = Shared(library);
        if has_other_libpam() {
            return Err("it brings a libpam.so.0 of its own".to_owned());
        }
        Ok(Self(library))
    }

    fn function(&self, symbol: &CStr) -> Option<ServiceFn> {
        // SAFETY: the handle is valid, and the name a string.
        let p = unsafe { libc::dlsym(self.0.0, symbol.as_ptr()) };
        // SAFETY: a function of this name has this type, see pam_modules.h.
        (!p.is_null()).then(|| unsafe { std::mem::transmute::<*mut c_void, ServiceFn>(p) })
    }
}

impl Module {
    /// `_pam_load_module()`. `silent` if it need not be installed.
    pub(crate) fn load(handle: &Handle, path: &[u8], silent: bool) -> Self {
        // The constant keeps modules out of a program that never asks for them.
        if (PAM_MODULES_IN_RUST || cfg!(test))
            && handle.directories.linked_in
            && let Some(b) = Builtin::find(handle, path)
        {
            return Self::Rust(b);
        }
        if cfg!(libc_in_rust) {
            return Self::Foreign;
        }
        let open = |path: &[u8]| {
            CString::new(path)
                .map_err(|e| e.to_string())
                .and_then(|p| CLibrary::open(&p))
        };
        let mut r = open(path);
        // For configurations from a time when a system for two architectures was new.
        let isa = path.windows(4).position(|w| w == b"$ISA");
        if r.is_err()
            && let Some(at) = isa
        {
            let library = handle.directories.modules.parent();
            let library = library.and_then(|d| d.file_name()).unwrap_or_default();
            let middle: [&[u8]; 3] = [b"../../", library.as_bytes(), b"/security"];
            r = open(&[&path[..at], &middle.concat(), &path[at + 4..]].concat());
        }
        match r {
            Ok(library) => Self::C(library),
            Err(error) => {
                if !silent {
                    let path = String::from_utf8_lossy(path);
                    handle.log(LOG_ERR, &format!("unable to dlopen({path}): {error}"));
                    handle.log(LOG_ERR, &format!("adding faulty module: {path}"));
                }
                Self::Faulty
            }
        }
    }

    /// Those that it should have for this kind of entry, but has not.
    pub(crate) fn missing(&self, kind: Kind) -> Vec<&'static str> {
        symbols(kind)
            .iter()
            .filter(|s| match self {
                Self::C(library) => library.function(s).is_none(),
                Self::Rust(b) => !b.has(s),
                Self::Faulty | Self::Foreign => false,
            })
            .filter_map(|s| s.to_str().ok())
            .collect()
    }

    /// `None` if it has no such function.
    pub(crate) fn call(
        &self,
        handle: &Handle,
        choice: Choice,
        flags: c_int,
        args: &[CString],
    ) -> Option<c_int> {
        let library = match self {
            Self::C(library) => library,
            Self::Rust(b) if b.has(choice.symbol()) => {
                return Some(b.call(handle, choice, flags, args));
            }
            Self::Rust(_) | Self::Faulty | Self::Foreign => return None,
        };
        let function = library.function(choice.symbol())?;
        let mut argv: Vec<*const c_char> = args.iter().map(|a| a.as_ptr()).collect();
        let argc = c_int::try_from(argv.len()).ok()?;
        argv.push(ptr::null());
        // SAFETY: the handle and the arguments outlive the call.
        Some(unsafe { function(handle.as_ptr(), flags, argc, argv.as_ptr()) })
    }
}
