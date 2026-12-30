//! Functions of libtss2-mu over our marshalling, and one of libtss2-rc over our texts, for tpm2-tss' own tests: see `tests/upstream.rs`. Never installed.
//!
//! It is loaded before libtss2-mu. What we do not have comes from there, and it also turns the structures of C into bytes and back: what a test sees has
//! been read and written by ours in between. An error is ours, unless C could not write its own structure.

#![allow(clippy::missing_safety_doc, non_snake_case)]

mod common;

use std::cell::{Cell, RefCell};
use std::ffi::{CString, c_char, c_void};
use std::mem::transmute;

use common::capability_data;
use sd_tpm2::tss::mu::{
    Marshal, Reader, Result, Unmarshal, marshal_2b, put_digest_list, put_u16, put_u32, put_u64,
    unmarshal_2b, unmarshal_public_parms,
};
use sd_tpm2::tss::*;

const BAD_REFERENCE: u32 = 0x9_0005;
const INSUFFICIENT_BUFFER: u32 = Tss2Rc::MU_INSUFFICIENT_BUFFER.0;
/// More than any structure of the TPM needs
const STRUCTURE_SIZE: usize = 0x8000;

thread_local! {
    /// libtss2-mu calls its own functions by their names as well, which must not end here again.
    static INSIDE: Cell<bool> = const { Cell::new(false) };
}

fn original(name: &str) -> *mut c_void {
    let name = CString::new(name).unwrap();
    // SAFETY: always sound.
    let f = unsafe { libc::dlsym(libc::RTLD_NEXT, name.as_ptr()) };
    assert!(!f.is_null(), "libtss2-mu has no {name:?}");
    f
}

fn inside<T>(f: impl FnOnce() -> T) -> T {
    let before = INSIDE.replace(true);
    let r = f();
    INSIDE.set(before);
    r
}

/// So that nobody takes a case that never came here for one that has passed.
fn trace() {
    if let Some(path) = std::env::var_os("MU_INTERFACE_TRACE") {
        std::fs::write(path, b"called").unwrap();
    }
}

unsafe fn write(bytes: &[u8], buffer: *mut u8, size: usize, offset: *mut usize) -> u32 {
    if buffer.is_null() && offset.is_null() {
        return BAD_REFERENCE;
    }
    // SAFETY: a variable of the caller.
    let at = unsafe { offset.as_ref() }.copied().unwrap_or(0);
    if !buffer.is_null() && size.checked_sub(at).is_none_or(|room| room < bytes.len()) {
        return INSUFFICIENT_BUFFER;
    }
    // SAFETY: there is enough room.
    unsafe {
        if !buffer.is_null() {
            bytes.as_ptr().copy_to(buffer.add(at), bytes.len());
        }
        if !offset.is_null() {
            *offset = at + bytes.len();
        }
    }
    0
}

