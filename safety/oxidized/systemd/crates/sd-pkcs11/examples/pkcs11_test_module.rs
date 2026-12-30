//! A module of PKCS#11 for tests, with one token that has a private key, a public key and nothing secret.
//!
//! The name of the file says how it misbehaves: `NAME--KIND.so`, where KIND is one of the words that [`is()`] is called with here. Everything
//! that is not mentioned in it works. Each call is written into the file `$PKCS11_TEST_LOG`.

#![allow(non_snake_case, clippy::missing_safety_doc)]

use std::ffi::{CStr, c_char, c_uchar, c_void};
use std::io::Write;
use std::ptr::null_mut;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use capi::*;

// Not from the crate, whose sd-basic registers functions for fork(): glibc crashes if a thread forks while another one unloads such a library.
#[path = "../src/capi.rs"]
#[allow(dead_code)]
mod capi;

const SLOT: CK_SLOT_ID = 7;
const EMPTY_SLOT: CK_SLOT_ID = 8;
const PIN: &[u8] = b"1234";
const PRIVATE_KEY: CK_OBJECT_HANDLE = 1;
const PUBLIC_KEY: CK_OBJECT_HANDLE = 2;
const DERIVED_KEY: CK_OBJECT_HANDLE = 100;
const HUGE: CK_ULONG = 1 << 40;
const RV_ARGUMENTS_BAD: CK_RV = 7;
const RV_PIN_INCORRECT: CK_RV = 0xa0;

/// Where a search is, and how often a function was called that behaves in another way the second time.
static FOUND: AtomicU64 = AtomicU64::new(0);
static CALLS: AtomicU64 = AtomicU64::new(0);

/// The name of this file and what it is to do.
fn identity() -> &'static (String, String) {
    static IDENTITY: OnceLock<(String, String)> = OnceLock::new();
    IDENTITY.get_or_init(|| {
        let mut info = std::mem::MaybeUninit::<libc::Dl_info>::zeroed();
        let address = C_GetFunctionList as *const c_void;
        // SAFETY: the address is in this library, and there is room for the result.
        unsafe { libc::dladdr(address, info.as_mut_ptr()) };
        // SAFETY: the function filled it in.
        let name = unsafe { info.assume_init() }.dli_fname;
        // SAFETY: a string that belongs to the dynamic linker.
        let path = unsafe { CStr::from_ptr(name) }.to_string_lossy();
        let file = path.rsplit('/').next().unwrap_or_default();
        let file = file.trim_end_matches(".so");
        let (name, kind) = file.split_once("--").unwrap_or((file, ""));
        (name.to_owned(), kind.to_owned())
    })
}

fn is(kind: &str) -> bool {
    identity().1 == kind
}

fn log(call: &str, rv: CK_RV) -> CK_RV {
    if let Some(path) = std::env::var_os("PKCS11_TEST_LOG")
        && let Ok(mut f) = std::fs::File::options()
            .append(true)
            .create(true)
            .open(path)
    {
        let _ = writeln!(f, "{}: {call} = {rv:#x}", identity().0);
    }
    rv
}

/// Writes through a pointer that may be NULL.
fn put<T>(p: *mut T, value: T) {
    if !p.is_null() {
        // SAFETY: the caller of the module has room there.
        unsafe { p.write(value) };
    }
}

fn padded<const N: usize>(s: &str) -> [u8; N] {
    if is("garbage") {
        return [0xff; N];
    }
    let mut text = [b' '; N];
    text.iter_mut().zip(s.bytes()).for_each(|(t, b)| *t = b);
    text
}

