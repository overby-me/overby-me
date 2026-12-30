//! What OpenSSL and GnuTLS say about a chain, asked as the programs in C ask them. `$LIBCRYPTO` and `$LIBGNUTLS` are the libraries.

use std::cell::Cell;
use std::ffi::{CString, c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::net::IpAddr;
use std::ptr::{null, null_mut};

use sd_basic::dlfcn_util::Library;
use sd_basic::log::LOG_DEBUG;

type P = *mut c_void;

/// A struct with functions of the library that this variable names
macro_rules! library {
    ($name:ident, $variable:literal, {$($symbol:ident: fn($($arg:ty),*) $(-> $ret:ty)?,)+}) => {
        #[allow(non_snake_case, reason = "these are the names that the library has")]
        struct $name { $($symbol: unsafe extern "C" fn($($arg),*) $(-> $ret)?),+ }

        impl $name {
            fn get() -> &'static Self {
                static LIBRARY: std::sync::OnceLock<$name> = std::sync::OnceLock::new();
                LIBRARY.get_or_init(|| {
                    let path = std::env::var($variable).expect(concat!("$", $variable, " is not set"));
                    let library = Library::open(&path).unwrap();
                    Self { $($symbol: {
                        let p = library.symbol(stringify!($symbol), LOG_DEBUG).unwrap();
                        // SAFETY: the declarations are those of the headers.
                        unsafe { std::mem::transmute::<P, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(p) }
                    }),+ }
                })
            }
        }
    };
}

library!(LibCrypto, "LIBCRYPTO", {
        ERR_clear_error: fn(),
        X509_STORE_CTX_free: fn(P),
        X509_STORE_CTX_get0_param: fn(P) -> P,
        X509_STORE_CTX_get_error: fn(P) -> c_int,
        X509_STORE_CTX_init: fn(P, P, P, P) -> c_int,
        X509_STORE_CTX_new: fn() -> P,
        X509_STORE_add_cert: fn(P, P) -> c_int,
        X509_STORE_free: fn(P),
        X509_STORE_new: fn() -> P,
        X509_VERIFY_PARAM_set1_host: fn(P, *const c_char, usize) -> c_int,
        X509_VERIFY_PARAM_set1_ip: fn(P, *const u8, usize) -> c_int,
        X509_VERIFY_PARAM_set_auth_level: fn(P, c_int),
        X509_VERIFY_PARAM_set_flags: fn(P, c_ulong) -> c_int,
        X509_VERIFY_PARAM_set_hostflags: fn(P, c_uint),
        X509_VERIFY_PARAM_set_purpose: fn(P, c_int) -> c_int,
        X509_VERIFY_PARAM_set_time: fn(P, i64),
        X509_free: fn(P),
        X509_verify_cert: fn(P) -> c_int,
        OPENSSL_sk_free: fn(P),
        OPENSSL_sk_new_null: fn() -> P,
        OPENSSL_sk_push: fn(P, P) -> c_int,
        d2i_X509: fn(*mut P, *mut *const u8, c_long) -> P,
});

const X509_PURPOSE_SSL_SERVER: c_int = 2;
const X509_CHECK_FLAG_ALWAYS_CHECK_SUBJECT: c_uint = 0x1;
const X509_CHECK_FLAG_NO_PARTIAL_WILDCARDS: c_uint = 0x4;
const X509_V_FLAG_PARTIAL_CHAIN: c_ulong = 0x80000;
/// What a connection has by default
const SECURITY_LEVEL: c_int = 2;

/// Whom to expect
#[derive(Clone, Copy, Debug)]
pub enum Name<'a> {
    Host(&'a str),
    Address(IpAddr),
}

/// What a connection asks for, and what else
#[derive(Clone, Copy, Debug, Default)]
pub struct Rules {
    pub partial_chain: bool,
    /// Also the common name can be that of a host, which OpenSSL 4 only believes if it is told.
    pub common_name: bool,
}