/// `store` gets what `parse` has made of the data, if the caller wants it.
unsafe fn read<T>(
    buffer: *const u8,
    size: usize,
    offset: *mut usize,
    wanted: bool,
    parse: impl FnOnce(&mut Reader<'_>) -> Result<T>,
    store: impl FnOnce(T) -> u32,
) -> u32 {
    if buffer.is_null() || (!wanted && offset.is_null()) {
        return BAD_REFERENCE;
    }
    // SAFETY: a variable of the caller.
    let at = unsafe { offset.as_ref() }.copied().unwrap_or(0);
    let Some(room) = size.checked_sub(at) else {
        return INSUFFICIENT_BUFFER;
    };
    // SAFETY: there is this much data.
    let mut r = Reader::new(unsafe { std::slice::from_raw_parts(buffer.add(at), room) });
    let rc = match parse(&mut r) {
        Ok(v) if wanted => store(v),
        Ok(_) => 0,
        Err(e) => return e.0,
    };
    if rc == 0 && !offset.is_null() {
        // SAFETY: as before.
        unsafe { *offset = at + r.offset() };
    }
    rc
}

/// Integers, which are passed as they are
macro_rules! integers {
    ($($marshal:ident, $unmarshal:ident, $type:ident, $read:ident, $put:expr;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $marshal(v: $type, buffer: *mut u8, size: usize, offset: *mut usize) -> u32 {
            if INSIDE.get() {
                let f = original(stringify!($marshal));
                // SAFETY: the function of the same name.
                return unsafe { transmute::<*mut c_void, unsafe extern "C" fn($type, *mut u8, usize, *mut usize) -> u32>(f)(v, buffer, size, offset) };
            }
            trace();
            let mut out = Vec::new();
            $put(&mut out, v);
            // SAFETY: the arguments of the caller.
            unsafe { write(&out, buffer, size, offset) }
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $unmarshal(buffer: *const u8, size: usize, offset: *mut usize, dest: *mut $type) -> u32 {
            if INSIDE.get() {
                let f = original(stringify!($unmarshal));
                // SAFETY: the function of the same name.
                return unsafe { transmute::<*mut c_void, unsafe extern "C" fn(*const u8, usize, *mut usize, *mut $type) -> u32>(f)(buffer, size, offset, dest) };
            }
            trace();
            // SAFETY: the arguments of the caller.
            unsafe {
                read(buffer, size, offset, !dest.is_null(), |r| r.$read(), |v| {
                    dest.write(v);
                    0
                })
            }
        }
    )*};
}

integers! {
    Tss2_MU_UINT8_Marshal, Tss2_MU_UINT8_Unmarshal, u8, u8, Vec::push;
    Tss2_MU_UINT16_Marshal, Tss2_MU_UINT16_Unmarshal, u16, u16, put_u16;
    Tss2_MU_UINT32_Marshal, Tss2_MU_UINT32_Unmarshal, u32, u32, put_u32;
    Tss2_MU_UINT64_Marshal, Tss2_MU_UINT64_Unmarshal, u64, u64, put_u64;
    Tss2_MU_TPMA_ALGORITHM_Marshal, Tss2_MU_TPMA_ALGORITHM_Unmarshal, u32, u32, put_u32;
    Tss2_MU_TPMA_SESSION_Marshal, Tss2_MU_TPMA_SESSION_Unmarshal, u8, u8, Vec::push;
}

type Void = *const c_void;

/// What C has written, read and written by ours: `parse` and `bytes`.
unsafe fn marshal<T>(
    by_c: impl FnOnce(*mut u8, usize, *mut usize) -> u32,
    buffer: *mut u8,
    size: usize,
    offset: *mut usize,
    parse: impl FnOnce(&mut Reader<'_>) -> Result<T>,
    bytes: impl FnOnce(T) -> Vec<u8>,
) -> u32 {
    if buffer.is_null() && offset.is_null() {
        return BAD_REFERENCE;
    }
    let mut data = vec![0; STRUCTURE_SIZE];
    let mut n = 0;
    let rc = inside(|| by_c(data.as_mut_ptr(), data.len(), &raw mut n));
    if rc != 0 {
        return rc;
    }
    let mut r = Reader::new(&data[..n]);
    match parse(&mut r) {
        Ok(v) => {
            assert!(
                r.is_empty(),
                "C has written {} bytes more",
                r.remaining().len()
            );
            // SAFETY: the arguments of the caller.
            unsafe { write(&bytes(v), buffer, size, offset) }
        }
        Err(e) => e.0,
    }
}

type MarshalFn = unsafe extern "C" fn(Void, *mut u8, usize, *mut usize) -> u32;
type UnmarshalFn = unsafe extern "C" fn(*const u8, usize, *mut usize, *mut c_void) -> u32;

/// Structures: how ours are read and written
macro_rules! structures {
    ($($marshal:ident, $unmarshal:ident, $parse:expr, $bytes:expr;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $marshal(src: Void, buffer: *mut u8, size: usize, offset: *mut usize) -> u32 {
            let f = original(stringify!($marshal));
            // SAFETY: the type of the function of the same name.
            let f = unsafe { transmute::<*mut c_void, MarshalFn>(f) };
            if INSIDE.get() || src.is_null() {
                // SAFETY: the arguments of the caller.
                return unsafe { f(src, buffer, size, offset) };
            }
            trace();
            // SAFETY: the arguments of the caller.
            unsafe { marshal(|b, s, o| f(src, b, s, o), buffer, size, offset, $parse, $bytes) }
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $unmarshal(buffer: *const u8, size: usize, offset: *mut usize, dest: *mut c_void) -> u32 {
            let f = original(stringify!($unmarshal));
            // SAFETY: the type of the function of the same name.
            let f = unsafe { transmute::<*mut c_void, UnmarshalFn>(f) };
            if INSIDE.get() {
                // SAFETY: the arguments of the caller.
                return unsafe { f(buffer, size, offset, dest) };
            }
            trace();
            let store = |v| {
                let data = ($bytes)(v);
                let mut n = 0;
                // SAFETY: the structure that belongs to this function.
                let rc = inside(|| unsafe { f(data.as_ptr(), data.len(), &raw mut n, dest) });
                assert!(rc != 0 || n == data.len(), "C has not read all");
                rc
            };
            // SAFETY: the arguments of the caller.
            unsafe { read(buffer, size, offset, !dest.is_null(), $parse, store) }
        }
    )*};
}

fn plain(v: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::new();
    mu::put_2b(&mut out, &v);
    out
}

fn digests(v: Vec<Vec<u8>>) -> Vec<u8> {
    let mut out = Vec::new();
    put_digest_list(&mut out, &v);
    out
}

fn parms(r: &mut Reader<'_>) -> Result<TpmuPublicParms> {
    let alg = r.u16()?;
    unmarshal_public_parms(r, alg)
}

fn parms_bytes(v: TpmuPublicParms) -> Vec<u8> {
    let mut out = v.alg().to_be_bytes().to_vec();
    v.marshal(&mut out);
    out
}

structures! {
    Tss2_MU_TPM2B_DIGEST_Marshal, Tss2_MU_TPM2B_DIGEST_Unmarshal, |r: &mut Reader<'_>| r.tpm2b(TPM2B_DIGEST_MAX), plain;
    Tss2_MU_TPM2B_ECC_POINT_Marshal, Tss2_MU_TPM2B_ECC_POINT_Unmarshal, unmarshal_2b::<TpmsEccPoint>, |v| marshal_2b(&v);
    Tss2_MU_TPM2B_PUBLIC_Marshal, Tss2_MU_TPM2B_PUBLIC_Unmarshal, unmarshal_2b::<TpmtPublic>, |v| marshal_2b(&v);
    Tss2_MU_TPML_DIGEST_Marshal, Tss2_MU_TPML_DIGEST_Unmarshal,
        |r: &mut Reader<'_>| r.tpml(TPML_DIGEST_MAX, |r| r.tpm2b(TPM2B_DIGEST_MAX)), digests;
    Tss2_MU_TPML_PCR_SELECTION_Marshal, Tss2_MU_TPML_PCR_SELECTION_Unmarshal, TpmlPcrSelection::unmarshal, |v: TpmlPcrSelection| v.to_bytes();
    Tss2_MU_TPMT_PUBLIC_Marshal, Tss2_MU_TPMT_PUBLIC_Unmarshal, TpmtPublic::unmarshal, |v: TpmtPublic| v.to_bytes();
    Tss2_MU_TPMT_PUBLIC_PARMS_Marshal, Tss2_MU_TPMT_PUBLIC_PARMS_Unmarshal, parms, parms_bytes;
    Tss2_MU_TPMT_SIGNATURE_Marshal, Tss2_MU_TPMT_SIGNATURE_Unmarshal, TpmtSignature::unmarshal, |v: TpmtSignature| v.to_bytes();
    Tss2_MU_TPMT_TK_CREATION_Marshal, Tss2_MU_TPMT_TK_CREATION_Unmarshal, TpmtTicket::unmarshal, |v: TpmtTicket| v.to_bytes();
}

/// Unions, where the algorithm that selects is an argument. Ours has it in front.
macro_rules! unions {
    ($($marshal:ident, $unmarshal:ident, $type:ident;)*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $marshal(src: Void, selector: u32, buffer: *mut u8, size: usize, offset: *mut usize) -> u32 {
            let f = original(stringify!($marshal));
            // SAFETY: the type of the function of the same name.
            let f = unsafe { transmute::<*mut c_void, unsafe extern "C" fn(Void, u32, *mut u8, usize, *mut usize) -> u32>(f) };
            if INSIDE.get() || src.is_null() {
                // SAFETY: the arguments of the caller.
                return unsafe { f(src, selector, buffer, size, offset) };
            }
            trace();
            let by_c = |b: *mut u8, s, o: *mut usize| unsafe {
                b.copy_from((selector as u16).to_be_bytes().as_ptr(), 2);
                *o = 2;
                f(src, selector, b, s, o)
            };
            // SAFETY: the arguments of the caller.
            unsafe { marshal(by_c, buffer, size, offset, $type::unmarshal, |v| v.to_bytes().split_off(2)) }
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $unmarshal(buffer: *const u8, size: usize, offset: *mut usize, selector: u32, dest: *mut c_void) -> u32 {
            let f = original(stringify!($unmarshal));
            // SAFETY: the type of the function of the same name.
            let f = unsafe { transmute::<*mut c_void, unsafe extern "C" fn(*const u8, usize, *mut usize, u32, *mut c_void) -> u32>(f) };
            if INSIDE.get() {
                // SAFETY: the arguments of the caller.
                return unsafe { f(buffer, size, offset, selector, dest) };
            }
            trace();
            let parse = |r: &mut Reader<'_>| {
                let data = [&(selector as u16).to_be_bytes(), r.remaining()].concat();
                let mut whole = Reader::new(&data);
                let v = whole.get::<$type>()?;
                r.bytes(whole.offset() - 2)?;
                Ok(v)
            };
            let store = |v: $type| {
                let data = v.to_bytes().split_off(2);
                let mut n = 0;
                // SAFETY: the union that belongs to this function.
                inside(|| unsafe { f(data.as_ptr(), data.len(), &raw mut n, selector, dest) })
            };
            // SAFETY: the arguments of the caller.
            unsafe { read(buffer, size, offset, !dest.is_null(), parse, store) }
        }
    )*};
}

unions! {
    Tss2_MU_TPMU_HA_Marshal, Tss2_MU_TPMU_HA_Unmarshal, TpmtHa;
    Tss2_MU_TPMU_SIGNATURE_Marshal, Tss2_MU_TPMU_SIGNATURE_Unmarshal, TpmtSignature;
}

/// Ours are only read.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn Tss2_MU_TPMS_CAPABILITY_DATA_Unmarshal(
    buffer: *const u8,
    size: usize,
    offset: *mut usize,
    dest: *mut c_void,
) -> u32 {
    let f = original("Tss2_MU_TPMS_CAPABILITY_DATA_Unmarshal");
    // SAFETY: the type of the function of the same name.
    let f = unsafe { transmute::<*mut c_void, UnmarshalFn>(f) };
    if INSIDE.get() {
        // SAFETY: the arguments of the caller.
        return unsafe { f(buffer, size, offset, dest) };
    }
    trace();
    let parse = |r: &mut Reader<'_>| {
        let capability = r.clone().u32()?;
        r.get::<TpmuCapabilities>()
            .map(|v| capability_data(capability, &v))
    };
    let store = |data: Vec<u8>| {
        let mut n = 0;
        // SAFETY: the structure that belongs to this function.
        inside(|| unsafe { f(data.as_ptr(), data.len(), &raw mut n, dest) })
    };
    // SAFETY: the arguments of the caller.
    unsafe { read(buffer, size, offset, !dest.is_null(), parse, store) }
}

thread_local! {
    /// The caller gets a string that lasts until the next call.
    static TEXT: RefCell<CString> = RefCell::default();
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn Tss2_RC_Decode(rc: u32) -> *const c_char {
    trace();
    TEXT.replace(CString::new(Tss2Rc(rc).to_string()).unwrap());
    TEXT.with_borrow(|t| t.as_ptr())
}
