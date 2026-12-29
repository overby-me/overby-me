//! The part of `src/shared/crypto-util.c` that is about PKCS#7 signatures, with the libcrypto of the system.

use std::os::raw::{c_char, c_int, c_long, c_uchar, c_ulong, c_void};
use std::sync::OnceLock;

use sd_basic::dlfcn_util::{Library, load_once};
use sd_basic::log::LOG_DEBUG;
use sd_basic::{Errno, Result};

type Free = unsafe extern "C" fn(*mut c_void);

struct LibCrypto {
    d2i_pkcs7: unsafe extern "C" fn(*mut *mut c_void, *mut *const c_uchar, c_long) -> *mut c_void,
    pkcs7_free: Free,
    pkcs7_verify: unsafe extern "C" fn(
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut c_void,
        *mut c_void,
        c_int,
    ) -> c_int,
    bio_new_mem_buf: unsafe extern "C" fn(*const c_void, c_int) -> *mut c_void,
    bio_free: unsafe extern "C" fn(*mut c_void) -> c_int,
    pem_read_bio_x509: unsafe extern "C" fn(
        *mut c_void,
        *mut *mut c_void,
        *const c_void,
        *mut c_void,
    ) -> *mut c_void,
    x509_free: Free,
    sk_new_null: unsafe extern "C" fn() -> *mut c_void,
    sk_push: unsafe extern "C" fn(*mut c_void, *const c_void) -> c_int,
    sk_free: Free,
    err_get_error: unsafe extern "C" fn() -> c_ulong,
    err_error_string_n: unsafe extern "C" fn(c_ulong, *mut c_char, usize),
}

// The types are those of the fields, and repeating them would not make it safer.
#[allow(clippy::missing_transmute_annotations)]
fn libcrypto(log_level: i32) -> Result<&'static LibCrypto> {
    sd_basic::dlopen_note!("libcrypto.so.4", suggested);
    static CELL: OnceLock<LibCrypto> = OnceLock::new();
    load_once(&CELL, || {
        let Some(library) = ["libcrypto.so.4", "libcrypto.so.3"]
            .iter()
            .find_map(|f| Library::open(f).ok())
        else {
            log_full_errno_field!(
                log_level,
                Errno::EOPNOTSUPP,
                "Neither libcrypto.so.4 nor libcrypto.so.3 could be loaded"
            );
            return Err(Errno::EOPNOTSUPP);
        };
        macro_rules! symbol {
            ($name:literal) => {{
                let p = library.symbol($name, log_level)?;
                // SAFETY: the type of the field is that of the function in the library's headers.
                unsafe { std::mem::transmute::<*mut c_void, _>(p) }
            }};
        }
        Ok(LibCrypto {
            d2i_pkcs7: symbol!("d2i_PKCS7"),
            pkcs7_free: symbol!("PKCS7_free"),
            pkcs7_verify: symbol!("PKCS7_verify"),
            bio_new_mem_buf: symbol!("BIO_new_mem_buf"),
            bio_free: symbol!("BIO_free"),
            pem_read_bio_x509: symbol!("PEM_read_bio_X509"),
            x509_free: symbol!("X509_free"),
            sk_new_null: symbol!("OPENSSL_sk_new_null"),
            sk_push: symbol!("OPENSSL_sk_push"),
            sk_free: symbol!("OPENSSL_sk_free"),
            err_get_error: symbol!("ERR_get_error"),
            err_error_string_n: symbol!("ERR_error_string_n"),
        })
    })
}

/// Loads the library, so that it is there later on, when it may not be possible anymore.
pub fn dlopen_libcrypto(log_level: i32) -> Result {
    libcrypto(log_level).map(drop)
}

/// An object of the library, or null, and how to free it.
struct Object(*mut c_void, Free);

impl Object {
    fn new(p: *mut c_void, free: Free) -> Option<Self> {
        (!p.is_null()).then_some(Self(p, free))
    }
}

impl Drop for Object {
    fn drop(&mut self) {
        // SAFETY: the object was made by the library, this is the function for it, and nobody else has it.
        unsafe { (self.1)(self.0) };
    }
}

struct Bio<'a>(
    *mut c_void,
    &'static LibCrypto,
    std::marker::PhantomData<&'a [u8]>,
);

impl<'a> Bio<'a> {
    fn new(l: &'static LibCrypto, data: &'a [u8]) -> Result<Self> {
        let len = c_int::try_from(data.len()).ok().ok_or(Errno::EFBIG)?;
        // SAFETY: the memory is only read, and borrowed for as long as the object exists.
        let p = unsafe { (l.bio_new_mem_buf)(data.as_ptr().cast(), len) };
        if p.is_null() {
            Err(Errno::ENOMEM)
        } else {
            Ok(Self(p, l, std::marker::PhantomData))
        }
    }
}

impl Drop for Bio<'_> {
    fn drop(&mut self) {
        // SAFETY: made by the library and not used by anybody else.
        unsafe { (self.1.bio_free)(self.0) };
    }
}

fn log_openssl_errors(l: &LibCrypto, message: &str) {
    let mut any = false;
    loop {
        // SAFETY: the queue of errors belongs to this thread.
        let e = unsafe { (l.err_get_error)() };
        if e == 0 {
            break;
        }
        any = true;
        let mut buf = [0u8; 256];
        // SAFETY: the length of the buffer is passed along, and the result is terminated.
        unsafe { (l.err_error_string_n)(e, buf.as_mut_ptr().cast(), buf.len()) };
        let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
        log_debug!("{message}: {}", String::from_utf8_lossy(&buf[..end]));
    }
    if !any {
        log_debug!("{message}: No OpenSSL errors.");
    }
}

