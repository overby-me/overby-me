//! `libp11-kit.so.0` for p11-kit's own tests, see `tests/upstream.rs`: `uri.h`, and what `p11-kit.h` has about modules that are configured. What
//! systemd does not need is not here, so a test that wants it ends with an undefined symbol. Never installed.
//!
//! `$P11_KIT_TEST_FIXTURES` has the files that p11-kit's build for tests has compiled in, and `$P11_KIT_TEST_MODULES` the modules.

#![allow(clippy::missing_safety_doc, non_snake_case)]

use std::ffi::{CStr, CString, c_char, c_int, c_uchar, c_void};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::ptr::{NonNull, null, null_mut};
use std::sync::{Mutex, MutexGuard, PoisonError};

use sd_pkcs11::capi::*;
use sd_pkcs11::{Attribute, Calls, Directories, Error, For, Mechanism, Modules, Uri, UriError};

const CKR_CRYPTOKI_NOT_INITIALIZED: CK_RV = 0x190;

/// `None` for NULL.
///
/// # Safety
///
/// Otherwise it is a string.
unsafe fn bytes<'a>(s: *const c_char) -> Option<&'a [u8]> {
    // SAFETY: up to the caller.
    (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) }.to_bytes())
}

/// For free() of the caller.
fn allocate(s: &[u8]) -> *mut c_char {
    let s = CString::new(s).unwrap();
    // SAFETY: a string.
    unsafe { libc::strdup(s.as_ptr()) }
}

// uri.h

/// `P11KitUri`. The structures are the caller's to change, and count when it is written or compared.
pub struct CUri {
    uri: Uri,
    module: CK_INFO,
    slot: CK_SLOT_INFO,
    token: CK_TOKEN_INFO,
    attributes: Vec<CK_ATTRIBUTE>,
    strings: Vec<CString>,
}

/// # Safety
///
/// The type is plain data.
unsafe fn zeroed<T>() -> T {
    // SAFETY: up to the caller.
    unsafe { std::mem::zeroed() }
}

impl CUri {
    fn new(uri: Uri) -> Self {
        // SAFETY: they are plain data.
        let (mut module, mut slot, mut token) = unsafe {
            (
                zeroed::<CK_INFO>(),
                zeroed::<CK_SLOT_INFO>(),
                zeroed::<CK_TOKEN_INFO>(),
            )
        };
        module.libraryDescription = uri.library_description;
        module.manufacturerID = uri.library_manufacturer;
        module.libraryVersion = uri.library_version;
        slot.slotDescription = uri.slot_description;
        slot.manufacturerID = uri.slot_manufacturer;
        token.label = uri.label;
        token.manufacturerID = uri.manufacturer;
        token.model = uri.model;
        token.serialNumber = uri.serial;
        Self {
            uri,
            module,
            slot,
            token,
            attributes: Vec::new(),
            strings: Vec::new(),
        }
    }

    fn uri(&self) -> Uri {
        Uri {
            library_description: self.module.libraryDescription,
            library_manufacturer: self.module.manufacturerID,
            library_version: self.module.libraryVersion,
            slot_description: self.slot.slotDescription,
            slot_manufacturer: self.slot.manufacturerID,
            label: self.token.label,
            manufacturer: self.token.manufacturerID,
            model: self.token.model,
            serial: self.token.serialNumber,
            ..self.uri.clone()
        }
    }

    fn string(&mut self, s: Option<Vec<u8>>) -> *const c_char {
        let Some(s) = s else { return null() };
        self.strings.push(CString::new(s).unwrap());
        self.strings.last().unwrap().as_ptr()
    }

