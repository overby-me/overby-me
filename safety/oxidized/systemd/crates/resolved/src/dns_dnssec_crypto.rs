//! `src/resolve/resolved-dns-dnssec-crypto.h`: signatures and digests of raw keys and data, by the functions of libcrypto that
//! sd-shared has no use for.

use std::ffi::{CStr, c_char, c_int, c_uchar, c_uint, c_ulong, c_void};
use std::ptr::{null, null_mut};
use std::sync::OnceLock;

use sd_basic::dlfcn_util::{Library, load_once};
use sd_basic::{Errno, Result, log_debug, log_warning_errno_field};

const EVP_PKEY_RSA: c_int = 6;
const EVP_PKEY_EC: c_int = 408;
const EVP_PKEY_ED25519: c_int = 1087;
const EVP_PKEY_PUBLIC_KEY: c_int = 0x02 | 0x04 | 0x80;
const EVP_MAX_MD_SIZE: usize = 64;
const RSA_PKCS1_PADDING: c_int = 1;

#[allow(non_camel_case_types)]
enum EVP_MD {}
#[allow(non_camel_case_types)]
enum EVP_MD_CTX {}
#[allow(non_camel_case_types)]
enum EVP_PKEY {}
#[allow(non_camel_case_types)]
enum EVP_PKEY_CTX {}

/// As in `openssl/core.h`. A list of them ends with an empty one.
#[repr(C)]
#[allow(non_camel_case_types)]
struct OSSL_PARAM {
    key: *const c_char,
    data_type: c_uint,
    data: *const c_void,
    data_size: usize,
    return_size: usize,
}

const OSSL_PARAM_UNSIGNED_INTEGER: c_uint = 2;
const OSSL_PARAM_UTF8_STRING: c_uint = 4;
const OSSL_PARAM_OCTET_STRING: c_uint = 5;

impl OSSL_PARAM {
    const END: Self = Self {
        key: null(),
        data_type: 0,
        data: null(),
        data_size: 0,
        return_size: 0,
    };

    /// The data has to live as long as the parameter is used.
    fn new(key: &'static CStr, data_type: c_uint, data: &[u8]) -> Self {
        Self {
            key: key.as_ptr(),
            data_type,
            data: data.as_ptr().cast(),
            data_size: data.len(),
            return_size: usize::MAX,
        }
    }
}

macro_rules! symbols {
    ($($symbol:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)+) => {
        #[allow(non_snake_case)]
        struct LibCrypto { $($symbol: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)+ }

        impl LibCrypto {
            fn load(library: &Library) -> Result<Self> {
                Ok(Self { $($symbol: {
                    let p = library.symbol(stringify!($symbol), sd_basic::log::LOG_DEBUG)?;
                    // SAFETY: the declaration is that of the library's header.
                    unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(p) }
                },)+ })
            }
        }
    };
}