/// Whether one of these certificates, given as (name, PEM), made the detached signature of the data. Neither the
/// validity of the certificates is checked nor who issued them.
pub fn pkcs7_verify_detached(
    signature: &[u8],
    data: &[u8],
    certificates: &[(String, Vec<u8>)],
) -> Result<bool> {
    const PKCS7_NOINTERN: c_int = 0x10;
    const PKCS7_NOVERIFY: c_int = 0x20;
    let null: *mut c_void = std::ptr::null_mut();

    let l = libcrypto(LOG_DEBUG)?;
    let mut d = signature.as_ptr();
    let len = c_long::try_from(signature.len()).ok().ok_or(Errno::EFBIG)?;
    // SAFETY: reads at most that many bytes.
    let p7 = unsafe { (l.d2i_pkcs7)(null.cast(), &mut d, len) };
    let Some(p7) = Object::new(p7, l.pkcs7_free) else {
        log_debug!("Failed to parse PKCS7 DER signature data.");
        return Err(Errno::EINVAL);
    };
    let content = Bio::new(l, data)?;

    let mut certs = Vec::new();
    for (name, pem) in certificates {
        let bio = Bio::new(l, pem)?;
        // SAFETY: the BIO is valid, and the other arguments are optional.
        let c = unsafe { (l.pem_read_bio_x509)(bio.0, null.cast(), std::ptr::null(), null) };
        match Object::new(c, l.x509_free) {
            Some(c) => certs.push(c),
            None => log_debug!("Failed to load X509 certificate '{name}', ignoring."),
        }
    }
    // SAFETY: takes no arguments. The stack only refers to the certificates, it does not own them.
    let sk = Object::new(unsafe { (l.sk_new_null)() }, l.sk_free).ok_or(Errno::ENOMEM)?;
    for c in &certs {
        // SAFETY: stack and certificate are valid, and the stack goes first.
        if unsafe { (l.sk_push)(sk.0, c.0) } == 0 {
            return Err(Errno::ENOMEM);
        }
    }
    let flags = PKCS7_NOINTERN | PKCS7_NOVERIFY;
    // SAFETY: all objects are valid, and the output is not wanted.
    let r = unsafe { (l.pkcs7_verify)(p7.0, sk.0, null, content.0, null, flags) };
    if r == 1 {
        log_debug!("Userspace PKCS#7 validation succeeded.");
    } else {
        log_openssl_errors(l, "Userspace PKCS#7 validation failed");
    }
    Ok(r == 1)
}

/// One element of a DER encoding.
struct Der<'a> {
    tag: u8,
    contents: &'a [u8],
    /// The contents with the header in front.
    whole: &'a [u8],
    /// What follows.
    rest: &'a [u8],
}

fn der(b: &[u8]) -> Result<Der<'_>> {
    let (&[tag, first], rest) = b.split_first_chunk().ok_or(Errno::EBADMSG)?;
    let (len, rest) = if first < 0x80 {
        (usize::from(first), rest)
    } else {
        let n = usize::from(first & 0x7f);
        let bytes = rest
            .get(..n)
            .filter(|b| (1..=4).contains(&b.len()))
            .ok_or(Errno::EBADMSG)?;
        (
            bytes.iter().fold(0, |l, b| l << 8 | usize::from(*b)),
            &rest[n..],
        )
    };
    let contents = rest.get(..len).ok_or(Errno::EBADMSG)?;
    let rest = &rest[len..];
    Ok(Der {
        tag,
        contents,
        whole: &b[..b.len() - rest.len()],
        rest,
    })
}

fn der_expect(b: &[u8], tag: u8) -> Result<(&[u8], &[u8])> {
    let d = der(b)?;
    if d.tag == tag {
        Ok((d.contents, d.rest))
    } else {
        Err(Errno::EBADMSG)
    }
}

/// Issuer and serial number, both in DER, of the certificates that a PKCS#7 signature was made with.
pub fn pkcs7_extract_signers(signature: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    const INTEGER: u8 = 0x02;
    const OID: u8 = 0x06;
    const SEQUENCE: u8 = 0x30;
    const SET: u8 = 0x31;

    let (content_info, _) = der_expect(signature, SEQUENCE)?;
    let (_, rest) = der_expect(content_info, OID)?;
    let (explicit, _) = der_expect(rest, 0xa0)?;
    let (signed_data, _) = der_expect(explicit, SEQUENCE)?;
    let (_version, rest) = der_expect(signed_data, INTEGER)?;
    let (_digest_algorithms, rest) = der_expect(rest, SET)?;
    let (_content, mut rest) = der_expect(rest, SEQUENCE)?;
    // Certificates and revocation lists, both optional.
    while matches!(rest.first(), Some(0xa0 | 0xa1)) {
        rest = der(rest)?.rest;
    }
    let (mut infos, _) = der_expect(rest, SET)?;

    let mut signers = Vec::new();
    while !infos.is_empty() {
        let (info, next) = der_expect(infos, SEQUENCE)?;
        infos = next;
        let (_version, rest) = der_expect(info, INTEGER)?;
        let (issuer_and_serial, _) = der_expect(rest, SEQUENCE)?;
        let issuer = der(issuer_and_serial)?;
        let serial = der(issuer.rest)?;
        if serial.tag != INTEGER {
            return Err(Errno::EBADMSG);
        }
        signers.push((issuer.whole.to_vec(), serial.whole.to_vec()));
    }
    Ok(signers)
}

#[cfg(test)]
#[path = "tests/crypto_util.rs"]
mod tests;