unsafe extern "C" fn initialize(arguments: *mut c_void) -> CK_RV {
    CALLS.store(0, Ordering::Relaxed);
    let mut what = "none".to_owned();
    // SAFETY: NULL or this structure.
    if let Some(a) = unsafe { arguments.cast::<CK_C_INITIALIZE_ARGS>().as_ref() } {
        let locks = [
            a.CreateMutex.is_some(),
            a.DestroyMutex.is_some(),
            a.LockMutex.is_some(),
            a.UnlockMutex.is_some(),
        ];
        let reserved = if a.pReserved.is_null() {
            "none".into()
        } else {
            // SAFETY: a string if the configuration has one.
            unsafe { CStr::from_ptr(a.pReserved.cast()) }.to_string_lossy()
        };
        if let (Some(create), Some(lock), Some(unlock), Some(destroy)) =
            (a.CreateMutex, a.LockMutex, a.UnlockMutex, a.DestroyMutex)
        {
            let mut mutex = null_mut();
            // SAFETY: there is room for the result.
            let created = unsafe { create(&raw mut mutex) };
            // SAFETY: it was created.
            let locked = unsafe { lock(mutex) };
            // SAFETY: as above.
            let unlocked = unsafe { unlock(mutex) };
            // SAFETY: this is its end.
            let destroyed = unsafe { destroy(mutex) };
            assert_eq!([created, locked, unlocked, destroyed], [CKR_OK; 4]);
        }
        what = format!("locks {locks:?} flags {} reserved {reserved}", a.flags);
    }
    let rv = match () {
        () if is("init-fails") => CKR_GENERAL_ERROR,
        () if is("init-already") => CKR_CRYPTOKI_ALREADY_INITIALIZED,
        () => CKR_OK,
    };
    log(&format!("C_Initialize {what}"), rv)
}

unsafe extern "C" fn finalize(reserved: *mut c_void) -> CK_RV {
    log(
        &format!("C_Finalize {}", reserved.is_null()),
        if is("finalize-fails") {
            CKR_GENERAL_ERROR
        } else {
            CKR_OK
        },
    )
}

unsafe extern "C" fn get_info(info: *mut CK_INFO) -> CK_RV {
    // Not for a module in the process of the program that uses it
    match () {
        () if is("crashes") => std::process::abort(),
        () if is("exits") => std::process::exit(0),
        () if is("hangs") => loop {
            std::thread::park();
        },
        () if is("prints") => println!("a module that says something"),
        () => {}
    }
    put(
        info,
        CK_INFO {
            cryptokiVersion: CK_VERSION {
                major: 2,
                minor: 40,
            },
            manufacturerID: padded("Test"),
            flags: 0,
            libraryDescription: padded("Module for tests"),
            libraryVersion: CK_VERSION { major: 1, minor: 2 },
        },
    );
    log("C_GetInfo", CKR_OK)
}

unsafe extern "C" fn get_slot_list(
    present: c_uchar,
    slots: *mut CK_SLOT_ID,
    n: *mut CK_ULONG,
) -> CK_RV {
    let call = format!("C_GetSlotList {present} {}", slots.is_null());
    if slots.is_null() {
        put(
            n,
            match () {
                () if is("slots-huge") => CK_ULONG::MAX,
                () if is("slots-none") => 0,
                () => 2,
            },
        );
        return log(&call, CKR_OK);
    }
    if is("slots-grow") {
        put(n, 3);
        return log(&call, CKR_BUFFER_TOO_SMALL);
    }
    for (i, slot) in [EMPTY_SLOT, SLOT].into_iter().enumerate() {
        // SAFETY: the caller asked for the number before.
        unsafe { slots.add(i).write(slot) };
    }
    put(n, if is("slots-more") { 1000 } else { 2 });
    log(&call, CKR_OK)
}

unsafe extern "C" fn get_slot_info(slot: CK_SLOT_ID, info: *mut CK_SLOT_INFO) -> CK_RV {
    put(
        info,
        CK_SLOT_INFO {
            slotDescription: padded("A slot"),
            manufacturerID: padded("Test"),
            flags: CKF_HW_SLOT | if slot == SLOT { CKF_TOKEN_PRESENT } else { 0 },
            hardwareVersion: CK_VERSION { major: 1, minor: 0 },
            firmwareVersion: CK_VERSION { major: 1, minor: 0 },
        },
    );
    log(&format!("C_GetSlotInfo {slot}"), CKR_OK)
}

