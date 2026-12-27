//! `src/shared/ssl-util.c`: what we use of OpenSSL's libssl, loaded at run time, and of libcrypto as far as
//! [`sd_shared::crypto_util`] has no function for it.

use std::ffi::{CStr, CString, c_char, c_int, c_long, c_uchar, c_uint, c_ulong, c_void};
use std::net::IpAddr;
use std::os::fd::RawFd;
use std::ptr::null_mut;
use std::rc::Rc;
use std::sync::OnceLock;

use sd_basic::dlfcn_util::{Library, load_once};
use sd_basic::log::LOG_DEBUG;
use sd_basic::{Errno, Result, log_full, log_full_errno};
use sd_shared::crypto_util::dlopen_libcrypto;

const SSL_CTRL_SET_TLSEXT_HOSTNAME: c_int = 55;
const TLSEXT_NAMETYPE_HOST_NAME: c_long = 0;
const SSL_CTRL_SET_MIN_PROTO_VERSION: c_int = 123;
const TLS1_2_VERSION: c_long = 0x0303;
const SSL_OP_NO_COMPRESSION: u64 = 1 << 17;
const SSL_VERIFY_PEER: c_int = 1;
const X509_CHECK_FLAG_NO_PARTIAL_WILDCARDS: c_uint = 0x4;

const BIO_CTRL_RESET: c_int = 1;
const BIO_C_GET_BUF_MEM_PTR: c_int = 115;

pub const SSL_ERROR_SSL: i32 = 1;
pub const SSL_ERROR_WANT_READ: i32 = 2;
pub const SSL_ERROR_WANT_WRITE: i32 = 3;
pub const SSL_ERROR_SYSCALL: i32 = 5;
pub const SSL_ERROR_ZERO_RETURN: i32 = 6;

macro_rules! opaque {
    ($($name:ident),+) => { $(
        #[allow(non_camel_case_types, clippy::upper_case_acronyms)]
        enum $name {}
    )+ };
}
opaque! { BIO, BIO_METHOD, SSL, SSL_CTX, SSL_METHOD, SSL_SESSION, X509_VERIFY_PARAM }

/// The public struct of the library.
#[repr(C)]
struct BufMem {
    length: usize,
    data: *mut c_char,
    max: usize,
    flags: c_ulong,
}

macro_rules! symbol_table {
    (struct $name:ident($first:tt $(, $soname:tt)*) { $($symbol:ident: $type:ty),+ $(,)? }) => {
        #[allow(non_snake_case)]
        struct $name { $($symbol: $type),+ }

        impl $name {
            fn load(library: &Library) -> Result<Self> {
                Ok(Self { $($symbol: {
                    let p = library.symbol(stringify!($symbol), LOG_DEBUG)?;
                    // SAFETY: the declaration is that of the library's header.
                    unsafe { std::mem::transmute::<*mut c_void, $type>(p) }
                }),+ })
            }

            /// `EOPNOTSUPP` if there is none.
            fn get(log_level: i32) -> Result<&'static Self> {
                sd_basic::dlopen_note!($first, suggested);
                static CELL: OnceLock<$name> = OnceLock::new();
                load_once(&CELL, || {
                    let mut error = Errno::EOPNOTSUPP;
                    for soname in [$first $(, $soname)*] {
                        match Library::open_verbose(soname, LOG_DEBUG).and_then(|l| Self::load(&l)) {
                            Ok(l) => return Ok(l),
                            Err(e) => error = e,
                        }
                    }
                    let names = [$first $(, $soname)*].join(" nor ");
                    log_full_errno!(log_level, error, "Neither {names} could be loaded");
                    Err(Errno::EOPNOTSUPP)
                })
            }
        }
    };
}

symbol_table! {
    struct LibCrypto("libcrypto.so.4", "libcrypto.so.3") {
        BIO_ctrl: unsafe extern "C" fn(*mut BIO, c_int, c_long, *mut c_void) -> c_long,
        BIO_free: unsafe extern "C" fn(*mut BIO) -> c_int,
        BIO_new: unsafe extern "C" fn(*const BIO_METHOD) -> *mut BIO,
        BIO_new_socket: unsafe extern "C" fn(c_int, c_int) -> *mut BIO,
        BIO_s_mem: unsafe extern "C" fn() -> *const BIO_METHOD,
        ERR_clear_error: unsafe extern "C" fn(),
        ERR_error_string_n: unsafe extern "C" fn(c_ulong, *mut c_char, usize),
        ERR_get_error: unsafe extern "C" fn() -> c_ulong,
        X509_VERIFY_PARAM_set_hostflags: unsafe extern "C" fn(*mut X509_VERIFY_PARAM, c_uint),
        X509_VERIFY_PARAM_set1_host: unsafe extern "C" fn(*mut X509_VERIFY_PARAM, *const c_char, usize) -> c_int,
        X509_VERIFY_PARAM_set1_ip: unsafe extern "C" fn(*mut X509_VERIFY_PARAM, *const c_uchar, usize) -> c_int,
    }
}