// Pointers to an ENGINE or a library context are always NULL, and declared as c_void.
symbols! {
    ERR_error_string_n: fn(c_ulong, *mut c_char, usize);
    ERR_get_error: fn() -> c_ulong;
    EVP_DigestFinal_ex: fn(*mut EVP_MD_CTX, *mut c_uchar, *mut c_uint) -> c_int;
    EVP_DigestInit_ex: fn(*mut EVP_MD_CTX, *const EVP_MD, *mut c_void) -> c_int;
    EVP_DigestUpdate: fn(*mut EVP_MD_CTX, *const c_void, usize) -> c_int;
    EVP_DigestVerify: fn(*mut EVP_MD_CTX, *const c_uchar, usize, *const c_uchar, usize) -> c_int;
    EVP_DigestVerifyInit: fn(*mut EVP_MD_CTX, *mut *mut EVP_PKEY_CTX, *const EVP_MD, *mut c_void, *mut EVP_PKEY) -> c_int;
    EVP_MD_CTX_free: fn(*mut EVP_MD_CTX);
    EVP_MD_CTX_new: fn() -> *mut EVP_MD_CTX;
    EVP_PKEY_CTX_free: fn(*mut EVP_PKEY_CTX);
    EVP_PKEY_CTX_new: fn(*mut EVP_PKEY, *mut c_void) -> *mut EVP_PKEY_CTX;
    EVP_PKEY_CTX_new_id: fn(c_int, *mut c_void) -> *mut EVP_PKEY_CTX;
    EVP_PKEY_CTX_set_rsa_padding: fn(*mut EVP_PKEY_CTX, c_int) -> c_int;
    EVP_PKEY_CTX_set_signature_md: fn(*mut EVP_PKEY_CTX, *const EVP_MD) -> c_int;
    EVP_PKEY_free: fn(*mut EVP_PKEY);
    EVP_PKEY_fromdata: fn(*mut EVP_PKEY_CTX, *mut *mut EVP_PKEY, c_int, *const OSSL_PARAM) -> c_int;
    EVP_PKEY_fromdata_init: fn(*mut EVP_PKEY_CTX) -> c_int;
    EVP_PKEY_get_size: fn(*const EVP_PKEY) -> c_int;
    EVP_PKEY_new_raw_public_key: fn(c_int, *mut c_void, *const c_uchar, usize) -> *mut EVP_PKEY;
    EVP_PKEY_public_check: fn(*mut EVP_PKEY_CTX) -> c_int;
    EVP_PKEY_verify: fn(*mut EVP_PKEY_CTX, *const c_uchar, usize, *const c_uchar, usize) -> c_int;
    EVP_PKEY_verify_init: fn(*mut EVP_PKEY_CTX) -> c_int;
    EVP_sha1: fn() -> *const EVP_MD;
    EVP_sha256: fn() -> *const EVP_MD;
    EVP_sha384: fn() -> *const EVP_MD;
    EVP_sha512: fn() -> *const EVP_MD;
}

/// `dlopen_libcrypto(LOG_WARNING)`
fn libcrypto() -> Result<&'static LibCrypto> {
    sd_basic::dlopen_note!("libcrypto.so.4", suggested);
    static CELL: OnceLock<LibCrypto> = OnceLock::new();
    load_once(&CELL, || {
        ["libcrypto.so.4", "libcrypto.so.3"]
            .iter()
            .find_map(|soname| {
                let library = Library::open_verbose(soname, sd_basic::log::LOG_DEBUG).ok()?;
                LibCrypto::load(&library).ok()
            })
            .ok_or_else(|| {
                log_warning_errno_field!(
                    Errno::EOPNOTSUPP,
                    "Neither libcrypto.so.4 nor libcrypto.so.3 could be loaded"
                )
            })
    })
}

/// `EOPNOTSUPP` if there is no libcrypto.
pub fn dlopen_libcrypto() -> Result {
    libcrypto().map(drop)
}

/// `openssl_to_errno()`
fn openssl_to_errno(e: c_ulong) -> Errno {
    const SYSTEM_FLAG: c_ulong = 0x8000_0000;
    if e & SYSTEM_FLAG != 0 {
        return match e & !SYSTEM_FLAG {
            0 => Errno::ENOTRECOVERABLE,
            reason => Errno::from_raw(reason as i32),
        };
    }
    // The reasons that are common to all parts of the library. They have a flag, which is not in the way here.
    match e & 0x7f_ffff & !(0xf << 18) {
        256 => Errno::ENOMEM,
        258 | 262 | 270 => Errno::EINVAL,
        260 | 268 | 269 => Errno::EOPNOTSUPP,
        266 | 267 => Errno::EBADMSG,
        265 => Errno::EINTR,
        _ => Errno::ENOTRECOVERABLE,
    }
}

impl LibCrypto {
    /// `log_openssl_errors(LOG_DEBUG)` if there was no success. The first specific error is the deepest one.
    fn check(&self, success: bool, what: &str) -> Result {
        if success {
            return Ok(());
        }
        let mut ret = None;
        loop {
            // SAFETY: the function takes no arguments.
            let e = unsafe { (self.ERR_get_error)() };
            if e == 0 {
                break;
            }
            let mut buf = [0u8; 512];
            // SAFETY: the library writes a string into the buffer that is not longer than the size we pass, with a NUL at the end.
            unsafe { (self.ERR_error_string_n)(e, buf.as_mut_ptr().cast(), buf.len()) };
            let text = CStr::from_bytes_until_nul(&buf).unwrap_or_default();
            log_debug!("{what}: {}", text.to_string_lossy());
            if matches!(ret, None | Some(Errno::ENOTRECOVERABLE)) {
                ret = Some(openssl_to_errno(e));
            }
        }
        Err(ret.unwrap_or_else(|| {
            log_debug!("{what}: No OpenSSL errors.");
            Errno::ENOTRECOVERABLE
        }))
    }

