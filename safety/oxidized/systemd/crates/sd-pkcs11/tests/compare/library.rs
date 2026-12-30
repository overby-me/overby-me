//! The functions of libp11-kit.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::{NonNull, null, null_mut};
use std::sync::OnceLock;

use sd_pkcs11::capi::*;

pub enum P11KitUri {}

macro_rules! functions {
    ($($name:ident: fn($($argument:ty),*) $(-> $result:ty)?;)*) => {
        pub struct P11Kit { $(pub $name: unsafe extern "C" fn($($argument),*) $(-> $result)?),* }

        fn load(handle: *mut c_void) -> P11Kit {
            P11Kit { $($name: {
                let name = CString::new(stringify!($name)).unwrap();
                // SAFETY: the handle is valid and the name a string.
                let f = NonNull::new(unsafe { libc::dlsym(handle, name.as_ptr()) }).unwrap();
                // SAFETY: as p11-kit.h and uri.h declare it.
                unsafe { std::mem::transmute::<NonNull<c_void>, unsafe extern "C" fn($($argument),*) $(-> $result)?>(f) }
            }),* }
        }
    };
}

type Functions = *mut CK_FUNCTION_LIST;

functions! {
    p11_kit_module_get_name: fn(Functions) -> *mut c_char;
    p11_kit_modules_finalize_and_release: fn(*mut Functions);
    p11_kit_modules_load_and_initialize: fn(c_int) -> *mut Functions;
    p11_kit_override_system_files: fn(*const c_char, *const c_char, *const c_char, *const c_char, *const c_char);
    p11_kit_strerror: fn(CK_RV) -> *const c_char;
    p11_kit_uri_format: fn(*mut P11KitUri, c_int, *mut *mut c_char) -> c_int;
    p11_kit_uri_free: fn(*mut P11KitUri);
    p11_kit_uri_get_attributes: fn(*mut P11KitUri, *mut CK_ULONG) -> *mut CK_ATTRIBUTE;
    p11_kit_uri_get_module_info: fn(*mut P11KitUri) -> *mut CK_INFO;
    p11_kit_uri_get_slot_info: fn(*mut P11KitUri) -> *mut CK_SLOT_INFO;
    p11_kit_uri_get_token_info: fn(*mut P11KitUri) -> *mut CK_TOKEN_INFO;
    p11_kit_uri_match_token_info: fn(*const P11KitUri, *const CK_TOKEN_INFO) -> c_int;
    p11_kit_uri_message: fn(c_int) -> *const c_char;
    p11_kit_uri_new: fn() -> *mut P11KitUri;
    p11_kit_uri_parse: fn(*const c_char, c_int, *mut P11KitUri) -> c_int;
}

pub fn library() -> &'static P11Kit {
    static LIBRARY: OnceLock<P11Kit> = OnceLock::new();
    LIBRARY.get_or_init(|| {
        let path = std::env::var("P11KIT_LIBRARY").expect("$P11KIT_LIBRARY is not set");
        let name = CString::new(path).unwrap();
        // SAFETY: the name is a string.
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW) };
        assert!(!handle.is_null(), "cannot load {name:?}");
        load(handle)
    })
}

fn text(s: *const c_char) -> String {
    // SAFETY: a constant string.
    unsafe { CStr::from_ptr(s) }.to_str().unwrap().to_owned()
}

pub fn strerror(rv: CK_RV) -> String {
    // SAFETY: any number is allowed.
    text(unsafe { (library().p11_kit_strerror)(rv) })
}

fn take(s: *mut c_char) -> String {
    let t = text(s);
    // SAFETY: the string is ours, and was copied.
    unsafe { libc::free(s.cast()) };
    t
}

pub struct CUri(*mut P11KitUri);

impl Drop for CUri {
    fn drop(&mut self) {
        // SAFETY: the URI is ours.
        unsafe { (library().p11_kit_uri_free)(self.0) }
    }
}

impl CUri {
    pub fn new() -> Self {
        // SAFETY: the function takes no arguments.
        Self(unsafe { (library().p11_kit_uri_new)() })
    }

    /// The error comes with its message.
    pub fn parse(s: &str, what: u32) -> Result<Self, String> {
        let uri = Self::new();
        let s = CString::new(s).unwrap();
        // SAFETY: the string and the URI are valid.
        let r = unsafe { (library().p11_kit_uri_parse)(s.as_ptr(), what as c_int, uri.0) };
        if r == 0 {
            return Ok(uri);
        }
        // SAFETY: any number is allowed.
        Err(text(unsafe { (library().p11_kit_uri_message)(r) }))
    }