symbol_table! {
    struct LibSsl("libssl.so.4", "libssl.so.3") {
        SSL_ctrl: unsafe extern "C" fn(*mut SSL, c_int, c_long, *mut c_void) -> c_long,
        SSL_CTX_ctrl: unsafe extern "C" fn(*mut SSL_CTX, c_int, c_long, *mut c_void) -> c_long,
        SSL_CTX_free: unsafe extern "C" fn(*mut SSL_CTX),
        SSL_CTX_new: unsafe extern "C" fn(*const SSL_METHOD) -> *mut SSL_CTX,
        SSL_CTX_set_default_verify_paths: unsafe extern "C" fn(*mut SSL_CTX) -> c_int,
        SSL_CTX_set_options: unsafe extern "C" fn(*mut SSL_CTX, u64) -> u64,
        SSL_do_handshake: unsafe extern "C" fn(*mut SSL) -> c_int,
        SSL_free: unsafe extern "C" fn(*mut SSL),
        SSL_get_error: unsafe extern "C" fn(*const SSL, c_int) -> c_int,
        SSL_get_wbio: unsafe extern "C" fn(*const SSL) -> *mut BIO,
        SSL_get0_param: unsafe extern "C" fn(*mut SSL) -> *mut X509_VERIFY_PARAM,
        SSL_get1_session: unsafe extern "C" fn(*mut SSL) -> *mut SSL_SESSION,
        SSL_new: unsafe extern "C" fn(*mut SSL_CTX) -> *mut SSL,
        SSL_read: unsafe extern "C" fn(*mut SSL, *mut c_void, c_int) -> c_int,
        SSL_SESSION_free: unsafe extern "C" fn(*mut SSL_SESSION),
        SSL_set_bio: unsafe extern "C" fn(*mut SSL, *mut BIO, *mut BIO),
        SSL_set_connect_state: unsafe extern "C" fn(*mut SSL),
        SSL_set_session: unsafe extern "C" fn(*mut SSL, *mut SSL_SESSION) -> c_int,
        SSL_set_verify: unsafe extern "C" fn(*mut SSL, c_int, *mut c_void),
        SSL_shutdown: unsafe extern "C" fn(*mut SSL) -> c_int,
        SSL_write: unsafe extern "C" fn(*mut SSL, *const c_void, c_int) -> c_int,
        TLS_client_method: unsafe extern "C" fn() -> *const SSL_METHOD,
    }
}

/// `dlopen_libssl()`
pub fn dlopen_libssl(log_level: i32) -> Result {
    LibSsl::get(log_level).map(drop)
}

#[derive(Clone, Copy)]
struct Libs {
    crypto: &'static LibCrypto,
    ssl: &'static LibSsl,
}

impl Libs {
    /// Loads both on first use, so that the dependencies are optional.
    fn get(log_level: i32) -> Result<Self> {
        dlopen_libcrypto(log_level)?;
        Ok(Self {
            crypto: LibCrypto::get(log_level)?,
            ssl: LibSsl::get(log_level)?,
        })
    }

    fn err_get_error(self) -> c_ulong {
        // SAFETY: the function takes no arguments.
        unsafe { (self.crypto.ERR_get_error)() }
    }

    fn error_string(self, e: c_ulong) -> String {
        let mut buf = [0u8; 256];
        // SAFETY: the library writes a string into the buffer that is not longer than the size we pass, with a NUL at the end.
        unsafe { (self.crypto.ERR_error_string_n)(e, buf.as_mut_ptr().cast(), buf.len()) };
        CStr::from_bytes_until_nul(&buf)
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    }

