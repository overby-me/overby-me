//! `p11_rpc_server_handle()` for p11-kit's own tests, see `tests/upstream.rs`: they send what p11-kit's client has made of a call directly to this
//! function. Preloaded there, and never installed.

#![allow(clippy::missing_safety_doc)]

use std::ffi::{c_int, c_void};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicPtr, Ordering};

use sd_pkcs11::capi::{CK_FUNCTION_LIST, CK_RV};
use sd_pkcs11::{Library, answer};

/// `p11_buffer` of p11-kit's buffer.h
#[repr(C)]
pub struct Buffer {
    data: *mut c_void,
    len: usize,
    flags: c_int,
    size: usize,
    realloc: Option<unsafe extern "C" fn(*mut c_void, usize) -> *mut c_void>,
    free: Option<unsafe extern "C" fn(*mut c_void)>,
}

type Function =
    unsafe extern "C" fn(*mut c_void, usize, usize, usize, usize, usize, usize) -> CK_RV;

/// `CK_X_FUNCTION_LIST`: functions that get this list as another argument in front. One request is answered after the other.
static LIST: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// Function `N` of that list, called as one of an ordinary module.
unsafe extern "C" fn call<const N: usize>(
    a: usize,
    b: usize,
    c: usize,
    d: usize,
    e: usize,
    f: usize,
) -> CK_RV {
    let list = LIST.load(Ordering::Relaxed);
    // SAFETY: the list has this many functions, and their arguments are numbers and pointers. Those that are too many do no harm on x86-64.
    unsafe { (*list.cast::<Function>().add(N))(list, a, b, c, d, e, f) }
}

/// Where the functions are in that list, and in the one of a module, which has `C_GetFunctionList()` as the fourth.
fn functions() -> CK_FUNCTION_LIST {
    type Plain = unsafe extern "C" fn(usize, usize, usize, usize, usize, usize) -> CK_RV;
    macro_rules! table {
        ($($n:literal)*) => { [$(($n, call::<$n> as Plain)),*] };
    }
    // SAFETY: no function is a valid value for each of them.
    let mut list = unsafe { std::mem::zeroed::<CK_FUNCTION_LIST>() };
    let words = (&raw mut list).cast::<Plain>();
    for (n, f) in table!(1 2 3 4 5 6 8 12 13 15 18 22 24 26 27 28 33 34 62 64) {
        let place = if n < 4 { n } else { n + 1 };
        // SAFETY: the list has this place, and it is for a function.
        unsafe { words.add(place).write(f) };
    }
    list
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn p11_rpc_server_handle(
    list: *mut c_void,
    request: *mut Buffer,
    response: *mut Buffer,
) -> bool {
    LIST.store(list, Ordering::Relaxed);
    // So that nobody takes a case that never came here for one that has passed.
    if let Some(trace) = std::env::var_os("P11_RPC_SERVER_TRACE") {
        std::fs::write(trace, b"called").unwrap();
    }
    // SAFETY: a buffer with this much data.
    let request =
        unsafe { std::slice::from_raw_parts((*request).data.cast::<u8>(), (*request).len) };
    let mut functions = Box::new(functions());
    let pointer = NonNull::from(&mut *functions).cast();
    // SAFETY: the list has its functions, and is its own owner.
    let library = unsafe { Library::new(pointer, functions) };
    let Some(answer) = answer(&library, request) else {
        return false;
    };
    // SAFETY: a buffer of the caller.
    let response = unsafe { &mut *response };
    if response.size < answer.len() {
        // SAFETY: as p11-kit does it, whose memory this is.
        response.data = unsafe { response.realloc.unwrap()(response.data, answer.len()) };
        response.size = answer.len();
    }
    // SAFETY: there is room for it now.
    unsafe {
        answer
            .as_ptr()
            .copy_to_nonoverlapping(response.data.cast(), answer.len())
    };
    response.len = answer.len();
    true
}