    pub fn from_infos(info: &CK_INFO, slot: &CK_SLOT_INFO, token: &CK_TOKEN_INFO) -> [Self; 3] {
        let l = library();
        let uris = [(); 3].map(|()| Self::new());
        // SAFETY: the structures are part of the URI.
        unsafe { (l.p11_kit_uri_get_module_info)(uris[0].0).write(*info) };
        // SAFETY: as above.
        unsafe { (l.p11_kit_uri_get_slot_info)(uris[1].0).write(*slot) };
        // SAFETY: as above.
        unsafe { (l.p11_kit_uri_get_token_info)(uris[2].0).write(*token) };
        uris
    }

    pub fn format(&self, what: u32) -> String {
        let mut s = null_mut();
        // SAFETY: the URI is valid, and there is room for the result.
        let r = unsafe { (library().p11_kit_uri_format)(self.0, what as c_int, &raw mut s) };
        assert_eq!(r, 0);
        take(s)
    }

    pub fn matches_token(&self, info: &CK_TOKEN_INFO) -> bool {
        // SAFETY: both are valid.
        unsafe { (library().p11_kit_uri_match_token_info)(self.0, info) != 0 }
    }

    pub fn attributes(&self) -> Vec<(CK_ULONG, Vec<u8>)> {
        let mut n = 0;
        // SAFETY: the URI is valid, and there is room for the result.
        let p = unsafe { (library().p11_kit_uri_get_attributes)(self.0, &raw mut n) };
        (0..n as usize)
            .map(|i| {
                // SAFETY: the array has this size.
                let a = unsafe { &*p.add(i) };
                let n = a.ulValueLen as usize;
                let value = if n == 0 {
                    &[]
                } else {
                    // SAFETY: the value has this size.
                    unsafe { std::slice::from_raw_parts(a.pValue.cast::<u8>(), n) }
                };
                (a.kind, value.to_vec())
            })
            .collect()
    }
}

/// The modules of the configuration in a directory, which has the files as `Directories` in `configuration` says.
pub struct CModules {
    modules: *mut Functions,
    _paths: Vec<CString>,
}

impl Drop for CModules {
    fn drop(&mut self) {
        // SAFETY: the modules are ours.
        unsafe { (library().p11_kit_modules_finalize_and_release)(self.modules) }
    }
}

impl CModules {
    pub fn load(d: &sd_pkcs11::Directories) -> Option<Self> {
        let paths: Vec<_> = [
            d.system.join("pkcs11.conf"),
            d.user.join("pkcs11.conf"),
            d.package_modules.clone(),
            d.system.join("modules"),
            d.user.join("modules"),
        ]
        .iter()
        .map(|p| CString::new(p.to_str().unwrap()).unwrap())
        .collect();
        let p = |i: usize| paths[i].as_ptr();
        // SAFETY: the library keeps the pointers, but only uses them in the next call.
        unsafe { (library().p11_kit_override_system_files)(p(0), p(1), p(2), p(3), p(4)) };
        // SAFETY: the function takes no pointers.
        let modules = unsafe { (library().p11_kit_modules_load_and_initialize)(0) };
        (!modules.is_null()).then(|| Self {
            modules,
            _paths: paths,
        })
    }

    pub fn modules(&self) -> Vec<CModule<'_>> {
        (0..)
            // SAFETY: the array ends with NULL, which is where this ends.
            .map(|i| unsafe { *self.modules.add(i) })
            .take_while(|p| !p.is_null())
            .map(|p| CModule {
                functions: p,
                _modules: self,
            })
            .collect()
    }
}

pub struct CModule<'a> {
    functions: Functions,
    _modules: &'a CModules,
}

impl CModule<'_> {
    pub fn name(&self) -> String {
        // SAFETY: the module is valid.
        take(unsafe { (library().p11_kit_module_get_name)(self.functions) })
    }

    pub fn functions(&self) -> &CK_FUNCTION_LIST {
        // SAFETY: the module is valid.
        unsafe { &*self.functions }
    }

    pub fn open_session(&self, slot: CK_SLOT_ID) -> Result<CK_SESSION_HANDLE, CK_RV> {
        let mut session = 0;
        let f = self.functions().C_OpenSession.unwrap();
        // SAFETY: there is room for the result.
        match unsafe {
            f(
                slot,
                CKF_SERIAL_SESSION,
                null_mut(),
                null(),
                &raw mut session,
            )
        } {
            0 => Ok(session),
            rv => Err(rv),
        }
    }

    pub fn slots(&self) -> Result<Vec<CK_SLOT_ID>, CK_RV> {
        let f = self.functions().C_GetSlotList.unwrap();
        let mut n = 0;
        // SAFETY: there is room for the number.
        let rv = unsafe { f(0, null_mut(), &raw mut n) };
        if rv != 0 || n == 0 {
            return if rv == 0 { Ok(Vec::new()) } else { Err(rv) };
        }
        let mut slots = vec![0; n as usize];
        // SAFETY: there is room for as many.
        match unsafe { f(0, slots.as_mut_ptr(), &raw mut n) } {
            0 => {
                slots.truncate(n as usize);
                Ok(slots)
            }
            rv => Err(rv),
        }
    }
}