    /// `log_openssl_errors()`: logs all errors of the queue, and returns the first specific one.
    fn log_errors(self, level: i32, prefix: &str) -> Errno {
        let mut ret = None;
        loop {
            let e = self.err_get_error();
            if e == 0 {
                break;
            }
            log_full!(level, "{prefix}: {}", self.error_string(e));
            if matches!(ret, None | Some(Errno::ENOTRECOVERABLE)) {
                ret = Some(openssl_to_errno(e));
            }
        }
        ret.unwrap_or_else(|| {
            log_full!(level, "{prefix}: No OpenSSL errors.");
            Errno::ENOTRECOVERABLE
        })
    }
}

/// The function of crypto-util.c, which [`sd_shared::crypto_util`] keeps for itself.
fn openssl_to_errno(e: c_ulong) -> Errno {
    const SYSTEM_FLAG: c_ulong = 0x8000_0000;
    const REASON_MASK: c_ulong = 0x7f_ffff;
    const COMMON: c_ulong = 2 << 18;
    const FATAL: c_ulong = 3 << 18;

    if e & SYSTEM_FLAG != 0 {
        return match e & !SYSTEM_FLAG {
            0 => Errno::ENOTRECOVERABLE,
            reason => Errno::from_raw(reason as i32),
        };
    }
    let reason = e & REASON_MASK;
    match (reason & !0x3ff, reason & 0x3ff) {
        (FATAL, 256) => Errno::ENOMEM,
        (FATAL, 258) | (COMMON, 262 | 270) => Errno::EINVAL,
        (FATAL, 260) | (COMMON, 268 | 269) => Errno::EOPNOTSUPP,
        (COMMON, 266 | 267) => Errno::EBADMSG,
        (COMMON, 265) => Errno::EINTR,
        _ => Errno::ENOTRECOVERABLE,
    }
}

/// What all connections have in common, for clients of TLS 1.2 or later, with the certificates that the system trusts.
pub struct SslCtx {
    p: *mut SSL_CTX,
    libs: Libs,
}

impl Drop for SslCtx {
    fn drop(&mut self) {
        // SAFETY: it is ours, and connections have references of their own.
        unsafe { (self.libs.ssl.SSL_CTX_free)(self.p) };
    }
}

impl SslCtx {
    /// `EOPNOTSUPP` if a library is missing.
    pub fn new_client(log_level: i32) -> Result<Self> {
        let libs = Libs::get(log_level)?;
        // SAFETY: the function takes no arguments and returns a constant.
        let method = unsafe { (libs.ssl.TLS_client_method)() };
        // SAFETY: the method is one of the same library, which is never unloaded.
        let p = unsafe { (libs.ssl.SSL_CTX_new)(method) };
        if p.is_null() {
            return Err(libs.log_errors(log_level, "Failed to create SSL context"));
        }
        let ctx = Self { p, libs };

        // SAFETY: the context is valid, and the value for this command is a number.
        let r = unsafe {
            (libs.ssl.SSL_CTX_ctrl)(
                p,
                SSL_CTRL_SET_MIN_PROTO_VERSION,
                TLS1_2_VERSION,
                null_mut(),
            )
        };
        if r == 0 {
            return Err(libs.log_errors(log_level, "Failed to set protocol version on SSL context"));
        }

        // SAFETY: the context is valid as long as `ctx` lives.
        unsafe { (libs.ssl.SSL_CTX_set_options)(p, SSL_OP_NO_COMPRESSION) };
        // SAFETY: as above.
        let r = unsafe { (libs.ssl.SSL_CTX_set_default_verify_paths)(p) };
        if r == 0 {
            return Err(libs.log_errors(log_level, "Failed to load system trust store"));
        }
        Ok(ctx)
    }
}

/// What a server and we agreed on, to be resumed later.
pub struct SslSession {
    p: *mut SSL_SESSION,
    libs: Libs,
}

impl Drop for SslSession {
    fn drop(&mut self) {
        // SAFETY: the reference is ours.
        unsafe { (self.libs.ssl.SSL_SESSION_free)(self.p) };
    }
}

/// A connection. It reads from the socket itself, but what it writes goes to a buffer: see [`Ssl::written`].
///
/// The functions that talk to the other side return what the library does. If that is not positive, [`Ssl::get_error`] has to be
/// called next.
pub struct Ssl {
    p: *mut SSL,
    /// Belongs to the BIO for writing, which belongs to the connection.
    write_buffer: *mut BufMem,
    libs: Libs,
}