    /// For a digest.
    fn md_ctx(&self) -> Result<Owned<EVP_MD_CTX>> {
        // SAFETY: the function takes no arguments, and what it returns is ours.
        let ctx = unsafe { (self.EVP_MD_CTX_new)() };
        Owned::new(ctx, self.EVP_MD_CTX_free)
    }

    /// For checking a signature with this key.
    fn pkey_ctx(&self, pkey: &Owned<EVP_PKEY>) -> Result<Owned<EVP_PKEY_CTX>> {
        // SAFETY: the key is valid, and the context takes a reference of its own to it. What is returned is ours.
        let ctx = unsafe { (self.EVP_PKEY_CTX_new)(pkey.0, null_mut()) };
        Owned::new(ctx, self.EVP_PKEY_CTX_free)
    }
}

/// An object of the library that is ours, with the function that frees it.
struct Owned<T>(*mut T, unsafe extern "C" fn(*mut T));

impl<T> Owned<T> {
    /// `ENOMEM` for NULL.
    fn new(p: *mut T, free: unsafe extern "C" fn(*mut T)) -> Result<Self> {
        if p.is_null() {
            return Err(Errno::ENOMEM);
        }
        Ok(Self(p, free))
    }
}

impl<T> Drop for Owned<T> {
    fn drop(&mut self) {
        // SAFETY: nobody else owns the object, and the function is the one for its type.
        unsafe { (self.1)(self.0) };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Digest {
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

impl Digest {
    /// In bytes.
    pub fn size(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }

    fn md(self, lib: &LibCrypto) -> *const EVP_MD {
        let f = match self {
            Self::Sha1 => lib.EVP_sha1,
            Self::Sha256 => lib.EVP_sha256,
            Self::Sha384 => lib.EVP_sha384,
            Self::Sha512 => lib.EVP_sha512,
        };
        // SAFETY: takes nothing and returns a constant.
        unsafe { f() }
    }
}

/// `dnssec_verify_errno()`: callers take `EOPNOTSUPP` for an algorithm that is not supported, which makes an answer insecure but
/// not invalid. A failure of the library with an algorithm that is supported must not look like that.
pub fn dnssec_verify_errno(e: Errno) -> Errno {
    match e {
        Errno::EOPNOTSUPP => Errno::EIO,
        e => e,
    }
}

/// The digest of all of `data`, one after the other. `EOPNOTSUPP` if this system does not allow the algorithm.
pub fn digest(algorithm: Digest, data: &[&[u8]]) -> Result<Vec<u8>> {
    let lib = libcrypto()?;
    let ctx = lib.md_ctx()?;
    // SAFETY: the context is valid, and the algorithm is a constant of the library. There does not have to be an engine.
    let r = unsafe { (lib.EVP_DigestInit_ex)(ctx.0, algorithm.md(lib), null_mut()) };
    if r <= 0 {
        return Err(Errno::EOPNOTSUPP);
    }
    for d in data {
        // SAFETY: the context is initialized, and the size is that of the slice.
        let r = unsafe { (lib.EVP_DigestUpdate)(ctx.0, d.as_ptr().cast(), d.len()) };
        lib.check(r > 0, "Failed to update digest")
            .map_err(dnssec_verify_errno)?;
    }
    let mut hash = [0; EVP_MAX_MD_SIZE];
    let mut size = 0;
    // SAFETY: the context is initialized, and the buffer has room for any digest.
    let r = unsafe { (lib.EVP_DigestFinal_ex)(ctx.0, hash.as_mut_ptr(), &raw mut size) };
    lib.check(r > 0, "Failed to finalize digest")
        .map_err(dnssec_verify_errno)?;
    Ok(hash[..size as usize].to_vec())
}

/// The public key of this type with these parameters, the last of which is `OSSL_PARAM::END`.
fn public_key(
    lib: &LibCrypto,
    type_: c_int,
    params: &[OSSL_PARAM],
    what: [&str; 2],
) -> Result<Owned<EVP_PKEY>> {
    // SAFETY: only takes a number, and there does not have to be an engine. What is returned is ours.
    let ctx = unsafe { (lib.EVP_PKEY_CTX_new_id)(type_, null_mut()) };
    let ctx = Owned::new(ctx, lib.EVP_PKEY_CTX_free)?;
    // SAFETY: the context is valid.
    let r = unsafe { (lib.EVP_PKEY_fromdata_init)(ctx.0) };
    lib.check(r > 0, what[0])?;
    let mut pkey = null_mut();
    // SAFETY: the context is initialized for this. The parameters end with an empty one, and the caller holds what they point to.
    let r = unsafe {
        (lib.EVP_PKEY_fromdata)(ctx.0, &raw mut pkey, EVP_PKEY_PUBLIC_KEY, params.as_ptr())
    };
    // It leaves no key behind if it fails.
    lib.check(r > 0, what[1])?;
    Owned::new(pkey, lib.EVP_PKEY_free)
}

/// Whether the signature is valid. The numbers have the highest byte first. `EINVAL` if the signature has not the size of the key.
pub fn dnssec_rsa_verify_raw(
    hash_algorithm: Digest,
    signature: &[u8],
    hash: &[u8],
    exponent: &[u8],
    modulus: &[u8],
) -> Result<bool> {
    let lib = libcrypto()?;
    let native = |n: &[u8]| {
        let mut n = n.to_vec();
        if cfg!(target_endian = "little") {
            n.reverse();
        }
        n
    };
    let (e, n) = (native(exponent), native(modulus));
    let params = [
        OSSL_PARAM::new(c"e", OSSL_PARAM_UNSIGNED_INTEGER, &e),
        OSSL_PARAM::new(c"n", OSSL_PARAM_UNSIGNED_INTEGER, &n),
        OSSL_PARAM::END,
    ];
    let what = [
        "Failed to initialize key creation",
        "Failed to load RSA public key from raw data",
    ];
    let pkey = public_key(lib, EVP_PKEY_RSA, &params, what)?;

    // SAFETY: the key is valid.
    let size = unsafe { (lib.EVP_PKEY_get_size)(pkey.0) };
    if usize::try_from(size) != Ok(signature.len()) {
        return Err(Errno::EINVAL);
    }
    let ctx = lib.pkey_ctx(&pkey)?;
    // SAFETY: the context is valid, and has a key.
    let r = unsafe { (lib.EVP_PKEY_verify_init)(ctx.0) };
    lib.check(r > 0, "Failed to initialize RSA signature verification")?;
    // SAFETY: the context is initialized, and its key is one for RSA.
    let r = unsafe { (lib.EVP_PKEY_CTX_set_rsa_padding)(ctx.0, RSA_PKCS1_PADDING) };
    lib.check(r > 0, "Failed to set RSA padding")?;
    // SAFETY: the context is initialized, and the algorithm is a constant of the library.
    let r = unsafe { (lib.EVP_PKEY_CTX_set_signature_md)(ctx.0, hash_algorithm.md(lib)) };
    lib.check(r > 0, "Failed to set RSA signature digest")?;
    verify(lib, &ctx, signature, hash)
}

/// The context has to be initialized for this, or else the library returns an error.
fn verify(
    lib: &LibCrypto,
    ctx: &Owned<EVP_PKEY_CTX>,
    signature: &[u8],
    hash: &[u8],
) -> Result<bool> {
    // SAFETY: the context is valid, and the sizes are those of the slices.
    let r = unsafe {
        (lib.EVP_PKEY_verify)(
            ctx.0,
            signature.as_ptr(),
            signature.len(),
            hash.as_ptr(),
            hash.len(),
        )
    };
    lib.check(r >= 0, "Signature verification failed")?;
    Ok(r > 0)
}

/// Both numbers of a signature as the library wants them, in DER.
fn ecdsa_signature_to_der(r: &[u8], s: &[u8]) -> Result<Vec<u8>> {
    let element = |tag: u8, content: &[u8]| -> Result<Vec<u8>> {
        // All that we have fits into the short form.
        let size = u8::try_from(content.len())
            .ok()
            .filter(|n| *n < 0x80)
            .ok_or(Errno::EINVAL)?;
        Ok([&[tag, size][..], content].concat())
    };
    let integer = |n: &[u8]| {
        let zeros = n.iter().take_while(|b| **b == 0).count();
        let n = &n[zeros..];
        // With a leading zero if it would be negative otherwise, or if there is nothing else.
        match n.first() {
            Some(..0x80) => element(2, n),
            _ => element(2, &[&[0][..], n].concat()),
        }
    };
    element(0x30, &[integer(r)?, integer(s)?].concat())
}

/// Whether the signature is valid. `curve` is a name that OpenSSL knows, and `key` an uncompressed point of it.
pub fn dnssec_ecdsa_verify_raw(
    hash_algorithm: Digest,
    curve: &CStr,
    signature_r: &[u8],
    signature_s: &[u8],
    hash: &[u8],
    key: &[u8],
) -> Result<bool> {
    let lib = libcrypto()?;
    let params = [
        OSSL_PARAM::new(c"group", OSSL_PARAM_UTF8_STRING, curve.to_bytes()),
        OSSL_PARAM::new(c"pub", OSSL_PARAM_OCTET_STRING, key),
        OSSL_PARAM::END,
    ];
    let what = [
        "Failed to initialize EC key creation",
        "Failed to load EC public key from raw data",
    ];
    let pkey = public_key(lib, EVP_PKEY_EC, &params, what)?;
    let signature = ecdsa_signature_to_der(signature_r, signature_s)?;

    let ctx = lib.pkey_ctx(&pkey)?;
    // SAFETY: the context is valid, and has a key.
    let r = unsafe { (lib.EVP_PKEY_public_check)(ctx.0) };
    lib.check(r > 0, "EC public key validation failed")?;
    // SAFETY: as above.
    let r = unsafe { (lib.EVP_PKEY_verify_init)(ctx.0) };
    lib.check(r > 0, "Failed to initialize ECDSA signature verification")?;
    // SAFETY: the context is initialized, and the algorithm is a constant of the library.
    let r = unsafe { (lib.EVP_PKEY_CTX_set_signature_md)(ctx.0, hash_algorithm.md(lib)) };
    lib.check(r > 0, "Failed to set ECDSA signature digest")?;
    verify(lib, &ctx, &signature, hash)
}

/// Whether the Ed25519 signature of `data` itself is valid.
pub fn dnssec_eddsa_verify_raw(signature: &[u8], data: &[u8], key: &[u8]) -> Result<bool> {
    let lib = libcrypto()?;
    // SAFETY: the size is that of the slice, which is copied, and there does not have to be an engine. What is returned is ours.
    let pkey = unsafe {
        (lib.EVP_PKEY_new_raw_public_key)(EVP_PKEY_ED25519, null_mut(), key.as_ptr(), key.len())
    };
    lib.check(!pkey.is_null(), "EVP_PKEY_new_raw_public_key failed")?;
    let pkey = Owned::new(pkey, lib.EVP_PKEY_free)?;
    let ctx = lib.md_ctx()?;
    // SAFETY: both are valid. The context makes one for the key, which it frees itself. Ed25519 has no digest to be chosen.
    let r = unsafe { (lib.EVP_DigestVerifyInit)(ctx.0, null_mut(), null(), null_mut(), pkey.0) };
    lib.check(r > 0, "Failed to initialize EdDSA verification")?;
    // SAFETY: the context is initialized, and the sizes are those of the slices.
    let r = unsafe {
        (lib.EVP_DigestVerify)(
            ctx.0,
            signature.as_ptr(),
            signature.len(),
            data.as_ptr(),
            data.len(),
        )
    };
    lib.check(r >= 0, "Signature verification failed")?;
    Ok(r > 0)
}

#[cfg(test)]
#[path = "tests/dns_dnssec_crypto.rs"]
pub mod tests;