unsafe extern "C" fn get_token_info(slot: CK_SLOT_ID, info: *mut CK_TOKEN_INFO) -> CK_RV {
    let call = format!("C_GetTokenInfo {slot}");
    if slot != SLOT {
        return log(&call, CKR_TOKEN_NOT_PRESENT);
    }
    put(
        info,
        CK_TOKEN_INFO {
            label: padded("Test token"),
            manufacturerID: padded("Test"),
            model: padded("Model T"),
            serialNumber: padded("0815"),
            // Of the token, and of its slot, which systemd looks for here too
            flags: CKF_LOGIN_REQUIRED
                | CKF_TOKEN_PRESENT
                | if is("pin-pad") {
                    CKF_PROTECTED_AUTHENTICATION_PATH
                } else {
                    0
                },
            ulMaxSessionCount: 0,
            ulSessionCount: 0,
            ulMaxRwSessionCount: 0,
            ulRwSessionCount: 0,
            ulMaxPinLen: 8,
            ulMinPinLen: 4,
            ulTotalPublicMemory: CK_ULONG::MAX,
            ulFreePublicMemory: CK_ULONG::MAX,
            ulTotalPrivateMemory: CK_ULONG::MAX,
            ulFreePrivateMemory: CK_ULONG::MAX,
            hardwareVersion: CK_VERSION { major: 1, minor: 0 },
            firmwareVersion: CK_VERSION { major: 1, minor: 0 },
            utcTime: [b'0'; 16],
        },
    );
    log(&call, CKR_OK)
}

unsafe extern "C" fn get_mechanism_info(
    slot: CK_SLOT_ID,
    mechanism: CK_ULONG,
    info: *mut CK_MECHANISM_INFO,
) -> CK_RV {
    put(
        info,
        CK_MECHANISM_INFO {
            ulMinKeySize: 1,
            ulMaxKeySize: 2,
            flags: CKF_EC_UNCOMPRESS,
        },
    );
    log(&format!("C_GetMechanismInfo {slot} {mechanism:#x}"), CKR_OK)
}

unsafe extern "C" fn open_session(
    slot: CK_SLOT_ID,
    flags: CK_ULONG,
    _application: *mut c_void,
    _notify: *const c_void,
    session: *mut CK_SESSION_HANDLE,
) -> CK_RV {
    put(session, 42);
    log(&format!("C_OpenSession {slot} {flags}"), CKR_OK)
}

unsafe extern "C" fn close_session(session: CK_SESSION_HANDLE) -> CK_RV {
    let rv = if is("close-fails") && CALLS.fetch_add(1, Ordering::Relaxed) == 0 {
        CKR_GENERAL_ERROR
    } else {
        CKR_OK
    };
    log(&format!("C_CloseSession {session}"), rv)
}

unsafe extern "C" fn get_session_info(
    session: CK_SESSION_HANDLE,
    info: *mut CK_SESSION_INFO,
) -> CK_RV {
    put(
        info,
        CK_SESSION_INFO {
            slotID: SLOT,
            state: 0,
            flags: CKF_SERIAL_SESSION,
            ulDeviceError: 0,
        },
    );
    log(&format!("C_GetSessionInfo {session}"), CKR_OK)
}

unsafe extern "C" fn login(
    session: CK_SESSION_HANDLE,
    user: CK_ULONG,
    pin: *mut c_uchar,
    n: CK_ULONG,
) -> CK_RV {
    // Somebody types the PIN there.
    let on_pad = is("pin-pad") && pin.is_null();
    let pin = if pin.is_null() {
        &[]
    } else {
        // SAFETY: the PIN has this size.
        unsafe { std::slice::from_raw_parts(pin, usize::try_from(n).unwrap_or(0)) }
    };
    let rv = if on_pad || pin == PIN {
        CKR_OK
    } else {
        RV_PIN_INCORRECT
    };
    log(&format!("C_Login {session} {user} {}", pin.len()), rv)
}

unsafe extern "C" fn destroy_object(session: CK_SESSION_HANDLE, object: CK_OBJECT_HANDLE) -> CK_RV {
    log(&format!("C_DestroyObject {session} {object}"), CKR_OK)
}