impl Drop for Ssl {
    fn drop(&mut self) {
        // SAFETY: it is ours. This frees the BIOs as well, but does not close the socket.
        unsafe { (self.libs.ssl.SSL_free)(self.p) };
    }
}

struct Bio(*mut BIO, Libs);

impl Drop for Bio {
    fn drop(&mut self) {
        // SAFETY: it is ours, or NULL.
        unsafe { (self.1.crypto.BIO_free)(self.0) };
    }
}

impl Bio {
    fn take(mut self) -> *mut BIO {
        std::mem::replace(&mut self.0, null_mut())
    }
}

impl Ssl {
    /// The socket has to stay open as long as the connection is used.
    pub fn new_client(ctx: &SslCtx, fd: RawFd, session: Option<&Rc<SslSession>>) -> Result<Self> {
        let libs = ctx.libs;

        // SAFETY: only stores the number. With 0 (BIO_NOCLOSE) the descriptor still belongs to the caller.
        let rb = Bio(unsafe { (libs.crypto.BIO_new_socket)(fd, 0) }, libs);
        if rb.0.is_null() {
            return Err(Errno::ENOMEM);
        }

        // SAFETY: the function takes no arguments and returns a constant.
        let mem = unsafe { (libs.crypto.BIO_s_mem)() };
        // SAFETY: the method is one of the same library. What is returned is ours, or NULL.
        let wb = Bio(unsafe { (libs.crypto.BIO_new)(mem) }, libs);
        if wb.0.is_null() {
            return Err(Errno::ENOMEM);
        }

        let mut write_buffer: *mut BufMem = null_mut();
        // SAFETY: the BIO is one in memory, for which this command stores a pointer to its buffer in the variable.
        unsafe {
            (libs.crypto.BIO_ctrl)(
                wb.0,
                BIO_C_GET_BUF_MEM_PTR,
                0,
                (&raw mut write_buffer).cast(),
            )
        };

        if write_buffer.is_null() {
            return Err(Errno::ENOMEM);
        }

        // SAFETY: the context is valid.
        let p = unsafe { (libs.ssl.SSL_new)(ctx.p) };
        if p.is_null() {
            return Err(Errno::ENOMEM);
        }
        let s = Self {
            p,
            write_buffer,
            libs,
        };

        // Clear what a previous connection may have left, so that a failure is not mistaken for an older one.
        s.clear_error();
        // SAFETY: the connection is valid as long as `s` lives.
        unsafe { (libs.ssl.SSL_set_connect_state)(p) };
        // SAFETY: as above. The library takes a reference of its own to the session, which may be NULL.
        let r = unsafe { (libs.ssl.SSL_set_session)(p, session.map_or(null_mut(), |s| s.p)) };
        if r == 0 {
            return Err(openssl_to_errno(libs.err_get_error()));
        }
        // SAFETY: as above. The BIOs are valid, and belong to the connection from now on, no longer to `rb` and `wb`.
        unsafe { (libs.ssl.SSL_set_bio)(p, rb.take(), wb.take()) };
        Ok(s)
    }

    /// Requires a certificate that is valid for the name, or if there is none for the address.
    pub fn verify_peer(&self, name: Option<&str>, address: IpAddr) -> Result {
        let refused = Errno::ECONNREFUSED;
        // SAFETY: the connection is valid, and there does not have to be a callback.
        unsafe { (self.libs.ssl.SSL_set_verify)(self.p, SSL_VERIFY_PEER, null_mut()) };
        // SAFETY: the connection is valid. The parameters belong to it, and are used only below.
        let v = unsafe { (self.libs.ssl.SSL_get0_param)(self.p) };
        let r = if let Some(name) = name {
            // A name with a NUL is one that no certificate can have.
            let Ok(name) = CString::new(name) else {
                return Err(refused);
            };
            let flags = X509_CHECK_FLAG_NO_PARTIAL_WILDCARDS;
            // SAFETY: the parameters are those of the connection.
            unsafe { (self.libs.crypto.X509_VERIFY_PARAM_set_hostflags)(v, flags) };
            // SAFETY: as above. The size 0 is for a string that ends with a NUL, as this one does, and it is copied.
            unsafe { (self.libs.crypto.X509_VERIFY_PARAM_set1_host)(v, name.as_ptr(), 0) }
        } else {
            let (v4, v6);
            let ip: &[u8] = match address {
                IpAddr::V4(a) => {
                    v4 = a.octets();
                    &v4
                }
                IpAddr::V6(a) => {
                    v6 = a.octets();
                    &v6
                }
            };
            // SAFETY: as above. The size is that of the address, which is copied.
            unsafe { (self.libs.crypto.X509_VERIFY_PARAM_set1_ip)(v, ip.as_ptr(), ip.len()) }
        };
        if r == 0 { Err(refused) } else { Ok(()) }
    }