/// The number of the error, 0 if there is none. -1 stands for a certificate that it cannot read.
pub fn openssl(
    trust: &[Vec<u8>],
    chain: &[Vec<u8>],
    now: i64,
    name: Option<Name<'_>>,
    rules: Rules,
) -> c_int {
    let lib = LibCrypto::get();
    let read = |der: &Vec<u8>| {
        let mut p = der.as_ptr();
        // SAFETY: the pointer moves within the buffer, whose size it is.
        unsafe { (lib.d2i_X509)(null_mut(), &raw mut p, der.len() as c_long) }
    };
    // SAFETY: all objects are made here, used as the manual says, and freed in the end.
    unsafe {
        let store = (lib.X509_STORE_new)();
        // One that it cannot read is not trusted, as if it was not in the file.
        for c in trust.iter().map(read).filter(|c| !c.is_null()) {
            (lib.X509_STORE_add_cert)(store, c);
            (lib.X509_free)(c);
        }
        let sent: Vec<_> = chain.iter().map(read).collect();
        let stack = (lib.OPENSSL_sk_new_null)();
        for c in sent.iter().filter(|c| !c.is_null()) {
            (lib.OPENSSL_sk_push)(stack, *c);
        }
        let error = if sent.iter().any(|c| c.is_null()) {
            -1
        } else {
            let ctx = (lib.X509_STORE_CTX_new)();
            assert_eq!((lib.X509_STORE_CTX_init)(ctx, store, sent[0], stack), 1);
            let param = (lib.X509_STORE_CTX_get0_param)(ctx);
            (lib.X509_VERIFY_PARAM_set_purpose)(param, X509_PURPOSE_SSL_SERVER);
            (lib.X509_VERIFY_PARAM_set_auth_level)(param, SECURITY_LEVEL);
            (lib.X509_VERIFY_PARAM_set_time)(param, now);
            let mut flags = X509_CHECK_FLAG_NO_PARTIAL_WILDCARDS;
            if rules.common_name {
                flags |= X509_CHECK_FLAG_ALWAYS_CHECK_SUBJECT;
            }
            (lib.X509_VERIFY_PARAM_set_hostflags)(param, flags);
            if rules.partial_chain {
                (lib.X509_VERIFY_PARAM_set_flags)(param, X509_V_FLAG_PARTIAL_CHAIN);
            }
            match name {
                None => {}
                Some(Name::Host(host)) => {
                    let host = CString::new(host).unwrap();
                    (lib.X509_VERIFY_PARAM_set1_host)(param, host.as_ptr(), 0);
                }
                Some(Name::Address(a)) => {
                    let bytes = match a {
                        IpAddr::V4(a) => a.octets().to_vec(),
                        IpAddr::V6(a) => a.octets().to_vec(),
                    };
                    (lib.X509_VERIFY_PARAM_set1_ip)(param, bytes.as_ptr(), bytes.len());
                }
            }
            let good = (lib.X509_verify_cert)(ctx) == 1;
            let error = (lib.X509_STORE_CTX_get_error)(ctx);
            (lib.X509_STORE_CTX_free)(ctx);
            if good { 0 } else { error }
        };
        (lib.OPENSSL_sk_free)(stack);
        for c in sent {
            (lib.X509_free)(c);
        }
        (lib.X509_STORE_free)(store);
        (lib.ERR_clear_error)();
        error
    }
}

#[repr(C)]
struct Datum {
    data: *const u8,
    size: c_uint,
}

library!(LibGnuTls, "LIBGNUTLS", {
        gnutls_global_set_time_function: fn(extern "C" fn(*mut i64) -> i64),
        gnutls_x509_crt_deinit: fn(P),
        gnutls_x509_crt_import: fn(P, *const Datum, c_int) -> c_int,
        gnutls_x509_crt_init: fn(*mut P) -> c_int,
        gnutls_x509_trust_list_add_trust_mem: fn(P, *const Datum, *const Datum, c_int, c_uint, c_uint) -> c_int,
        gnutls_x509_trust_list_deinit: fn(P, c_uint),
        gnutls_x509_trust_list_init: fn(*mut P, c_uint) -> c_int,
        gnutls_x509_trust_list_verify_crt2: fn(P, *mut P, c_uint, *const c_void, c_uint, c_uint, *mut c_uint, *const c_void) -> c_int,
});

const GNUTLS_X509_FMT_DER: c_int = 0;
const GNUTLS_X509_FMT_PEM: c_int = 1;
/// GNUTLS_PROFILE_LOW, which is what the priority NORMAL has
const PROFILE: c_uint = 2 << 24;

thread_local! {
    static NOW: Cell<i64> = const { Cell::new(0) };
}

extern "C" fn time(t: *mut i64) -> i64 {
    let now = NOW.get();
    if !t.is_null() {
        // SAFETY: as in time().
        unsafe { *t = now };
    }
    now
}

/// The bits of `gnutls_certificate_status_t`, 0 if there is nothing wrong. All bits stand for a certificate that it cannot read.
pub fn gnutls(trust: &[u8], chain: &[Vec<u8>], now: i64) -> c_uint {
    let lib = LibGnuTls::get();
    NOW.set(now);
    let datum = |d: &[u8]| Datum {
        data: d.as_ptr(),
        size: d.len() as c_uint,
    };
    // SAFETY: all objects are made here, used as the manual says, and freed in the end.
    unsafe {
        (lib.gnutls_global_set_time_function)(time);
        let mut list = null_mut();
        assert_eq!((lib.gnutls_x509_trust_list_init)(&raw mut list, 0), 0);
        (lib.gnutls_x509_trust_list_add_trust_mem)(
            list,
            &raw const *&datum(trust),
            null(),
            GNUTLS_X509_FMT_PEM,
            0,
            0,
        );
        let mut certificates = Vec::new();
        let mut readable = true;
        for c in chain {
            let mut crt = null_mut();
            assert_eq!((lib.gnutls_x509_crt_init)(&raw mut crt), 0);
            readable &=
                (lib.gnutls_x509_crt_import)(crt, &raw const *&datum(c), GNUTLS_X509_FMT_DER) == 0;
            certificates.push(crt);
        }
        let mut status = c_uint::MAX;
        if readable {
            let r = (lib.gnutls_x509_trust_list_verify_crt2)(
                list,
                certificates.as_mut_ptr(),
                certificates.len() as c_uint,
                null(),
                0,
                PROFILE,
                &raw mut status,
                null(),
            );
            if r != 0 {
                status = c_uint::MAX;
            }
        }
        for c in certificates {
            (lib.gnutls_x509_crt_deinit)(c);
        }
        (lib.gnutls_x509_trust_list_deinit)(list, 1);
        status
    }
}