fn attribute_value(object: CK_OBJECT_HANDLE, kind: CK_ULONG) -> Option<Vec<u8>> {
    let ulong = |v: CK_ULONG| Some(v.to_ne_bytes().to_vec());
    match (object, kind) {
        (_, CKA_LABEL) => Some(b"Key".to_vec()),
        (_, CKA_ID) => Some(vec![1]),
        (PRIVATE_KEY, CKA_CLASS) => ulong(CKO_PRIVATE_KEY),
        (PUBLIC_KEY, CKA_CLASS) => ulong(CKO_PUBLIC_KEY),
        (_, CKA_KEY_TYPE) if is("key-type-odd") => Some(vec![0]),
        (_, CKA_KEY_TYPE) => ulong(if is("ec") || is("derived-huge") {
            CKK_EC
        } else {
            CKK_RSA
        }),
        (PRIVATE_KEY, CKA_DECRYPT) => Some(vec![1]),
        (PRIVATE_KEY, CKA_DERIVE) => Some(vec![u8::from(is("ec") || is("derived-huge"))]),
        (PUBLIC_KEY, CKA_MODULUS) => Some(vec![0xc5; 256]),
        (PUBLIC_KEY, CKA_PUBLIC_EXPONENT) => Some(vec![1, 0, 1]),
        (DERIVED_KEY, CKA_VALUE) => Some(b"a shared secret".to_vec()),
        _ => None,
    }
}

unsafe extern "C" fn get_attribute_value(
    session: CK_SESSION_HANDLE,
    object: CK_OBJECT_HANDLE,
    attributes: *mut CK_ATTRIBUTE,
    n: CK_ULONG,
) -> CK_RV {
    let mut call = format!("C_GetAttributeValue {session} {object}");
    let mut rv = CKR_OK;
    for i in 0..usize::try_from(n).unwrap_or(0) {
        // SAFETY: the array has this many elements.
        let a = unsafe { &mut *attributes.add(i) };
        call += &format!(" {:#x}/{}", a.kind, a.ulValueLen);
        let Some(value) = attribute_value(object, a.kind) else {
            a.ulValueLen = CK_UNAVAILABLE_INFORMATION;
            rv = CKR_ATTRIBUTE_TYPE_INVALID;
            continue;
        };
        let size = value.len() as CK_ULONG;
        if a.pValue.is_null() {
            a.ulValueLen = match () {
                () if is("attribute-huge") => HUGE,
                () if is("derived-huge") && object == DERIVED_KEY => HUGE,
                () if is("attribute-large") => size + 1000,
                () => size,
            };
        } else if a.ulValueLen < size {
            a.ulValueLen = CK_UNAVAILABLE_INFORMATION;
            rv = CKR_BUFFER_TOO_SMALL;
        } else {
            // SAFETY: there is room for the value.
            unsafe { std::ptr::copy(value.as_ptr(), a.pValue.cast(), value.len()) };
            a.ulValueLen = if is("attribute-more") { HUGE } else { size };
        }
    }
    log(&call, rv)
}

unsafe extern "C" fn find_objects_init(
    session: CK_SESSION_HANDLE,
    attributes: *mut CK_ATTRIBUTE,
    n: CK_ULONG,
) -> CK_RV {
    let mut call = format!("C_FindObjectsInit {session}");
    let mut found = 0;
    for object in [PRIVATE_KEY, PUBLIC_KEY] {
        let matches = (0..usize::try_from(n).unwrap_or(0)).all(|i| {
            // SAFETY: the array has this many elements.
            let a = unsafe { &*attributes.add(i) };
            let size = usize::try_from(a.ulValueLen).unwrap_or(0);
            // SAFETY: the value has this size.
            let value = unsafe { std::slice::from_raw_parts(a.pValue.cast::<u8>(), size) };
            if object == PRIVATE_KEY {
                call += &format!(" {:#x}={value:02x?}", a.kind);
            }
            attribute_value(object, a.kind).is_some_and(|v| v == value)
        });
        found |= u64::from(matches) << object;
    }
    FOUND.store(found, Ordering::Relaxed);
    log(&call, CKR_OK)
}

unsafe extern "C" fn find_objects(
    session: CK_SESSION_HANDLE,
    objects: *mut CK_OBJECT_HANDLE,
    max: CK_ULONG,
    n: *mut CK_ULONG,
) -> CK_RV {
    // What finds nothing suitable never ends, so it is not logged either.
    if is("find-endless") {
        put(objects, PUBLIC_KEY);
        put(n, 1);
        return CKR_OK;
    }
    let found = FOUND.load(Ordering::Relaxed);
    let next = found.trailing_zeros();
    if found == 0 {
        put(n, 0);
    } else {
        FOUND.store(found & (found - 1), Ordering::Relaxed);
        put(objects, next.into());
        put(n, if is("find-more") { 5 } else { 1 });
    }
    log(&format!("C_FindObjects {session} {max}"), CKR_OK)
}