    /// `SSL_set_tlsext_host_name()`: tells the server which one we want to talk to.
    pub fn set_host_name(&self, name: &str) -> Result {
        let Ok(name) = CString::new(name) else {
            return Err(Errno::EINVAL);
        };
        // SAFETY: the connection is valid, and what this command wants is a string that ends with a NUL. It is copied.
        let r = unsafe {
            (self.libs.ssl.SSL_ctrl)(
                self.p,
                SSL_CTRL_SET_TLSEXT_HOSTNAME,
                TLSEXT_NAMETYPE_HOST_NAME,
                name.as_ptr().cast_mut().cast(),
            )
        };
        if r <= 0 { Err(Errno::EINVAL) } else { Ok(()) }
    }

    /// Before every function that can fail: [`Ssl::get_error`] looks at the queue of errors.
    fn clear_error(&self) {
        // SAFETY: the function takes no arguments.
        unsafe { (self.libs.crypto.ERR_clear_error)() };
    }

    pub fn do_handshake(&mut self) -> i32 {
        self.clear_error();
        // SAFETY: the connection is valid.
        unsafe { (self.libs.ssl.SSL_do_handshake)(self.p) }
    }

    pub fn shutdown(&mut self) -> i32 {
        self.clear_error();
        Errno::clear();
        // SAFETY: the connection is valid.
        unsafe { (self.libs.ssl.SSL_shutdown)(self.p) }
    }

    pub fn write(&mut self, buf: &[u8]) -> i32 {
        self.clear_error();
        let n = c_int::try_from(buf.len()).unwrap_or(c_int::MAX);
        // SAFETY: the buffer has at least this size.
        unsafe { (self.libs.ssl.SSL_write)(self.p, buf.as_ptr().cast(), n) }
    }

    pub fn read(&mut self, buf: &mut [u8]) -> i32 {
        self.clear_error();
        let n = c_int::try_from(buf.len()).unwrap_or(c_int::MAX);
        // SAFETY: as above.
        unsafe { (self.libs.ssl.SSL_read)(self.p, buf.as_mut_ptr().cast(), n) }
    }

    /// `SSL_ERROR_*`
    pub fn get_error(&self, r: i32) -> i32 {
        // SAFETY: the connection is valid.
        unsafe { (self.libs.ssl.SSL_get_error)(self.p, r) }
    }

    /// `DNSTLS_ERROR_STRING()`
    pub fn error_string(&self, ssl_error: i32) -> String {
        if ssl_error == SSL_ERROR_SSL {
            self.libs.error_string(self.libs.err_get_error())
        } else {
            format!("SSL_get_error()={ssl_error}")
        }
    }

    pub fn session(&self) -> Option<Rc<SslSession>> {
        // SAFETY: the connection is valid, and the reference that is returned is ours.
        let p = unsafe { (self.libs.ssl.SSL_get1_session)(self.p) };
        (!p.is_null()).then(|| Rc::new(SslSession { p, libs: self.libs }))
    }

    /// The encrypted data that is to be sent, all since the last [`Ssl::reset_written`].
    pub fn written(&self) -> &[u8] {
        // SAFETY: the buffer lives as long as the connection. What changes it takes `&mut self`, and cannot be called meanwhile.
        let b = unsafe { &*self.write_buffer };
        if b.length == 0 {
            return &[];
        }
        // SAFETY: the library has written this many bytes there, and they stay as they are for the same reason as the buffer.
        unsafe { std::slice::from_raw_parts(b.data.cast(), b.length) }
    }

    pub fn reset_written(&mut self) {
        // SAFETY: the connection is valid.
        let wbio = unsafe { (self.libs.ssl.SSL_get_wbio)(self.p) };
        // SAFETY: the BIO belongs to the connection, and the command takes no arguments.
        unsafe { (self.libs.crypto.BIO_ctrl)(wbio, BIO_CTRL_RESET, 0, null_mut()) };
    }
}
