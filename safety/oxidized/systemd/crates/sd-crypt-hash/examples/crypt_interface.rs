//! `libcrypt.so.1` for libxcrypt's own tests, see `tests/upstream.rs`: `crypt.h` without `crypt_checksalt()`, which systemd does not call, and the
//! private functions for digests that these tests call, as far as ours are the same. What else they call ends them.
//! Never installed.
//!
//! The modules are the files of the crate itself, since nobody else may see them.

#![allow(clippy::missing_safety_doc, dead_code, non_snake_case)]

#[path = "../src/base64.rs"]
mod base64;
#[path = "../src/hash.rs"]
mod hash;
#[path = "../src/md5.rs"]
mod md5;
#[path = "../src/memory.rs"]
mod memory;
#[path = "../src/sm3.rs"]
mod sm3;
#[path = "../src/streebog.rs"]
mod streebog;
#[path = "../src/vector.rs"]
mod vector;
#[path = "../src/yescrypt_kdf.rs"]
mod yescrypt_kdf;

use std::ffi::{CStr, c_char, c_int, c_uint, c_ulong, c_void};
use std::ptr::null_mut;

use hash::{Hash, Hmac, digest, hmac, pbkdf2_sha256};
use md5::Md5;
use sd_basic::random_util::crypto_random_bytes;
use sd_basic::{Errno, Result};
use sha2::{Sha256, Sha512};
use sm3::Sm3;
use streebog::Streebog256;
use yescrypt_kdf::{Parameters, yescrypt_kdf};

const OUTPUT_SIZE: usize = 384;
const GENSALT_OUTPUT_SIZE: usize = 192;

/// `struct crypt_data`: only the result is ours, the rest belongs to the caller or to C's functions.
#[repr(C)]
pub struct CryptData {
    output: [c_char; OUTPUT_SIZE],
    rest: [c_char; 32768 - OUTPUT_SIZE],
}

fn fail(e: Errno) -> *mut c_char {
    // SAFETY: there is one for each thread.
    unsafe { *libc::__errno_location() = e as c_int };
    null_mut()
}

/// Callers of old take the result for a hash whatever happens, so there has to be one that is not the setting.
unsafe fn failure_token(setting: *const c_char, out: *mut c_char, size: c_int) {
    // SAFETY: a string, or NULL. C reads two bytes as well.
    let is_first = unsafe {
        !setting.is_null() && *setting == b'*' as c_char && *setting.add(1) == b'0' as c_char
    };
    let token = if is_first { b"*1\0" } else { b"*0\0" };
    let token = match size {
        3.. => &token[..],
        2 => b"*\0",
        1 => b"\0",
        _ => b"",
    };
    // SAFETY: there is space for `size` bytes.
    unsafe { out.copy_from_nonoverlapping(token.as_ptr().cast(), token.len()) };
}

/// # Safety
///
/// It has to be a string. Tests also give us one that has no end, and expect a crash.
unsafe fn text<'a>(s: *const c_char) -> &'a [u8] {
    // SAFETY: up to the caller.
    unsafe { CStr::from_ptr(s) }.to_bytes()
}