unsafe extern "C" fn find_objects_final(session: CK_SESSION_HANDLE) -> CK_RV {
    log(&format!("C_FindObjectsFinal {session}"), CKR_OK)
}

/// The mechanism with its parameters, for the log.
unsafe fn describe(m: *mut CK_MECHANISM) -> String {
    // SAFETY: the mechanism is there.
    let m = unsafe { &*m };
    let size = usize::try_from(m.ulParameterLen).unwrap_or(0);
    match m.mechanism {
        CKM_RSA_PKCS_OAEP if size == size_of::<CK_RSA_PKCS_OAEP_PARAMS>() => {
            // SAFETY: that is what this mechanism has.
            let p = unsafe { &*m.pParameter.cast::<CK_RSA_PKCS_OAEP_PARAMS>() };
            format!(
                "oaep {:#x} {} {} {} {}",
                p.hashAlg,
                p.mgf,
                p.source,
                p.pSourceData.is_null(),
                p.ulSourceDataLen
            )
        }
        CKM_ECDH1_DERIVE if size == size_of::<CK_ECDH1_DERIVE_PARAMS>() => {
            // SAFETY: as above.
            let p = unsafe { &*m.pParameter.cast::<CK_ECDH1_DERIVE_PARAMS>() };
            let n = usize::try_from(p.ulPublicDataLen).unwrap_or(0);
            // SAFETY: the data has this size.
            let data = unsafe { std::slice::from_raw_parts(p.pPublicData, n) };
            format!(
                "ecdh {} {} {} {data:02x?}",
                p.kdf,
                p.ulSharedDataLen,
                p.pSharedData.is_null()
            )
        }
        n => format!("{n:#x} {size}"),
    }
}

unsafe extern "C" fn decrypt_init(
    session: CK_SESSION_HANDLE,
    mechanism: *mut CK_MECHANISM,
    key: CK_OBJECT_HANDLE,
) -> CK_RV {
    CALLS.store(0, Ordering::Relaxed);
    // SAFETY: the caller gives a mechanism.
    let mechanism = unsafe { describe(mechanism) };
    log(
        &format!("C_DecryptInit {session} {mechanism} {key}"),
        CKR_OK,
    )
}

/// The secret is the data without its last byte.
unsafe extern "C" fn decrypt(
    session: CK_SESSION_HANDLE,
    data: *mut c_uchar,
    n: CK_ULONG,
    out: *mut c_uchar,
    size: *mut CK_ULONG,
) -> CK_RV {
    // SAFETY: there is a size.
    let room = unsafe { size.read() };
    let call = format!("C_Decrypt {session} {n} {room}");
    let first = CALLS.fetch_add(1, Ordering::Relaxed) == 0;
    let too_small = match () {
        () if is("decrypt-huge") => Some(HUGE),
        () if is("decrypt-grows") => Some(room + 1),
        () if is("decrypt-asks") && first => Some(room + 100),
        () => None,
    };
    if let Some(needed) = too_small {
        put(size, needed);
        return log(&call, CKR_BUFFER_TOO_SMALL);
    }
    if n == 0 || room < n - 1 {
        return log(&call, RV_ARGUMENTS_BAD);
    }
    // SAFETY: there is room for as much.
    unsafe { std::ptr::copy(data, out, usize::try_from(n - 1).unwrap_or(0)) };
    put(size, if is("decrypt-more") { room + 1 } else { n - 1 });
    log(&call, CKR_OK)
}