    fn update_attributes(&mut self) {
        let attribute = |a: &Attribute| CK_ATTRIBUTE {
            kind: a.kind,
            pValue: a.value.as_ptr().cast_mut().cast(),
            ulValueLen: a.value.len() as CK_ULONG,
        };
        self.attributes = self.uri.attributes().iter().map(attribute).collect();
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn p11_kit_uri_new() -> *mut CUri {
    Box::into_raw(Box::new(CUri::new(Uri::default())))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_uri_free(uri: *mut CUri) {
    if !uri.is_null() {
        // SAFETY: it is from p11_kit_uri_new().
        drop(unsafe { Box::from_raw(uri) });
    }
}

const ERRORS: [(c_int, UriError); 5] = [
    (-1, UriError::Unexpected),
    (-2, UriError::BadScheme),
    (-3, UriError::BadEncoding),
    (-4, UriError::BadSyntax),
    (-5, UriError::BadVersion),
];

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_uri_parse(s: *const c_char, what: c_int, uri: *mut CUri) -> c_int {
    // SAFETY: a string.
    let s = String::from_utf8_lossy(unsafe { bytes(s) }.unwrap());
    match Uri::parse(&s, For::from_bits_retain(what.cast_unsigned())) {
        Ok(parsed) => {
            // SAFETY: a URI of ours.
            unsafe { *uri = CUri::new(parsed) };
            0
        }
        Err(e) => ERRORS.iter().find(|(_, f)| *f == e).unwrap().0,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn p11_kit_uri_message(code: c_int) -> *const c_char {
    let Some((_, e)) = ERRORS.iter().find(|(c, _)| *c == code) else {
        return if code == 0 {
            null()
        } else {
            c"Unknown error".as_ptr()
        };
    };
    CString::new(e.to_string()).unwrap().into_raw()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_uri_format(
    uri: *mut CUri,
    what: c_int,
    out: *mut *mut c_char,
) -> c_int {
    // SAFETY: a URI of ours.
    let s = unsafe { &*uri }
        .uri()
        .format(For::from_bits_retain(what.cast_unsigned()));
    // SAFETY: there is room for it.
    unsafe { out.write(allocate(s.as_bytes())) };
    0
}

macro_rules! structures {
    ($($name:ident: $field:ident $t:ty;)*) => { $(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(uri: *mut CUri) -> *mut $t {
            // SAFETY: a URI of ours.
            unsafe { &raw mut (*uri).$field }
        }
    )* };
}

structures! {
    p11_kit_uri_get_module_info: module CK_INFO;
    p11_kit_uri_get_slot_info: slot CK_SLOT_INFO;
    p11_kit_uri_get_token_info: token CK_TOKEN_INFO;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_uri_match_token_info(
    uri: *const CUri,
    info: *const CK_TOKEN_INFO,
) -> c_int {
    // SAFETY: a URI of ours.
    let uri = unsafe { &*uri }.uri();
    // SAFETY: a structure of the caller.
    uri.matches_token(unsafe { &*info }).into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_uri_get_slot_id(uri: *mut CUri) -> CK_SLOT_ID {
    // SAFETY: a URI of ours.
    unsafe { &*uri }.uri.slot_id.unwrap_or(CK_SLOT_ID::MAX)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_uri_set_slot_id(uri: *mut CUri, slot: CK_SLOT_ID) {
    // SAFETY: a URI of ours.
    unsafe { &mut *uri }.uri.slot_id = Some(slot);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_uri_any_unrecognized(uri: *mut CUri) -> c_int {
    // SAFETY: a URI of ours.
    unsafe { &*uri }.uri.unrecognized.into()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_uri_set_unrecognized(uri: *mut CUri, unrecognized: c_int) {
    // SAFETY: a URI of ours.
    unsafe { &mut *uri }.uri.unrecognized = unrecognized != 0;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_uri_get_attributes(
    uri: *mut CUri,
    n: *mut CK_ULONG,
) -> *mut CK_ATTRIBUTE {
    // SAFETY: a URI of ours.
    let uri = unsafe { &mut *uri };
    uri.update_attributes();
    if !n.is_null() {
        // SAFETY: there is room for it.
        unsafe { n.write(uri.attributes.len() as CK_ULONG) };
    }
    uri.attributes.as_mut_ptr()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_uri_get_attribute(
    uri: *mut CUri,
    kind: CK_ULONG,
) -> *mut CK_ATTRIBUTE {
    // SAFETY: a URI of ours.
    let uri = unsafe { &mut *uri };
    uri.update_attributes();
    let found = uri.attributes.iter_mut().find(|a| a.kind == kind);
    found.map_or(null_mut(), std::ptr::from_mut)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_uri_set_attribute(
    uri: *mut CUri,
    attribute: *mut CK_ATTRIBUTE,
) -> c_int {
    // SAFETY: a structure of the caller.
    let a = unsafe { &*attribute };
    if ![CKA_CLASS, CKA_LABEL, CKA_ID].contains(&a.kind) {
        return -6;
    }
    // SAFETY: a URI of ours, and a value of this size.
    unsafe {
        let value = std::slice::from_raw_parts(a.pValue.cast::<u8>(), a.ulValueLen as usize);
        (*uri).uri.set_attribute(a.kind, value);
    }
    0
}

macro_rules! strings {
    ($($get:ident $set:ident: $field:ident;)*) => { $(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $get(uri: *mut CUri) -> *const c_char {
            // SAFETY: a URI of ours.
            let uri = unsafe { &mut *uri };
            let value = uri.uri.$field.as_ref().map(|v| v.to_vec());
            uri.string(value)
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $set(uri: *mut CUri, value: *const c_char) {
            // SAFETY: a URI of ours, and NULL or a string.
            unsafe { (*uri).uri.$field = bytes(value).map(|v| v.to_vec().into()) };
        }
    )* };
}

strings! {
    p11_kit_uri_get_pin_value p11_kit_uri_set_pin_value: pin_value;
    p11_kit_uri_get_pin_source p11_kit_uri_set_pin_source: pin_source;
    p11_kit_uri_get_pinfile p11_kit_uri_set_pinfile: pin_source;
    p11_kit_uri_get_module_name p11_kit_uri_set_module_name: module_name;
    p11_kit_uri_get_module_path p11_kit_uri_set_module_path: module_path;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_uri_get_vendor_query(
    uri: *mut CUri,
    name: *const c_char,
) -> *const c_char {
    // SAFETY: a URI of ours, and a string.
    let (uri, name) = unsafe { (&mut *uri, bytes(name).unwrap()) };
    let value = uri
        .uri
        .vendor
        .iter()
        .find(|(n, _)| n.as_bytes() == name)
        .map(|(_, v)| v.clone());
    uri.string(value)
}

// p11-kit.h: the modules that are configured. All that belongs to one call of a function that loads stays until the last of them is released.

const MAX: usize = 16;

struct Slot {
    module: *const sd_pkcs11::Module,
    name: Vec<u8>,
    /// Which of the sets it belongs to
    set: usize,
    initialized: bool,
}

struct State {
    program: Vec<u8>,
    directories: Option<Directories>,
    slots: [Option<Slot>; MAX],
    sets: Vec<Option<Modules>>,
    #[expect(clippy::vec_box, reason = "the tests keep pointers to them")]
    lists: Vec<Box<List>>,
}

// SAFETY: one thread at a time has the lock, and a module may be called by any thread.
unsafe impl Send for State {}

static STATE: Mutex<State> = Mutex::new(State {
    program: Vec::new(),
    directories: None,
    slots: [const { None }; MAX],
    sets: Vec::new(),
    lists: Vec::new(),
});

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The functions of a list do not know which module they belong to, so there is a copy for each place in the table.
fn call<const N: usize>(f: impl FnOnce(&dyn Calls) -> sd_pkcs11::Result) -> CK_RV {
    let state = state();
    match &state.slots[N] {
        // SAFETY: it is there as long as the set is, and that as long as this place is taken.
        Some(slot) if slot.initialized => {
            f(unsafe { &*slot.module }.calls()).map_or_else(|e| e.0, |()| CKR_OK)
        }
        _ => CKR_CRYPTOKI_NOT_INITIALIZED,
    }
}

fn put<T>(out: *mut T, value: T) -> sd_pkcs11::Result {
    let out = NonNull::new(out).ok_or(Error(CKR_ARGUMENTS_BAD))?;
    // SAFETY: the caller has room there.
    unsafe { out.write(value) };
    Ok(())
}

/// # Safety
///
/// NULL, or as many as that.
unsafe fn slice<'a, T>(p: *mut T, n: CK_ULONG) -> Option<&'a mut [T]> {
    // SAFETY: up to the caller.
    (!p.is_null()).then(|| unsafe { std::slice::from_raw_parts_mut(p, n as usize) })
}

unsafe fn attributes(p: *mut CK_ATTRIBUTE, n: CK_ULONG) -> Vec<Attribute> {
    // SAFETY: up to the caller.
    let all = unsafe { slice(p, n) }.unwrap_or_default();
    all.iter()
        // SAFETY: each has a value of its size.
        .map(|a| {
            Attribute::new(
                a.kind,
                unsafe { slice(a.pValue.cast::<u8>(), a.ulValueLen) }.unwrap_or_default(),
            )
        })
        .collect()
}

/// Only those that [`Mechanism`] has a place for.
unsafe fn mechanism<'a>(m: *mut CK_MECHANISM) -> sd_pkcs11::Result<Mechanism<'a>> {
    // SAFETY: up to the caller.
    let m = unsafe { m.as_ref() }.ok_or(Error(CKR_ARGUMENTS_BAD))?;
    match m.mechanism {
        CKM_RSA_PKCS => Ok(Mechanism::RsaPkcs),
        _ => Err(Error(CKR_MECHANISM_INVALID)),
    }
}

mod functions {
    use super::*;

    pub unsafe extern "C" fn not_supported() -> CK_RV {
        CKR_FUNCTION_NOT_SUPPORTED
    }
    pub unsafe extern "C" fn initialize<const N: usize>(_: *mut c_void) -> CK_RV {
        initialized(N, true)
    }
    pub unsafe extern "C" fn finalize<const N: usize>(_: *mut c_void) -> CK_RV {
        initialized(N, false)
    }
    pub unsafe extern "C" fn get_info<const N: usize>(info: *mut CK_INFO) -> CK_RV {
        call::<N>(|c| put(info, c.info()?))
    }
    pub unsafe extern "C" fn get_slot_list<const N: usize>(
        present: c_uchar,
        list: *mut CK_SLOT_ID,
        n: *mut CK_ULONG,
    ) -> CK_RV {
        if present != 0 {
            return CKR_FUNCTION_NOT_SUPPORTED;
        }
        // SAFETY: there is room for as many as it says.
        let list = unsafe { n.as_ref().map(|n| slice(list, *n)) };
        call::<N>(|c| match list {
            None => Err(Error(CKR_ARGUMENTS_BAD)),
            Some(None) => put(n, c.slot_count()?),
            Some(Some(list)) => put(n, c.slots(list)?),
        })
    }
    pub unsafe extern "C" fn get_slot_info<const N: usize>(
        slot: CK_SLOT_ID,
        info: *mut CK_SLOT_INFO,
    ) -> CK_RV {
        call::<N>(|c| put(info, c.slot_info(slot)?))
    }
    pub unsafe extern "C" fn get_token_info<const N: usize>(
        slot: CK_SLOT_ID,
        info: *mut CK_TOKEN_INFO,
    ) -> CK_RV {
        call::<N>(|c| put(info, c.token_info(slot)?))
    }
    pub unsafe extern "C" fn get_mechanism_info<const N: usize>(
        slot: CK_SLOT_ID,
        m: CK_ULONG,
        info: *mut CK_MECHANISM_INFO,
    ) -> CK_RV {
        call::<N>(|c| put(info, c.mechanism_info(slot, m)?))
    }
    pub unsafe extern "C" fn open_session<const N: usize>(
        slot: CK_SLOT_ID,
        flags: CK_ULONG,
        _: *mut c_void,
        _: *const c_void,
        session: *mut CK_SESSION_HANDLE,
    ) -> CK_RV {
        call::<N>(|c| put(session, c.open_session(slot, flags)?))
    }
    pub unsafe extern "C" fn close_session<const N: usize>(session: CK_SESSION_HANDLE) -> CK_RV {
        call::<N>(|c| c.close_session(session))
    }
    pub unsafe extern "C" fn get_session_info<const N: usize>(
        session: CK_SESSION_HANDLE,
        info: *mut CK_SESSION_INFO,
    ) -> CK_RV {
        call::<N>(|c| put(info, c.session_info(session)?))
    }
    pub unsafe extern "C" fn login<const N: usize>(
        session: CK_SESSION_HANDLE,
        user: CK_ULONG,
        pin: *mut c_uchar,
        n: CK_ULONG,
    ) -> CK_RV {
        // SAFETY: a PIN of this size.
        let pin = unsafe { slice(pin, n) };
        call::<N>(|c| c.login(session, user, pin.as_deref()))
    }
    pub unsafe extern "C" fn destroy_object<const N: usize>(
        session: CK_SESSION_HANDLE,
        object: CK_OBJECT_HANDLE,
    ) -> CK_RV {
        call::<N>(|c| c.destroy_object(session, object))
    }
    pub unsafe extern "C" fn get_attribute_value<const N: usize>(
        session: CK_SESSION_HANDLE,
        object: CK_OBJECT_HANDLE,
        list: *mut CK_ATTRIBUTE,
        n: CK_ULONG,
    ) -> CK_RV {
        // SAFETY: as many as this.
        let list = unsafe { slice(list, n) }.unwrap_or_default();
        call::<N>(|c| {
            // SAFETY: a value has room for its size.
            let mut wanted: Vec<_> = list
                .iter()
                .map(|a| {
                    (a.kind, unsafe {
                        slice(a.pValue.cast::<u8>(), a.ulValueLen)
                    })
                })
                .collect();
            let (r, sizes) = c.attributes(session, object, &mut wanted);
            // Any other error is one of the whole call, and there are no sizes.
            if matches!(
                r,
                Ok(())
                    | Err(Error(
                        CKR_ATTRIBUTE_SENSITIVE | CKR_ATTRIBUTE_TYPE_INVALID | CKR_BUFFER_TOO_SMALL
                    ))
            ) {
                list.iter_mut()
                    .zip(sizes)
                    .for_each(|(a, n)| a.ulValueLen = n);
            }
            r
        })
    }
    pub unsafe extern "C" fn find_objects_init<const N: usize>(
        session: CK_SESSION_HANDLE,
        list: *mut CK_ATTRIBUTE,
        n: CK_ULONG,
    ) -> CK_RV {
        // SAFETY: as many as this.
        let template = unsafe { attributes(list, n) };
        call::<N>(|c| c.find_init(session, &template))
    }
    pub unsafe extern "C" fn find_objects<const N: usize>(
        session: CK_SESSION_HANDLE,
        objects: *mut CK_OBJECT_HANDLE,
        max: CK_ULONG,
        n: *mut CK_ULONG,
    ) -> CK_RV {
        // SAFETY: there is room for as many.
        let objects = unsafe { slice(objects, max) }.unwrap_or_default();
        call::<N>(|c| {
            let mut found = 0;
            for o in objects {
                let Some(object) = c.find_next(session)? else {
                    break;
                };
                *o = object;
                found += 1;
            }
            put(n, found)
        })
    }
    pub unsafe extern "C" fn find_objects_final<const N: usize>(
        session: CK_SESSION_HANDLE,
    ) -> CK_RV {
        call::<N>(|c| c.find_final(session))
    }
    pub unsafe extern "C" fn decrypt_init<const N: usize>(
        session: CK_SESSION_HANDLE,
        m: *mut CK_MECHANISM,
        key: CK_OBJECT_HANDLE,
    ) -> CK_RV {
        // SAFETY: a mechanism with its parameter.
        call::<N>(|c| c.decrypt_init(session, &unsafe { mechanism(m) }?, key))
    }
    pub unsafe extern "C" fn decrypt<const N: usize>(
        session: CK_SESSION_HANDLE,
        data: *mut c_uchar,
        size: CK_ULONG,
        out: *mut c_uchar,
        n: *mut CK_ULONG,
    ) -> CK_RV {
        // SAFETY: data of this size, and room for as many bytes.
        let (data, out) = unsafe {
            (
                slice(data, size).unwrap_or_default(),
                slice(out, *n).unwrap_or_default(),
            )
        };
        call::<N>(|c| {
            let (r, size) = c.decrypt(session, data, out);
            put(n, size)?;
            r
        })
    }
    pub unsafe extern "C" fn derive_key<const N: usize>(
        session: CK_SESSION_HANDLE,
        m: *mut CK_MECHANISM,
        key: CK_OBJECT_HANDLE,
        list: *mut CK_ATTRIBUTE,
        n: CK_ULONG,
        object: *mut CK_OBJECT_HANDLE,
    ) -> CK_RV {
        // SAFETY: as many as this.
        let template = unsafe { attributes(list, n) };
        // SAFETY: a mechanism with its parameter.
        call::<N>(|c| {
            put(
                object,
                c.derive_key(session, &unsafe { mechanism(m) }?, key, &template)?,
            )
        })
    }
    pub unsafe extern "C" fn generate_random<const N: usize>(
        session: CK_SESSION_HANDLE,
        out: *mut c_uchar,
        n: CK_ULONG,
    ) -> CK_RV {
        // SAFETY: room for as many bytes.
        let out = unsafe { slice(out, n) }.unwrap_or_default();
        call::<N>(|c| c.random(session, out))
    }
}

/// The modules are initialized when they are loaded here, so this only decides whether they may be called.
fn initialized(n: usize, value: bool) -> CK_RV {
    match &mut state().slots[n] {
        Some(slot) if slot.initialized || value => {
            slot.initialized = value;
            CKR_OK
        }
        _ => CKR_CRYPTOKI_NOT_INITIALIZED,
    }
}

/// p11-kit's lists have the functions of version 3 as well, and its tests look whether these say that they are not supported.
#[repr(C)]
struct List {
    functions: CK_FUNCTION_LIST,
    version_3: [usize; 64],
}

fn list<const N: usize>() -> Box<List> {
    use functions::*;
    // SAFETY: no function is a valid value for each of them.
    let mut all = Box::new(unsafe { zeroed::<List>() });
    let nothing: unsafe extern "C" fn() -> CK_RV = not_supported;
    let words = std::ptr::from_mut(&mut *all).cast::<unsafe extern "C" fn() -> CK_RV>();
    for i in 1..size_of::<List>() / size_of::<usize>() {
        // SAFETY: after the version there are only pointers to functions, and the caller of this one cleans up the arguments.
        unsafe { words.add(i).write(nothing) };
    }
    let l = &mut all.functions;
    l.version = CK_VERSION {
        major: 2,
        minor: 40,
    };
    l.C_Initialize = Some(initialize::<N>);
    l.C_Finalize = Some(finalize::<N>);
    l.C_GetInfo = Some(get_info::<N>);
    l.C_GetSlotList = Some(get_slot_list::<N>);
    l.C_GetSlotInfo = Some(get_slot_info::<N>);
    l.C_GetTokenInfo = Some(get_token_info::<N>);
    l.C_GetMechanismInfo = Some(get_mechanism_info::<N>);
    l.C_OpenSession = Some(open_session::<N>);
    l.C_CloseSession = Some(close_session::<N>);
    l.C_GetSessionInfo = Some(get_session_info::<N>);
    l.C_Login = Some(login::<N>);
    l.C_DestroyObject = Some(destroy_object::<N>);
    l.C_GetAttributeValue = Some(get_attribute_value::<N>);
    l.C_FindObjectsInit = Some(find_objects_init::<N>);
    l.C_FindObjects = Some(find_objects::<N>);
    l.C_FindObjectsFinal = Some(find_objects_final::<N>);
    l.C_DecryptInit = Some(decrypt_init::<N>);
    l.C_Decrypt = Some(decrypt::<N>);
    l.C_DeriveKey = Some(derive_key::<N>);
    l.C_GenerateRandom = Some(generate_random::<N>);
    all
}

macro_rules! lists {
    ($($n:literal)*) => { vec![$(list::<$n>()),*] };
}

impl State {
    fn index(&self, module: *const CK_FUNCTION_LIST) -> Option<usize> {
        let i = self
            .lists
            .iter()
            .position(|l| std::ptr::eq(&raw const l.functions, module))?;
        self.slots[i].is_some().then_some(i)
    }

    fn release(&mut self, i: usize) {
        let Some(slot) = self.slots[i].take() else {
            return;
        };
        if !self.slots.iter().flatten().any(|s| s.set == slot.set) {
            self.sets[slot.set] = None;
        }
    }
}

fn default_directories() -> Directories {
    let fixtures = PathBuf::from(
        std::env::var_os("P11_KIT_TEST_FIXTURES").expect("$P11_KIT_TEST_FIXTURES is not set"),
    );
    directories([
        Some(fixtures.join("system-pkcs11.conf")),
        Some(fixtures.join("user-pkcs11.conf")),
        Some(fixtures.join("package-modules")),
        Some(fixtures.join("system-modules")),
        Some(fixtures.join("user-modules")),
    ])
}

/// Two of our directories have fixed names in them, where p11-kit has a path for each.
fn directories(
    [system, user, package_modules, system_modules, user_modules]: [Option<PathBuf>; 5],
) -> Directories {
    let root = std::env::temp_dir().join(format!(
        "p11-kit-interface-{}-{:p}",
        std::process::id(),
        &raw const system
    ));
    let make = |name: &str, conf: Option<PathBuf>, modules: Option<PathBuf>| {
        let d = root.join(name);
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        for (name, to) in [("pkcs11.conf", conf), ("modules", modules)] {
            if let Some(to) = to {
                symlink(to, d.join(name)).unwrap();
            }
        }
        d
    };
    Directories {
        system: make("system", system, system_modules),
        user: make("user", user, user_modules),
        package_modules: package_modules.unwrap_or_else(|| root.join("none")),
        libraries: std::env::var_os("P11_KIT_TEST_MODULES")
            .map(PathBuf::from)
            .into_iter()
            .collect(),
    }
}

fn load(initialize: bool) -> *mut *mut CK_FUNCTION_LIST {
    let mut guard = state();
    let state = &mut *guard;
    if state.lists.is_empty() {
        state.lists = lists!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15);
    }
    let d = state.directories.get_or_insert_with(default_directories);
    let program = if state.program.is_empty() {
        let argv0 = std::env::args_os().next().unwrap_or_default();
        Path::new(&argv0)
            .file_name()
            .unwrap_or_default()
            .as_encoded_bytes()
            .to_vec()
    } else {
        state.program.clone()
    };
    let Ok(modules) = Modules::load_for(d, true, &program) else {
        return null_mut();
    };
    let set = state.sets.len();
    state.sets.push(Some(modules));
    let modules = state.sets[set].as_ref().unwrap().modules();
    // SAFETY: it only takes numbers.
    let out: *mut *mut CK_FUNCTION_LIST =
        unsafe { libc::calloc(modules.len() + 1, size_of::<usize>()) }.cast();
    for (i, m) in modules.iter().enumerate() {
        let free = state
            .slots
            .iter()
            .position(Option::is_none)
            .expect("no place for another module");
        state.slots[free] = Some(Slot {
            module: std::ptr::from_ref(m),
            name: m.name().into_owned().into_bytes(),
            set,
            initialized: initialize,
        });
        // SAFETY: there is room for all of them and NULL.
        unsafe { out.add(i).write(&raw mut state.lists[free].functions) };
    }
    out
}

/// # Safety
///
/// NULL, or an array of modules that ends with NULL.
unsafe fn all(modules: *mut *mut CK_FUNCTION_LIST) -> Vec<*mut CK_FUNCTION_LIST> {
    if modules.is_null() {
        return Vec::new();
    }
    // SAFETY: up to the caller.
    (0..)
        .map(|i| unsafe { *modules.add(i) })
        .take_while(|m| !m.is_null())
        .collect()
}

/// Without flags: which modules are trusted or critical is nothing that our programs ask for, and none is left alone.
#[unsafe(no_mangle)]
pub extern "C" fn p11_kit_modules_load(
    _reserved: *const c_char,
    flags: c_int,
) -> *mut *mut CK_FUNCTION_LIST {
    if flags == 0 { load(false) } else { null_mut() }
}

#[unsafe(no_mangle)]
pub extern "C" fn p11_kit_modules_load_and_initialize(flags: c_int) -> *mut *mut CK_FUNCTION_LIST {
    if flags == 0 { load(true) } else { null_mut() }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_modules_release(modules: *mut *mut CK_FUNCTION_LIST) {
    // SAFETY: what one of the functions above has returned.
    for m in unsafe { all(modules) } {
        // SAFETY: as above.
        unsafe { p11_kit_module_release(m) };
    }
    // SAFETY: it is from calloc().
    unsafe { libc::free(modules.cast()) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_modules_finalize_and_release(modules: *mut *mut CK_FUNCTION_LIST) {
    // SAFETY: as above.
    unsafe { p11_kit_modules_release(modules) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_module_release(module: *mut CK_FUNCTION_LIST) {
    let mut state = state();
    if let Some(i) = state.index(module) {
        state.release(i);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_module_initialize(module: *mut CK_FUNCTION_LIST) -> CK_RV {
    let i = state().index(module);
    i.map_or(CKR_ARGUMENTS_BAD, |i| initialized(i, true))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_module_finalize(module: *mut CK_FUNCTION_LIST) -> CK_RV {
    let i = state().index(module);
    i.map_or(CKR_ARGUMENTS_BAD, |i| initialized(i, false))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_module_get_name(module: *mut CK_FUNCTION_LIST) -> *mut c_char {
    let state = state();
    let slot = state.index(module).and_then(|i| state.slots[i].as_ref());
    slot.map_or(null_mut(), |s| allocate(&s.name))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_module_for_name(
    modules: *mut *mut CK_FUNCTION_LIST,
    name: *const c_char,
) -> *mut CK_FUNCTION_LIST {
    // SAFETY: a string.
    let name = unsafe { bytes(name) }.unwrap();
    let state = state();
    // SAFETY: NULL, or what one of the functions above has returned.
    let mut all = unsafe { all(modules) }.into_iter();
    all.find(|m| {
        state
            .index(*m)
            .and_then(|i| state.slots[i].as_ref())
            .is_some_and(|s| s.name == name)
    })
    .unwrap_or(null_mut())
}

/// Only for modules: what is in `pkcs11.conf` is not kept.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_config_option(
    module: *mut CK_FUNCTION_LIST,
    name: *const c_char,
) -> *mut c_char {
    // SAFETY: a string.
    let name = unsafe { bytes(name) }.unwrap();
    let state = state();
    let slot = state.index(module).and_then(|i| state.slots[i].as_ref());
    // SAFETY: it is there as long as the slot is taken.
    let value = slot.and_then(|s| unsafe { &*s.module }.setting(name));
    value.map_or(null_mut(), allocate)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_set_progname(name: *const c_char) {
    // SAFETY: NULL or a string.
    state().program = unsafe { bytes(name) }.unwrap_or_default().to_vec();
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_override_system_files(
    system: *const c_char,
    user: *const c_char,
    package_modules: *const c_char,
    system_modules: *const c_char,
    user_modules: *const c_char,
) {
    let paths = [system, user, package_modules, system_modules, user_modules];
    // SAFETY: each is NULL or a string.
    let paths = paths.map(|p| {
        unsafe { bytes(p) }.map(|p| PathBuf::from(String::from_utf8_lossy(p).into_owned()))
    });
    state().directories = Some(directories(paths));
}

#[unsafe(no_mangle)]
pub extern "C" fn p11_kit_strerror(rv: CK_RV) -> *const c_char {
    CString::new(Error(rv).to_string()).unwrap().into_raw()
}

/// Nothing here prints anything.
#[unsafe(no_mangle)]
pub extern "C" fn p11_kit_be_quiet() {}

#[unsafe(no_mangle)]
pub extern "C" fn p11_kit_be_loud() {}

/// The tests compare texts with this one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_kit_space_strdup(s: *const c_uchar, max: usize) -> *mut c_char {
    // SAFETY: a text of this size.
    let s = unsafe { std::slice::from_raw_parts(s, max) };
    allocate(s.trim_ascii_end())
}