unsafe fn do_crypt(
    phrase: *const c_char,
    setting: *const c_char,
    data: *mut CryptData,
) -> *mut c_char {
    // SAFETY: the structure of the caller, which may be the memory of a string.
    let out = unsafe { &raw mut (*data).output }.cast::<c_char>();
    // Either may be the last result, and in the way of this one. If one is missing nobody looks at the other.
    let copies = (!phrase.is_null() && !setting.is_null())
        // SAFETY: strings.
        .then(|| unsafe { (text(phrase).to_vec(), text(setting).to_vec()) });
    // SAFETY: that is the size of the field. The library only looks at the setting here, which is a string still.
    unsafe {
        let mut token = [0; 3];
        failure_token(setting, token.as_mut_ptr(), 3);
        out.write_bytes(0, OUTPUT_SIZE);
        out.copy_from_nonoverlapping(token.as_ptr(), 3);
    }
    let Some((phrase, setting)) = copies else {
        return fail(Errno::EINVAL);
    };
    let hash = str::from_utf8(&setting)
        .map_err(|_e| Errno::EINVAL)
        .and_then(|setting| sd_crypt_hash::crypt(&phrase, setting));
    match hash {
        Ok(hash) => {
            assert!(hash.len() < OUTPUT_SIZE);
            // SAFETY: it fits in, and there are zeros behind it.
            unsafe { out.copy_from_nonoverlapping(hash.as_ptr().cast(), hash.len()) };
            out
        }
        Err(e) => fail(e),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_r(
    phrase: *const c_char,
    setting: *const c_char,
    data: *mut CryptData,
) -> *mut c_char {
    // SAFETY: up to the caller.
    unsafe { do_crypt(phrase, setting, data) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt(phrase: *const c_char, setting: *const c_char) -> *mut c_char {
    static mut DATA: CryptData = CryptData {
        output: [0; OUTPUT_SIZE],
        rest: [0; 32768 - OUTPUT_SIZE],
    };
    // SAFETY: the function is not for several threads.
    unsafe { do_crypt(phrase, setting, &raw mut DATA) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_rn(
    phrase: *const c_char,
    setting: *const c_char,
    data: *mut c_void,
    size: c_int,
) -> *mut c_char {
    if (size as usize) < size_of::<CryptData>() || size < 0 {
        // SAFETY: up to the caller.
        unsafe { failure_token(setting, data.cast(), size) };
        return fail(Errno::ERANGE);
    }
    // SAFETY: as large as the structure.
    unsafe { do_crypt(phrase, setting, data.cast()) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_ra(
    phrase: *const c_char,
    setting: *const c_char,
    data: *mut *mut c_void,
    size: *mut c_int,
) -> *mut c_char {
    // SAFETY: memory from malloc() with its size, or NULL.
    unsafe {
        if (*data).is_null() || *size < size_of::<CryptData>() as c_int {
            libc::free(*data);
            *data = libc::calloc(1, size_of::<CryptData>());
            *size = size_of::<CryptData>() as c_int;
        }
        do_crypt(phrase, setting, (*data).cast())
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_gensalt_rn(
    prefix: *const c_char,
    count: c_ulong,
    random: *const c_char,
    n_random: c_int,
    out: *mut c_char,
    size: c_int,
) -> *mut c_char {
    let copy = if prefix.is_null() {
        sd_crypt_hash::PREFERRED_METHOD.as_bytes().to_vec()
    } else {
        // SAFETY: a string, which may be the last result, and in the way of this one.
        unsafe { text(prefix) }.to_vec()
    };
    // SAFETY: up to the caller.
    unsafe { failure_token(prefix, out, size) };
    if size < 3 {
        return fail(Errno::ERANGE);
    }
    let salt = || -> Result<String> {
        let prefix = str::from_utf8(&copy).map_err(|_e| Errno::EINVAL)?;
        let salt = if random.is_null() && count == 0 {
            sd_crypt_hash::gensalt(prefix)?
        } else if random.is_null() {
            // Ours leaves this to the caller. No method takes more.
            let mut random = [0; 16];
            crypto_random_bytes(&mut random)?;
            sd_crypt_hash::gensalt_with(prefix, count, &random)?
        } else {
            // SAFETY: the bytes of the caller.
            let random = unsafe { std::slice::from_raw_parts(random.cast(), n_random as usize) };
            sd_crypt_hash::gensalt_with(prefix, count, random)?
        };
        if salt.len() < size as usize {
            Ok(salt)
        } else {
            Err(Errno::ERANGE)
        }
    };
    match salt() {
        Ok(salt) => {
            // SAFETY: there is space for it, and for the end.
            unsafe {
                out.copy_from_nonoverlapping(salt.as_ptr().cast(), salt.len());
                *out.add(salt.len()) = 0;
            }
            out
        }
        Err(e) => fail(e),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_gensalt(
    prefix: *const c_char,
    count: c_ulong,
    random: *const c_char,
    n_random: c_int,
) -> *mut c_char {
    static mut OUTPUT: [c_char; GENSALT_OUTPUT_SIZE] = [0; GENSALT_OUTPUT_SIZE];
    // SAFETY: the function is not for several threads.
    unsafe {
        crypt_gensalt_rn(
            prefix,
            count,
            random,
            n_random,
            (&raw mut OUTPUT).cast(),
            GENSALT_OUTPUT_SIZE as c_int,
        )
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn crypt_gensalt_ra(
    prefix: *const c_char,
    count: c_ulong,
    random: *const c_char,
    n_random: c_int,
) -> *mut c_char {
    // SAFETY: the memory is as large as it says, and the caller frees it.
    unsafe {
        let out = libc::malloc(GENSALT_OUTPUT_SIZE).cast::<c_char>();
        let salt = crypt_gensalt_rn(
            prefix,
            count,
            random,
            n_random,
            out,
            GENSALT_OUTPUT_SIZE as c_int,
        );
        if salt.is_null() {
            libc::free(out.cast());
        }
        salt
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn crypt_preferred_method() -> *const c_char {
    assert_eq!(sd_crypt_hash::PREFERRED_METHOD, "$y$");
    c"$y$".as_ptr()
}

/// Only the tests use it. The rest of the memory is zeros.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _crypt_strcpy_or_abort(
    out: *mut c_char,
    size: usize,
    s: *const c_char,
) -> usize {
    // SAFETY: a string, and memory with its size.
    unsafe {
        let len = text(s).len();
        assert!(len < size);
        out.write_bytes(0, size);
        out.copy_from_nonoverlapping(s, len);
        len
    }
}

/// # Safety
///
/// There have to be so many bytes, whatever the pointer is if there are none.
unsafe fn bytes<'a>(data: *const c_void, len: usize) -> &'a [u8] {
    if len == 0 {
        return &[];
    }
    // SAFETY: up to the caller.
    unsafe { std::slice::from_raw_parts(data.cast(), len) }
}

unsafe fn store<const N: usize>(out: *mut u8, hash: &[u8; N]) {
    // SAFETY: up to the caller.
    unsafe { out.copy_from_nonoverlapping(hash.as_ptr(), N) }
}

/// The structures of C have other sizes than ours. All have space for a pointer, though.
macro_rules! context {
    ($type:ty, $init:ident, $update:ident, $finish:ident) => {
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $init(context: *mut *mut $type) {
            // SAFETY: memory of the caller.
            unsafe { *context = Box::into_raw(Box::default()) };
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $update(
            context: *mut *mut $type,
            data: *const c_void,
            len: usize,
        ) {
            // SAFETY: from the function above, and bytes of the caller.
            unsafe { Hash::update(&mut **context, bytes(data, len)) };
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $finish(out: *mut u8, context: *mut *mut $type) {
            // SAFETY: as above, and it is over with it now.
            unsafe { store(out, &Hash::finish(*Box::from_raw(*context))) };
        }
    };
}

context!(Md5, _crypt_MD5_Init, _crypt_MD5_Update, _crypt_MD5_Final);
context!(Sm3, _crypt_sm3_init, _crypt_sm3_update, _crypt_sm3_final);
context!(
    Sha256,
    _crypt_SHA256_Init,
    _crypt_SHA256_Update,
    _crypt_SHA256_Final
);
context!(
    Sha512,
    _crypt_SHA512_Init,
    _crypt_SHA512_Update,
    _crypt_SHA512_Final
);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _crypt_sm3_buf(data: *const c_void, len: usize, out: *mut u8) {
    // SAFETY: up to the caller.
    unsafe { store(out, &digest::<Sm3>(&[bytes(data, len)])) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _crypt_SHA256_Buf(data: *const c_void, len: usize, out: *mut u8) {
    // SAFETY: up to the caller.
    unsafe { store(out, &digest::<Sha256>(&[bytes(data, len)])) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _crypt_SHA512_Buf(data: *const c_void, len: usize, out: *mut u8) {
    // SAFETY: up to the caller.
    unsafe { store(out, &digest::<Sha512>(&[bytes(data, len)])) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _crypt_sm3_hmac_buf(
    data: *const c_void,
    len: usize,
    key: *const c_void,
    key_len: usize,
    out: *mut u8,
) {
    // SAFETY: up to the caller.
    unsafe { store(out, &hmac::<Sm3>(bytes(key, key_len), bytes(data, len))) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _crypt_HMAC_SHA256_Buf(
    key: *const c_void,
    key_len: usize,
    data: *const c_void,
    len: usize,
    out: *mut u8,
) {
    // SAFETY: up to the caller.
    unsafe { store(out, &hmac::<Sha256>(bytes(key, key_len), bytes(data, len))) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _crypt_HMAC_SHA256_Init(
    context: *mut *mut Hmac<Sha256>,
    key: *const c_void,
    len: usize,
) {
    // SAFETY: up to the caller.
    unsafe { *context = Box::into_raw(Box::new(Hmac::new(bytes(key, len)))) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _crypt_HMAC_SHA256_Update(
    context: *mut *mut Hmac<Sha256>,
    data: *const c_void,
    len: usize,
) {
    // SAFETY: from the function above, and bytes of the caller.
    unsafe { (**context).update(bytes(data, len)) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _crypt_HMAC_SHA256_Final(out: *mut u8, context: *mut *mut Hmac<Sha256>) {
    // SAFETY: as above, and it is over with it now.
    unsafe { store(out, &Box::from_raw(*context).finish()) };
}

/// Ours only does one iteration, which is all that scrypt needs. Any other number ends the test.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _crypt_PBKDF2_SHA256(
    password: *const c_void,
    password_len: usize,
    salt: *const c_void,
    salt_len: usize,
    iterations: u64,
    out: *mut u8,
    len: usize,
) {
    if iterations != 1 {
        std::process::exit(ABSENT);
    }
    // SAFETY: up to the caller.
    unsafe {
        let out = std::slice::from_raw_parts_mut(out, len);
        pbkdf2_sha256(bytes(password, password_len), bytes(salt, salt_len), out);
    }
}

/// How a test ends when it wants something that ours does not have.
const ABSENT: c_int = 78;

macro_rules! absent {
    ($($name:ident)+) => { $(
        #[unsafe(no_mangle)]
        pub extern "C" fn $name() -> c_int {
            std::process::exit(ABSENT);
        }
    )+ };
}

// Digests of 512 bits, and what yescrypt has for a ROM, for settings, and for encrypted hashes.
absent! {
    _crypt_GOST34112012_Init
    _crypt_GOST34112012_Update
    _crypt_GOST34112012_Final
    _crypt_yescrypt
    _crypt_yescrypt_digest_shared
    _crypt_yescrypt_encode_params
    _crypt_yescrypt_free_shared
    _crypt_yescrypt_init_shared
    _crypt_yescrypt_r
    _crypt_yescrypt_reencrypt
}

/// `gost_hash256()` takes a structure to work in, which is not needed here.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _crypt_gost_hash256(
    data: *const c_void,
    len: usize,
    out: *mut u8,
    _context: *mut c_void,
) {
    // SAFETY: up to the caller.
    unsafe { store(out, &digest::<Streebog256>(&[bytes(data, len)])) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _crypt_gost_hmac256(
    key: *const c_void,
    key_len: usize,
    data: *const c_void,
    len: usize,
    out: *mut u8,
    _context: *mut c_void,
) {
    // SAFETY: up to the caller.
    unsafe {
        store(
            out,
            &hmac::<Streebog256>(bytes(key, key_len), bytes(data, len)),
        )
    };
}

/// `yescrypt_params_t`
#[repr(C)]
pub struct CParameters {
    flags: u32,
    n: u64,
    r: c_uint,
    p: c_uint,
    t: c_uint,
    g: c_uint,
    n_rom: u64,
}

#[unsafe(no_mangle)]
pub extern "C" fn _crypt_yescrypt_init_local(_local: *mut c_void) -> c_int {
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn _crypt_yescrypt_free_local(_local: *mut c_void) -> c_int {
    0
}

/// Ours has a result of 32 bytes. They do not depend on how many the caller wants, so the rest is zeros here.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _crypt_yescrypt_kdf(
    shared: *const c_void,
    _local: *mut c_void,
    password: *const c_void,
    password_len: usize,
    salt: *const c_void,
    salt_len: usize,
    parameters: *const CParameters,
    out: *mut u8,
    len: usize,
) -> c_int {
    // SAFETY: up to the caller.
    let (c, password, salt, out) = unsafe {
        let out = std::slice::from_raw_parts_mut(out, len);
        (
            &*parameters,
            bytes(password, password_len),
            bytes(salt, salt_len),
            out,
        )
    };
    if !shared.is_null() || c.g != 0 || c.n_rom != 0 {
        return -1;
    }
    let parameters = Parameters {
        flags: c.flags,
        n: c.n,
        r: c.r,
        p: c.p,
        t: c.t,
    };
    let Ok(hash) = yescrypt_kdf(password, salt, &parameters) else {
        return -1;
    };
    out.fill(0);
    let n = len.min(hash.len());
    out[..n].copy_from_slice(&hash[..n]);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn _crypt_crypto_scrypt(
    password: *const c_void,
    password_len: usize,
    salt: *const c_void,
    salt_len: usize,
    n: u64,
    r: c_uint,
    p: c_uint,
    out: *mut u8,
    len: usize,
) -> c_int {
    let c = CParameters {
        flags: 0,
        n,
        r,
        p,
        t: 0,
        g: 0,
        n_rom: 0,
    };
    // SAFETY: up to the caller.
    unsafe {
        _crypt_yescrypt_kdf(
            null_mut(),
            null_mut(),
            password,
            password_len,
            salt,
            salt_len,
            &raw const c,
            out,
            len,
        )
    }
}