unsafe extern "C" fn derive_key(
    session: CK_SESSION_HANDLE,
    mechanism: *mut CK_MECHANISM,
    key: CK_OBJECT_HANDLE,
    template: *mut CK_ATTRIBUTE,
    n: CK_ULONG,
    derived: *mut CK_OBJECT_HANDLE,
) -> CK_RV {
    // SAFETY: the caller gives a mechanism.
    let mechanism = unsafe { describe(mechanism) };
    let mut call = format!("C_DeriveKey {session} {mechanism} {key}");
    for i in 0..usize::try_from(n).unwrap_or(0) {
        // SAFETY: the array has this many elements.
        let a = unsafe { &*template.add(i) };
        let size = usize::try_from(a.ulValueLen).unwrap_or(0);
        // SAFETY: the value has this size.
        let value = unsafe { std::slice::from_raw_parts(a.pValue.cast::<u8>(), size) };
        call += &format!(" {:#x}={value:02x?}", a.kind);
    }
    put(derived, DERIVED_KEY);
    log(&call, CKR_OK)
}

unsafe extern "C" fn generate_random(
    session: CK_SESSION_HANDLE,
    out: *mut c_uchar,
    n: CK_ULONG,
) -> CK_RV {
    // SAFETY: the buffer has this size.
    unsafe { std::ptr::write_bytes(out, 0x5a, usize::try_from(n).unwrap_or(0)) };
    log(&format!("C_GenerateRandom {session} {n}"), CKR_OK)
}

struct List(CK_FUNCTION_LIST);

// SAFETY: it is only read.
unsafe impl Send for List {}
// SAFETY: as above.
unsafe impl Sync for List {}

fn list() -> *mut CK_FUNCTION_LIST {
    static LIST: OnceLock<List> = OnceLock::new();
    let list = LIST.get_or_init(|| {
        // SAFETY: no function is a valid value for each of them.
        let mut l = unsafe { std::mem::zeroed::<CK_FUNCTION_LIST>() };
        l.version = CK_VERSION {
            major: 2,
            minor: 40,
        };
        l.C_Initialize = Some(initialize);
        if is("no-functions") {
            return List(l);
        }
        l.C_Finalize = Some(finalize);
        l.C_GetInfo = Some(get_info);
        l.C_GetSlotList = Some(get_slot_list);
        l.C_GetSlotInfo = Some(get_slot_info);
        l.C_GetTokenInfo = Some(get_token_info);
        l.C_GetMechanismInfo = Some(get_mechanism_info);
        l.C_OpenSession = Some(open_session);
        l.C_CloseSession = Some(close_session);
        l.C_GetSessionInfo = Some(get_session_info);
        l.C_Login = Some(login);
        l.C_DestroyObject = Some(destroy_object);
        l.C_GetAttributeValue = Some(get_attribute_value);
        l.C_FindObjectsInit = Some(find_objects_init);
        l.C_FindObjects = Some(find_objects);
        l.C_FindObjectsFinal = Some(find_objects_final);
        l.C_DecryptInit = Some(decrypt_init);
        l.C_Decrypt = Some(decrypt);
        l.C_DeriveKey = Some(derive_key);
        l.C_GenerateRandom = Some(generate_random);
        List(l)
    });
    (&raw const list.0).cast_mut()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn C_GetFunctionList(result: *mut *mut CK_FUNCTION_LIST) -> CK_RV {
    if is("list-fails") {
        return log("C_GetFunctionList", CKR_GENERAL_ERROR);
    }
    put(result, if is("list-null") { null_mut() } else { list() });
    log("C_GetFunctionList", CKR_OK)
}

/// Version 3 of the interface has this one, too.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn C_GetInterface(
    name: *const c_char,
    version: *mut CK_VERSION,
    result: *mut *mut CK_INTERFACE,
    flags: CK_ULONG,
) -> CK_RV {
    // SAFETY: the name is a string.
    let name = unsafe { CStr::from_ptr(name) }.to_string_lossy();
    let call = format!("C_GetInterface {name} {} {flags}", version.is_null());
    let rv = match () {
        () if is("interface-fails") => CKR_GENERAL_ERROR,
        () if is("interface-null") => {
            put(result, null_mut());
            CKR_OK
        }
        () if name == "PKCS 11" && is("version3") => {
            let interface = CK_INTERFACE {
                pInterfaceName: c"PKCS 11".as_ptr(),
                pFunctionList: list().cast(),
                flags: 0,
            };
            // Leaked, since it has to stay.
            put(result, Box::into_raw(Box::new(interface)));
            CKR_OK
        }
        () => CKR_FUNCTION_NOT_SUPPORTED,
    };
    log(&call, rv)
}
